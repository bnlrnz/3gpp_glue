//! Minimal blocking HTTP/1.1 client for role internal Unix sockets.
//!
//! The Hub uses this for SCAS report/operation requests. It intentionally
//! speaks only the small subset of HTTP needed over a local socket, with
//! bounded timeouts and response sizes; no TLS or external network access is
//! involved.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// Default timeout for one internal peer request.
pub const DEFAULT_INTERNAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum response body accepted by internal peer requests (32 MiB).
pub const MAX_INTERNAL_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Extra allowance for HTTP response headers on top of the body limit.
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Parsed internal HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl InternalHttpResponse {
    /// Looks up a response header by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Returns the body decoded as UTF-8.
    pub fn body_text(&self) -> Result<&str, String> {
        std::str::from_utf8(&self.body)
            .map_err(|_| "internal response body is not valid UTF-8".to_owned())
    }
}

fn contains_forbidden_request_chars(value: &str) -> bool {
    value
        .chars()
        .any(|character| character == '\r' || character == '\n' || character == '\0')
}

/// Sends one bounded HTTP/1.1 request to a role's internal Unix socket.
pub fn request_unix(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    content_type: Option<&str>,
    timeout: Duration,
    max_response_bytes: usize,
) -> Result<InternalHttpResponse, String> {
    if method.is_empty() || contains_forbidden_request_chars(method) {
        return Err("invalid internal HTTP method".to_owned());
    }
    if path.is_empty() || contains_forbidden_request_chars(path) {
        return Err("invalid internal HTTP path".to_owned());
    }
    if let Some(content_type) = content_type {
        if contains_forbidden_request_chars(content_type) {
            return Err("invalid internal HTTP content type".to_owned());
        }
    }

    let mut stream = UnixStream::connect(socket)
        .map_err(|error| format!("connect {}: {error}", socket.display()))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| format!("set write timeout: {error}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| format!("set read timeout: {error}"))?;

    let mut request = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Accept: */*\r\n\
         Connection: close\r\n"
    );
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        if let Some(content_type) = content_type {
            request.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
    }
    request.push_str("\r\n");

    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write {}: {error}", socket.display()))?;
    if let Some(body) = body {
        stream
            .write_all(body)
            .map_err(|error| format!("write {} body: {error}", socket.display()))?;
    }
    stream
        .flush()
        .map_err(|error| format!("flush {}: {error}", socket.display()))?;

    let max_raw = max_response_bytes
        .saturating_add(MAX_HEADER_BYTES)
        .saturating_add(1);
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if raw.len() + read > max_raw {
                    return Err(format!(
                        "response from {} exceeds {} bytes",
                        socket.display(),
                        max_raw
                    ));
                }
                raw.extend_from_slice(&buffer[..read]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(format!(
                    "request to {} timed out after {} ms",
                    socket.display(),
                    timeout.as_millis()
                ));
            }
            Err(error) => {
                return Err(format!("read {}: {error}", socket.display()));
            }
        }
    }

    parse_response(&raw, max_response_bytes)
}

fn parse_response(raw: &[u8], max_body_bytes: usize) -> Result<InternalHttpResponse, String> {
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
    let mut status_parts = status_line.split_whitespace();
    let _version = status_parts
        .next()
        .ok_or_else(|| "malformed HTTP status line".to_owned())?;
    let status = status_parts
        .next()
        .ok_or_else(|| "malformed HTTP status line".to_owned())?
        .parse::<u16>()
        .map_err(|_| format!("malformed HTTP status code in {status_line:?}"))?;

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_owned();
        let value = value.trim().to_owned();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => {
                content_length = Some(
                    value
                        .parse::<usize>()
                        .map_err(|_| format!("invalid Content-Length {value:?}"))?,
                );
            }
            "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => {
                chunked = true;
            }
            _ => {}
        }
        headers.push((name, value));
    }

    let body = &raw[header_end + 4..];
    let decoded = if chunked {
        decode_chunked(body, max_body_bytes)?
    } else if let Some(length) = content_length {
        if length > max_body_bytes {
            return Err(format!("response body of {length} bytes exceeds limit"));
        }
        if body.len() < length {
            return Err(format!(
                "truncated response body: expected {length} bytes, got {}",
                body.len()
            ));
        }
        body[..length].to_vec()
    } else {
        body.to_vec()
    };
    if decoded.len() > max_body_bytes {
        return Err("response body exceeds size limit".to_owned());
    }
    Ok(InternalHttpResponse {
        status,
        headers,
        body: decoded,
    })
}

fn decode_chunked(mut data: &[u8], max_body_bytes: usize) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| "malformed chunked response: missing size line".to_owned())?;
        let size_line = std::str::from_utf8(&data[..line_end])
            .map_err(|_| "malformed chunked response size line".to_owned())?;
        let size_text = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| format!("invalid chunk size {size_text:?}"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err("truncated chunked response body".to_owned());
        }
        if output.len() + size > max_body_bytes {
            return Err("chunked response body exceeds size limit".to_owned());
        }
        output.extend_from_slice(&data[..size]);
        if &data[size..size + 2] != b"\r\n" {
            return Err("malformed chunked response: missing chunk terminator".to_owned());
        }
        data = &data[size + 2..];
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_response_handles_content_length_and_chunked_bodies() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhello";
        let response = parse_response(raw, 1024).expect("parsed");
        assert_eq!(response.status, 200);
        assert_eq!(response.header("content-type"), Some("text/plain"));
        assert_eq!(response.body, b"hello");

        let chunked =
            b"HTTP/1.1 202 Accepted\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let response = parse_response(chunked, 1024).expect("chunked parsed");
        assert_eq!(response.status, 202);
        assert_eq!(response.body, b"hello");
    }

    #[test]
    fn parse_response_rejects_oversized_and_truncated_bodies() {
        let oversized = b"HTTP/1.1 200 OK\r\nContent-Length: 200\r\n\r\n".to_vec();
        assert!(parse_response(&oversized, 100).is_err());
        let truncated = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc";
        assert!(parse_response(truncated, 100).is_err());
    }
}
