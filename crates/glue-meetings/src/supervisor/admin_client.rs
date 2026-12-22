//! Real supervisor-to-session admin transport over each session's internal
//! Unix socket.
//!
//! Session internal listeners are reachable only by the owning role and the
//! supervisor (SPEC §4.2), so the supervisor triggers session-internal
//! operations through the session-owned `/internal/v1/supervisor/*` endpoints
//! without needing the operator's plaintext session password. Requests and
//! responses are bounded, use fixed paths and never log or return secrets.

#![forbid(unsafe_code)]

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::Value;

use super::models::SessionRecord;
use super::runtime::{SessionAdminClient, SessionAdminError};

/// Timeout for one supervisor-triggered session operation (sync/finalize may
/// download and ingest artifacts).
const ADMIN_TIMEOUT: Duration = Duration::from_secs(300);
/// Maximum response body accepted from a session admin endpoint (4 MiB).
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Extra allowance for response headers.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Maximum error message length surfaced to the supervisor API.
const MAX_ERROR_CHARS: usize = 512;

/// Real [`SessionAdminClient`] using each session's internal Unix socket.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnixSessionAdminClient;

impl UnixSessionAdminClient {
    pub const fn new() -> Self {
        Self
    }

    fn trigger(
        &self,
        session: &SessionRecord,
        operation: &str,
    ) -> Result<Value, SessionAdminError> {
        let path = format!("/internal/v1/supervisor/{operation}");
        let response = post_empty(&session.socket_path, &path).map_err(|error| {
            if error.connect {
                SessionAdminError::unavailable(format!(
                    "session {operation} socket unavailable: {}",
                    bound(&error.message)
                ))
            } else {
                SessionAdminError::failed(format!(
                    "session {operation} request failed: {}",
                    bound(&error.message)
                ))
            }
        })?;
        if (200..300).contains(&response.status) {
            serde_json::from_slice::<Value>(&response.body).map_err(|_| {
                SessionAdminError::failed(format!(
                    "session {operation} returned invalid JSON response"
                ))
            })
        } else {
            let message = error_message(&response.body)
                .unwrap_or_else(|| format!("HTTP {}", response.status));
            Err(SessionAdminError::failed(format!(
                "session {operation} failed (HTTP {}): {}",
                response.status,
                bound(&message)
            )))
        }
    }
}

impl SessionAdminClient for UnixSessionAdminClient {
    fn sync(&self, _session_id: &str, session: &SessionRecord) -> Result<Value, SessionAdminError> {
        self.trigger(session, "sync")
    }

    fn finalize(
        &self,
        _session_id: &str,
        session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        self.trigger(session, "finalize")
    }

    fn fetch(
        &self,
        _session_id: &str,
        session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        self.trigger(session, "fetch")
    }

    fn export(
        &self,
        _session_id: &str,
        session: &SessionRecord,
    ) -> Result<Value, SessionAdminError> {
        self.trigger(session, "export")
    }
}

struct Reply {
    status: u16,
    body: Vec<u8>,
}

struct RequestError {
    connect: bool,
    message: String,
}

fn post_empty(socket: &std::path::Path, path: &str) -> Result<Reply, RequestError> {
    let mut stream = UnixStream::connect(socket).map_err(|error| RequestError {
        connect: true,
        message: error.to_string(),
    })?;
    stream
        .set_write_timeout(Some(ADMIN_TIMEOUT))
        .map_err(|error| RequestError {
            connect: false,
            message: error.to_string(),
        })?;
    stream
        .set_read_timeout(Some(ADMIN_TIMEOUT))
        .map_err(|error| RequestError {
            connect: false,
            message: error.to_string(),
        })?;
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|error| RequestError {
            connect: false,
            message: error.to_string(),
        })?;

    let max_raw = MAX_RESPONSE_BYTES + MAX_HEADER_BYTES + 1;
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if raw.len() + read > max_raw {
                    return Err(RequestError {
                        connect: false,
                        message: format!("response exceeds {MAX_RESPONSE_BYTES} bytes"),
                    });
                }
                raw.extend_from_slice(&buffer[..read]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(RequestError {
                    connect: false,
                    message: error.to_string(),
                });
            }
        }
    }
    parse_response(&raw).map_err(|message| RequestError {
        connect: false,
        message,
    })
}

fn parse_response(raw: &[u8]) -> Result<Reply, String> {
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response: missing header terminator".to_owned())?;
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| "malformed HTTP response headers".to_owned())?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "malformed HTTP response: missing status line".to_owned())?;
    let mut parts = status_line.split_whitespace();
    let _version = parts
        .next()
        .ok_or_else(|| "malformed HTTP status line".to_owned())?;
    let status = parts
        .next()
        .ok_or_else(|| "malformed HTTP status line".to_owned())?
        .parse::<u16>()
        .map_err(|_| "malformed HTTP status code".to_owned())?;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .map_err(|_| "invalid Content-Length".to_owned())?,
                );
            }
            "transfer-encoding" => {
                chunked = value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"));
            }
            _ => {}
        }
    }
    let rest = &raw[header_end + 4..];
    let body = if chunked {
        decode_chunked(rest)?
    } else if let Some(length) = content_length {
        if rest.len() < length {
            return Err("truncated HTTP response body".to_owned());
        }
        rest[..length].to_vec()
    } else {
        rest.to_vec()
    };
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(format!("response exceeds {MAX_RESPONSE_BYTES} bytes"));
    }
    Ok(Reply { status, body })
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = data.windows(2).position(|window| window == b"\r\n") else {
            return Err("malformed chunked response: missing size line".to_owned());
        };
        let size_text = std::str::from_utf8(&data[..line_end])
            .map_err(|_| "malformed chunk size".to_owned())?;
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let size =
            usize::from_str_radix(size_text, 16).map_err(|_| "invalid chunk size".to_owned())?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err("truncated chunked response".to_owned());
        }
        if out.len() + size > MAX_RESPONSE_BYTES {
            return Err(format!("response exceeds {MAX_RESPONSE_BYTES} bytes"));
        }
        out.extend_from_slice(&data[..size]);
        if &data[size..size + 2] != b"\r\n" {
            return Err("malformed chunk terminator".to_owned());
        }
        data = &data[size + 2..];
    }
    Ok(out)
}

fn error_message(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    value
        .get("message")
        .or_else(|| value.get("detail"))
        .or_else(|| value.get("error"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
}

fn bound(message: &str) -> String {
    message
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_ERROR_CHARS)
        .collect()
}
