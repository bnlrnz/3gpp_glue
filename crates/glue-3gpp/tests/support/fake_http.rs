#![allow(dead_code)]
//! Test-only local HTTP server on 127.0.0.1:0.
//!
//! Routes are keyed by `(method, decoded_path)`; response sequences repeat
//! their final entry and cover status failures, redirects, chunked bodies,
//! truncated bodies, declared lengths, stalls and directory HTML pages.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct FakeHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub declared_length: Option<u64>,
    pub chunked: bool,
    pub truncate_after: Option<usize>,
    pub stall_ms: u64,
}

impl Default for FakeHttpResponse {
    fn default() -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: Vec::new(),
            declared_length: None,
            chunked: false,
            truncate_after: None,
            stall_ms: 0,
        }
    }
}

impl FakeHttpResponse {
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            body: body.into(),
            ..Self::default()
        }
    }

    pub fn status(status: u16) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn declared_length(mut self, length: u64) -> Self {
        self.declared_length = Some(length);
        self
    }

    pub fn chunked(mut self) -> Self {
        self.chunked = true;
        self
    }

    pub fn truncate_after(mut self, bytes: usize) -> Self {
        self.truncate_after = Some(bytes);
        self
    }

    pub fn stall_ms(mut self, millis: u64) -> Self {
        self.stall_ms = millis;
        self
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    /// Raw request target (percent-encoded path and any query).
    pub target: String,
    /// Percent-decoded path without query.
    pub path: String,
    /// Lowercased header names with trimmed values, in request order.
    pub headers: Vec<(String, String)>,
}

impl RecordedRequest {
    /// First value for a case-insensitive header name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == &name.to_ascii_lowercase())
            .map(|(_, value)| value.as_str())
    }
}

struct RouteEntry {
    responses: Vec<FakeHttpResponse>,
    next: usize,
}

struct Inner {
    routes: Mutex<HashMap<(String, String), RouteEntry>>,
    requests: Mutex<Vec<RecordedRequest>>,
    stop: AtomicBool,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

pub struct FakeHttpServer {
    addr: SocketAddr,
    inner: Arc<Inner>,
    accept_thread: Option<JoinHandle<()>>,
}

impl FakeHttpServer {
    pub fn start() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let inner = Arc::new(Inner {
            routes: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            workers: Mutex::new(Vec::new()),
        });
        let accept_inner = Arc::clone(&inner);
        let accept_thread = thread::spawn(move || {
            while !accept_inner.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let worker_inner = Arc::clone(&accept_inner);
                        let handle = thread::spawn(move || handle_connection(stream, worker_inner));
                        accept_inner.workers.lock().unwrap().push(handle);
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            inner,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn add_route(&self, method: &str, path: &str, response: FakeHttpResponse) {
        self.set_sequence(method, path, vec![response]);
    }

    pub fn set_sequence(&self, method: &str, path: &str, responses: Vec<FakeHttpResponse>) {
        assert!(!responses.is_empty(), "route sequence must not be empty");
        self.inner.routes.lock().unwrap().insert(
            (method.to_ascii_uppercase(), path.to_string()),
            RouteEntry { responses, next: 0 },
        );
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.inner.requests.lock().unwrap().clone()
    }

    pub fn request_count(&self, method: &str, path: &str) -> usize {
        let method = method.to_ascii_uppercase();
        self.inner
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == method && request.path == path)
            .count()
    }

    pub fn total_requests(&self) -> usize {
        self.inner.requests.lock().unwrap().len()
    }
}

impl Drop for FakeHttpServer {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let workers: Vec<JoinHandle<()>> = {
            let mut guard = self.inner.workers.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        for handle in workers {
            let _ = handle.join();
        }
    }
}

fn handle_connection(stream: TcpStream, inner: Arc<Inner>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let mut reader = match stream.try_clone() {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let mut writer = stream;

    let mut raw = Vec::new();
    let mut buffer = [0u8; 1024];
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if inner.stop.load(Ordering::SeqCst) {
            return;
        }
        match reader.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => {
                raw.extend_from_slice(&buffer[..read]);
                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                if raw.len() > 32 * 1024 || Instant::now() >= deadline {
                    return;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if Instant::now() >= deadline {
                    return;
                }
            }
            Err(_) => return,
        }
    }

    let request_text = String::from_utf8_lossy(&raw);
    let request_line = request_text.lines().next().unwrap_or("");
    let headers = request_text
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("/").to_string();
    let raw_path = target.split('?').next().unwrap_or("/");
    let path = percent_decode_path(raw_path);
    inner.requests.lock().unwrap().push(RecordedRequest {
        method: method.clone(),
        target,
        path: path.clone(),
        headers,
    });

    let response = {
        let mut routes = inner.routes.lock().unwrap();
        let key = (method.clone(), path.clone());
        let entry = if routes.contains_key(&key) {
            routes.get_mut(&key)
        } else if method == "HEAD" {
            routes.get_mut(&("GET".to_string(), path.clone()))
        } else {
            None
        };
        match entry {
            Some(entry) if !entry.responses.is_empty() => Some({
                let index = entry.next.min(entry.responses.len() - 1);
                entry.next += 1;
                entry.responses[index].clone()
            }),
            _ => None,
        }
    };
    let response = response.unwrap_or_else(|| FakeHttpResponse::status(404));

    if response.stall_ms > 0 {
        sleep_interruptible(Duration::from_millis(response.stall_ms), &inner.stop);
        if inner.stop.load(Ordering::SeqCst) {
            return;
        }
    }

    write_response(&mut writer, &method, &response, &inner.stop);
}

fn write_response(
    writer: &mut TcpStream,
    method: &str,
    response: &FakeHttpResponse,
    stop: &AtomicBool,
) {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\n",
        response.status,
        reason_phrase(response.status)
    );
    let has_content_length = response
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    let has_transfer_encoding = response
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"));
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if response.chunked {
        if !has_transfer_encoding {
            head.push_str("Transfer-Encoding: chunked\r\n");
        }
    } else if !has_content_length {
        let length = response
            .declared_length
            .unwrap_or(response.body.len() as u64);
        head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    head.push_str("\r\n");
    if writer.write_all(head.as_bytes()).is_err() {
        return;
    }

    if method == "HEAD" {
        let _ = writer.flush();
        return;
    }

    if let Some(limit) = response.truncate_after {
        let cut = limit.min(response.body.len());
        let _ = writer.write_all(&response.body[..cut]);
        let _ = writer.flush();
        return;
    }

    if response.chunked {
        for chunk in response.body.chunks(8) {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let prefix = format!("{:x}\r\n", chunk.len());
            if writer.write_all(prefix.as_bytes()).is_err()
                || writer.write_all(chunk).is_err()
                || writer.write_all(b"\r\n").is_err()
            {
                return;
            }
        }
        let _ = writer.write_all(b"0\r\n\r\n");
        let _ = writer.flush();
        return;
    }

    let _ = writer.write_all(&response.body);
    let _ = writer.flush();
}

fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

fn percent_decode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                decoded.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
