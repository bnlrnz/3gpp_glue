//! Offline integration tests for the streaming Unix-socket gateway engine
//! (S7-05): fake upstreams over temporary Unix sockets, SSE/chunked streaming,
//! header sanitization, path/prefix safety, limits, timeouts and disconnect
//! cleanup. No external network, no real services and no shell commands.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use glue_web::gateway::{
    generic_not_found, is_reserved_slug, sanitize_upstream_path, validate_public_slug,
    GatewayConfig, GatewayError, GatewayProxy,
};
use http_body_util::BodyExt;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

// ---------------------------------------------------------------------------
// Fake upstream harness
// ---------------------------------------------------------------------------

struct Upstream {
    _dir: TempDir,
    path: PathBuf,
    task: JoinHandle<()>,
}

impl Upstream {
    fn spawn<F, Fut>(handler: F) -> Self
    where
        F: Fn(UnixStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let dir = tempfile::tempdir().expect("upstream tempdir");
        let path = dir.path().join("upstream.sock");
        let std_listener =
            std::os::unix::net::UnixListener::bind(&path).expect("bind fake upstream socket");
        std_listener
            .set_nonblocking(true)
            .expect("set fake upstream nonblocking");
        let listener = UnixListener::from_std(std_listener).expect("adopt tokio listener");
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let handler = Arc::clone(&handler);
                                connections.spawn(async move { handler(stream).await });
                            }
                            Err(_) => break,
                        }
                    }
                    joined = connections.join_next(), if !connections.is_empty() => {
                        let _ = joined;
                    }
                }
            }
            connections.abort_all();
        });
        Self {
            _dir: dir,
            path,
            task,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn headers_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

async fn read_more(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> bool {
    let mut temp = [0_u8; 8192];
    loop {
        match stream.read(&mut temp).await {
            Ok(0) => return false,
            Ok(read) => {
                buffer.extend_from_slice(&temp[..read]);
                return true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

async fn read_line(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> String {
    loop {
        if let Some(position) = buffer.windows(2).position(|window| window == b"\r\n") {
            let line = String::from_utf8(buffer[..position].to_vec()).expect("line utf8");
            buffer.drain(..position + 2);
            return line;
        }
        assert!(read_more(stream, buffer).await, "upstream needs line");
    }
}

async fn read_request(stream: &mut UnixStream) -> CapturedRequest {
    let mut buffer = Vec::new();
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        assert!(
            read_more(stream, &mut buffer).await,
            "upstream expected request headers"
        );
    };
    let head = String::from_utf8(buffer[..header_end].to_vec()).expect("request head utf8");
    let mut lines = head.split("\r\n");
    let request_line = lines.next().expect("request line");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().expect("method").to_owned();
    let target = parts.next().expect("target").to_owned();
    let version = parts.next().expect("version").to_owned();
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':').expect("request header colon");
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    buffer.drain(..header_end + 4);

    let header_value = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    let chunked = header_value("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    let content_length = header_value("content-length").and_then(|value| value.parse().ok());
    let body = if chunked {
        let mut body = Vec::new();
        loop {
            let line = read_line(stream, &mut buffer).await;
            let size_text = line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16).expect("chunk size");
            if size == 0 {
                loop {
                    let trailer = read_line(stream, &mut buffer).await;
                    if trailer.is_empty() {
                        break;
                    }
                }
                break;
            }
            while buffer.len() < size + 2 {
                assert!(
                    read_more(stream, &mut buffer).await,
                    "upstream expected chunk data"
                );
            }
            body.extend_from_slice(&buffer[..size]);
            assert_eq!(&buffer[size..size + 2], b"\r\n");
            buffer.drain(..size + 2);
        }
        body
    } else if let Some(length) = content_length {
        while buffer.len() < length {
            assert!(
                read_more(stream, &mut buffer).await,
                "upstream expected fixed body"
            );
        }
        buffer[..length].to_vec()
    } else {
        Vec::new()
    };
    CapturedRequest {
        method,
        target,
        version,
        headers,
        body,
    }
}

fn raw_response(status_line: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut raw = format!("HTTP/1.1 {status_line}\r\n").into_bytes();
    for (name, value) in headers {
        raw.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    raw.extend_from_slice(b"\r\n");
    raw.extend_from_slice(body);
    raw
}

fn response_with_length(status_line: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let length = body.len().to_string();
    let mut all_headers = headers.to_vec();
    all_headers.push(("Content-Length", length.as_str()));
    raw_response(status_line, &all_headers, body)
}

async fn write_all(stream: &mut UnixStream, bytes: &[u8]) {
    stream.write_all(bytes).await.expect("write response");
    stream.flush().await.expect("flush response");
}

async fn write_chunk<W: AsyncWrite + Unpin>(writer: &mut W, data: &[u8]) -> std::io::Result<()> {
    writer
        .write_all(format!("{:x}\r\n", data.len()).as_bytes())
        .await?;
    writer.write_all(data).await?;
    writer.write_all(b"\r\n").await?;
    writer.flush().await
}

// ---------------------------------------------------------------------------
// Engine helpers
// ---------------------------------------------------------------------------

fn default_proxy() -> GatewayProxy {
    GatewayProxy::new(GatewayConfig::default())
}

fn request(method: &str, uri: &str, headers: &[(&str, &str)], body: Body) -> Request {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(body).expect("build request")
}

async fn collect_response(response: Response) -> (StatusCode, HeaderMap, Vec<u8>) {
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

type CaptureSlot = Arc<Mutex<Option<oneshot::Sender<CapturedRequest>>>>;

fn capture_request() -> (CaptureSlot, oneshot::Receiver<CapturedRequest>) {
    let (sender, receiver) = oneshot::channel();
    (Arc::new(Mutex::new(Some(sender))), receiver)
}

fn take_capture(capture: &CaptureSlot, request: CapturedRequest) {
    if let Some(sender) = capture.lock().expect("capture lock").take() {
        let _ = sender.send(request);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn normal_json_request_forwarding_and_response_header_filtering() {
    let (capture, captured_rx) = capture_request();
    let upstream = Upstream::spawn(move |mut stream| {
        let capture = Arc::clone(&capture);
        async move {
            let request = read_request(&mut stream).await;
            take_capture(&capture, request);
            let body = br#"{"ok":true}"#;
            let raw = response_with_length(
                "201 Created",
                &[
                    ("Content-Type", "application/json"),
                    ("Cache-Control", "no-store"),
                    ("Location", "/slug/next"),
                    ("ETag", "\"abc\""),
                    ("Content-Disposition", "inline; filename=\"x.json\""),
                    ("Content-Range", "bytes 0-6/7"),
                    ("Accept-Ranges", "bytes"),
                    ("X-Accel-Buffering", "yes"),
                    ("X-Keep", "kept"),
                    ("Set-Cookie", "a=1; Path=/slug; HttpOnly"),
                    ("Set-Cookie", "b=2; Path=/slug; Secure"),
                    ("Connection", "close, x-hop-drop"),
                    ("X-Hop-Drop", "drop-me"),
                    ("Keep-Alive", "timeout=5"),
                    ("Proxy-Authenticate", "Basic realm=x"),
                ],
                body,
            );
            write_all(&mut stream, &raw).await;
        }
    });

    let proxy = default_proxy();
    let req = request(
        "POST",
        "/slug/api/x?a=1&b=two",
        &[
            ("host", "public.example"),
            ("content-type", "application/json"),
            ("accept", "application/json"),
            ("cookie", "glue_session=abc; theme=dark"),
            ("x-csrf-token", "token-123"),
            ("last-event-id", "42"),
            ("range", "bytes=0-10"),
            ("if-none-match", "\"etag\""),
            ("authorization", "Bearer local-token"),
            ("connection", "close, x-remove-me"),
            ("x-remove-me", "secret-hop"),
            ("keep-alive", "timeout=5"),
            ("proxy-authorization", "Basic abc"),
            ("te", "trailers"),
            ("trailer", "X-Trailer"),
            ("x-keep", "value"),
            ("content-length", "7"),
            ("expect", "100-continue"),
        ],
        Body::from("payload"),
    );
    let response = proxy.forward(req, upstream.path(), Some("/slug")).await;
    let (status, headers, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body, br#"{"ok":true}"#);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/slug/next");
    assert_eq!(headers.get(header::ETAG).unwrap(), "\"abc\"");
    assert_eq!(
        headers.get(header::CONTENT_DISPOSITION).unwrap(),
        "inline; filename=\"x.json\""
    );
    assert_eq!(headers.get(header::CONTENT_RANGE).unwrap(), "bytes 0-6/7");
    assert_eq!(headers.get(header::ACCEPT_RANGES).unwrap(), "bytes");
    assert_eq!(headers.get("x-accel-buffering").unwrap(), "yes");
    assert_eq!(headers.get("x-keep").unwrap(), "kept");
    assert_eq!(headers.get(header::CONTENT_LENGTH).unwrap(), "11");
    let cookies: Vec<&str> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(
        cookies,
        vec!["a=1; Path=/slug; HttpOnly", "b=2; Path=/slug; Secure"]
    );
    for stripped in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "x-hop-drop",
        "transfer-encoding",
    ] {
        assert!(
            headers.get(stripped).is_none(),
            "expected {stripped} stripped"
        );
    }

    let captured = timeout(Duration::from_secs(1), captured_rx)
        .await
        .expect("captured request")
        .expect("capture payload");
    assert_eq!(captured.method, "POST");
    assert_eq!(captured.target, "/api/x?a=1&b=two");
    assert_eq!(captured.version, "HTTP/1.1");
    assert_eq!(captured.header("host"), Some("localhost"));
    assert_eq!(captured.header("content-length"), Some("7"));
    assert_eq!(captured.header("connection"), Some("close"));
    assert_eq!(captured.body, b"payload");
    for (name, value) in [
        ("content-type", "application/json"),
        ("accept", "application/json"),
        ("cookie", "glue_session=abc; theme=dark"),
        ("x-csrf-token", "token-123"),
        ("last-event-id", "42"),
        ("range", "bytes=0-10"),
        ("if-none-match", "\"etag\""),
        ("authorization", "Bearer local-token"),
        ("x-keep", "value"),
    ] {
        assert_eq!(captured.header(name), Some(value), "header {name}");
    }
    for stripped in [
        "keep-alive",
        "x-remove-me",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "expect",
    ] {
        assert!(
            captured.header(stripped).is_none(),
            "expected request header {stripped} stripped"
        );
    }
    assert_eq!(captured.headers_all("host").len(), 1);
    assert_eq!(captured.headers_all("content-length").len(), 1);
}

#[tokio::test]
async fn chunked_request_body_streams_and_undeclared_body_uses_chunked_framing() {
    let (capture, captured_rx) = capture_request();
    let upstream = Upstream::spawn(move |mut stream| {
        let capture = Arc::clone(&capture);
        async move {
            let request = read_request(&mut stream).await;
            take_capture(&capture, request);
            write_all(
                &mut stream,
                &response_with_length("200 OK", &[("Content-Type", "text/plain")], b"ok"),
            )
            .await;
        }
    });

    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    chunk_tx
        .send(Ok(Bytes::from_static(b"part-one-")))
        .await
        .expect("send chunk one");
    chunk_tx
        .send(Ok(Bytes::from_static(b"part-two")))
        .await
        .expect("send chunk two");
    drop(chunk_tx);
    let body = Body::from_stream(ReceiverStream::new(chunk_rx));

    let proxy = default_proxy();
    let response = proxy
        .forward(
            request(
                "PUT",
                "/slug/upload?name=x",
                &[("transfer-encoding", "chunked")],
                body,
            ),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"ok");
    let captured = timeout(Duration::from_secs(1), captured_rx)
        .await
        .expect("captured chunked request")
        .expect("capture payload");
    assert_eq!(captured.method, "PUT");
    assert_eq!(captured.target, "/upload?name=x");
    assert_eq!(captured.header("transfer-encoding"), Some("chunked"));
    assert!(captured.header("content-length").is_none());
    assert_eq!(captured.body, b"part-one-part-two");

    // An undeclared body (no Content-Length or Transfer-Encoding header, as in
    // HTTP/2 or direct engine calls) is detected and forwarded chunked.
    let (capture2, captured_rx2) = capture_request();
    let upstream2 = Upstream::spawn(move |mut stream| {
        let capture = Arc::clone(&capture2);
        async move {
            let request = read_request(&mut stream).await;
            take_capture(&capture, request);
            write_all(&mut stream, &response_with_length("200 OK", &[], b"ok")).await;
        }
    });
    let response = proxy
        .forward(
            request("POST", "/slug/stream", &[], Body::from("undeclared body")),
            upstream2.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"ok");
    let captured = timeout(Duration::from_secs(1), captured_rx2)
        .await
        .expect("captured undeclared request")
        .expect("capture payload");
    assert_eq!(captured.header("transfer-encoding"), Some("chunked"));
    assert!(captured.header("content-length").is_none());
    assert_eq!(captured.body, b"undeclared body");
}

#[tokio::test]
async fn sse_streams_first_frame_before_upstream_completes() {
    let release = Arc::new(Notify::new());
    let release_handler = Arc::clone(&release);
    let upstream = Upstream::spawn(move |mut stream| {
        let release = Arc::clone(&release_handler);
        async move {
            let request = read_request(&mut stream).await;
            assert_eq!(request.method, "GET");
            assert_eq!(request.target, "/api/events?after=1");
            assert_eq!(request.header("last-event-id"), Some("1"));
            assert_eq!(request.header("cookie"), Some("glue_session=abc"));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nX-Accel-Buffering: yes\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await
                .expect("write SSE headers");
            stream.flush().await.expect("flush SSE headers");
            write_chunk(&mut stream, b"data: first\n\n")
                .await
                .expect("write first frame");
            release.notified().await;
            write_chunk(&mut stream, b"data: second\n\n")
                .await
                .expect("write second frame");
            stream
                .write_all(b"0\r\n\r\n")
                .await
                .expect("write chunk terminator");
            stream.flush().await.expect("flush terminator");
        }
    });

    let proxy = default_proxy();
    let response = proxy
        .forward(
            request(
                "GET",
                "/slug/api/events?after=1",
                &[("last-event-id", "1"), ("cookie", "glue_session=abc")],
                Body::empty(),
            ),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/event-stream; charset=utf-8"
    );
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-cache"
    );
    assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");
    assert!(response.headers().get(header::CONTENT_LENGTH).is_none());

    let mut body = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(1), body.next())
        .await
        .expect("first SSE frame should arrive before upstream release")
        .expect("body stream item")
        .expect("body chunk");
    let first_text = String::from_utf8(first.to_vec()).expect("utf8 frame");
    assert!(first_text.contains("data: first"), "{first_text:?}");
    assert!(!first_text.contains("data: second"), "{first_text:?}");

    release.notify_one();
    let mut combined = String::new();
    while let Some(item) = timeout(Duration::from_secs(1), body.next())
        .await
        .expect("second frame should arrive")
    {
        let item = item.expect("chunk");
        combined.push_str(std::str::from_utf8(&item).expect("utf8"));
    }
    assert!(combined.contains("data: second"), "{combined:?}");
}

#[tokio::test]
async fn sse_connection_close_body_streams_without_buffering() {
    let release = Arc::new(Notify::new());
    let release_handler = Arc::clone(&release);
    let upstream = Upstream::spawn(move |mut stream| {
        let release = Arc::clone(&release_handler);
        async move {
            let _request = read_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await
                .expect("write SSE close headers");
            stream.flush().await.expect("flush SSE headers");
            stream
                .write_all(b"data: one\n\n")
                .await
                .expect("write first close frame");
            stream.flush().await.expect("flush first close frame");
            release.notified().await;
            stream
                .write_all(b"data: two\n\n")
                .await
                .expect("write second close frame");
            stream.flush().await.expect("flush second close frame");
        }
    });

    let response = default_proxy()
        .forward(
            request("GET", "/slug/events", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");
    let mut body = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(1), body.next())
        .await
        .expect("first connection-close frame")
        .expect("item")
        .expect("chunk");
    assert!(String::from_utf8_lossy(&first).contains("data: one"));
    release.notify_one();
    let mut combined = String::new();
    while let Some(item) = timeout(Duration::from_secs(1), body.next())
        .await
        .expect("second connection-close frame")
    {
        combined.push_str(&String::from_utf8_lossy(&item.expect("chunk")));
    }
    assert!(combined.contains("data: two"), "{combined:?}");
}

#[tokio::test]
async fn prefix_stripping_and_path_validation_reject_traversal_and_absolute_uris() {
    assert_eq!(
        sanitize_upstream_path("/slug/api/x?y=1", Some("/slug")).unwrap(),
        "/api/x?y=1"
    );
    assert_eq!(sanitize_upstream_path("/slug", Some("/slug")).unwrap(), "/");
    assert_eq!(
        sanitize_upstream_path("/slug/", Some("/slug")).unwrap(),
        "/"
    );
    assert_eq!(
        sanitize_upstream_path("/slug?x=1", Some("/slug")).unwrap(),
        "/?x=1"
    );
    assert_eq!(
        sanitize_upstream_path("/slug/api?file=../x&q=%2e%2e", Some("/slug")).unwrap(),
        "/api?file=../x&q=%2e%2e"
    );
    assert_eq!(
        sanitize_upstream_path("/a/b?c=d", None).unwrap(),
        "/a/b?c=d"
    );
    assert_eq!(
        sanitize_upstream_path("/a/b?c=d", Some("/")).unwrap(),
        "/a/b?c=d"
    );
    assert_eq!(
        sanitize_upstream_path("/slug/api", Some("/slug/")).unwrap(),
        "/api"
    );

    for (target, prefix) in [
        ("/other/api", Some("/slug")),
        ("/slugger/api", Some("/slug")),
        ("/slug/%2e%2e/secret", Some("/slug")),
        ("/slug/%2E%2E/secret", Some("/slug")),
        ("/slug/%2e%2e%2fsecret", Some("/slug")),
        ("/slug/a%2fb", Some("/slug")),
        ("/slug/a%5cb", Some("/slug")),
        ("/slug/../secret", Some("/slug")),
        ("/slug/./x", Some("/slug")),
        ("/slug/%00", Some("/slug")),
        ("/slug/%0d%0aX: y", Some("/slug")),
        ("/slug/a b", Some("/slug")),
        ("/slug/a\\b", Some("/slug")),
        ("http://evil.example/slug/x", Some("/slug")),
        ("slug/api", Some("/slug")),
        ("/slug#frag", Some("/slug")),
        ("/slug/%zz", Some("/slug")),
        ("/slug/api?bad=1 2", Some("/slug")),
        ("/slug/internal", Some("/slug")),
        ("/slug/internal/v1/health", Some("/slug")),
        ("/slug/internal/v1/supervisor/sync", Some("/slug")),
    ] {
        assert!(
            sanitize_upstream_path(target, prefix).is_err(),
            "expected {target:?} with prefix {prefix:?} to be rejected"
        );
    }

    let (capture, captured_rx) = capture_request();
    let upstream = Upstream::spawn(move |mut stream| {
        let capture = Arc::clone(&capture);
        async move {
            let request = read_request(&mut stream).await;
            take_capture(&capture, request);
            write_all(&mut stream, &response_with_length("200 OK", &[], b"ok")).await;
        }
    });
    let proxy = default_proxy();
    let response = proxy
        .forward(
            request("GET", "/slug?q=1", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"ok");
    let captured = timeout(Duration::from_secs(1), captured_rx)
        .await
        .expect("captured root request")
        .expect("capture payload");
    assert_eq!(captured.target, "/?q=1");

    // Absolute-form URIs are rejected before connecting to any upstream.
    let response = proxy
        .forward(
            request("GET", "http://evil.example/slug/api", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(String::from_utf8(body).unwrap(), "Bad Request");

    assert!(validate_public_slug("sa3-901").is_ok());
    assert!(validate_public_slug("SA3_901").is_ok());
    for invalid in ["", "a/b", "a.b", "a b", "a#b", "health", "API", "login"] {
        assert!(
            validate_public_slug(invalid).is_err(),
            "expected slug {invalid:?} rejected"
        );
    }
    let too_long = "a".repeat(129);
    assert!(validate_public_slug(&too_long).is_err());
    assert!(is_reserved_slug("Static"));
    assert!(is_reserved_slug("favicon.ico"));
    let not_found = generic_not_found();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn no_body_statuses_head_chunked_and_connection_close_responses() {
    let upstream = Upstream::spawn(|mut stream| async move {
        let request = read_request(&mut stream).await;
        match request.target.as_str() {
            "/no-content" => {
                write_all(
                    &mut stream,
                    b"HTTP/1.1 204 No Content\r\nETag: \"n\"\r\nConnection: close\r\n\r\n",
                )
                .await;
            }
            "/not-modified" => {
                write_all(
                    &mut stream,
                    b"HTTP/1.1 304 Not Modified\r\nETag: \"x\"\r\n\r\n",
                )
                .await;
            }
            "/head" => {
                assert_eq!(request.method, "HEAD");
                write_all(
                    &mut stream,
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 1234\r\n\r\n",
                )
                .await;
            }
            "/chunked" => {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhe",
                    )
                    .await
                    .expect("write partial chunked response");
                sleep(Duration::from_millis(10)).await;
                stream
                    .write_all(b"llo\r\n6\r\n world\r\n0\r\n\r\n")
                    .await
                    .expect("write remaining chunked response");
                stream.flush().await.expect("flush chunked response");
            }
            "/close" => {
                write_all(
                    &mut stream,
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nclose body",
                )
                .await;
            }
            other => panic!("unexpected upstream target {other}"),
        }
    });
    let proxy = default_proxy();

    let response = proxy
        .forward(
            request("GET", "/slug/no-content", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, headers, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    assert_eq!(headers.get(header::ETAG).unwrap(), "\"n\"");
    assert!(headers.get(header::CONTENT_LENGTH).is_none());
    assert!(headers.get(header::TRANSFER_ENCODING).is_none());

    let response = proxy
        .forward(
            request("GET", "/slug/not-modified", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, headers, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(headers.get(header::ETAG).unwrap(), "\"x\"");
    assert!(headers.get(header::CONTENT_LENGTH).is_none());

    let response = proxy
        .forward(
            request("HEAD", "/slug/head", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, headers, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(headers.get(header::CONTENT_LENGTH).unwrap(), "1234");
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "text/plain");

    let response = proxy
        .forward(
            request("GET", "/slug/chunked", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, headers, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"hello world");
    assert!(headers.get(header::TRANSFER_ENCODING).is_none());
    assert!(headers.get(header::CONTENT_LENGTH).is_none());

    let response = proxy
        .forward(
            request("GET", "/slug/close", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, headers, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"close body");
    assert!(headers.get(header::CONTENT_LENGTH).is_none());
}

#[tokio::test]
async fn oversize_request_bodies_are_rejected_with_413() {
    let contacted = Arc::new(AtomicBool::new(false));
    let contacted_handler = Arc::clone(&contacted);
    let upstream = Upstream::spawn(move |mut stream| {
        let contacted = Arc::clone(&contacted_handler);
        async move {
            contacted.store(true, Ordering::SeqCst);
            let mut buffer = [0_u8; 1024];
            while let Ok(read) = stream.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
            }
        }
    });
    let proxy = GatewayProxy::new(GatewayConfig {
        max_request_bytes: 16,
        ..GatewayConfig::default()
    });

    let response = proxy
        .forward(
            request(
                "POST",
                "/slug/upload",
                &[("content-length", "17")],
                Body::from("0123456789abcdefg"),
            ),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(String::from_utf8(body).unwrap(), "Payload Too Large");
    assert!(!contacted.load(Ordering::SeqCst));

    let response = proxy
        .forward(
            request("POST", "/slug/upload", &[], Body::from("0123456789abcdefg")),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, _) = collect_response(response).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!contacted.load(Ordering::SeqCst));

    // Chunked body that crosses the limit while streaming: the engine has
    // already sent headers, then aborts and returns 413.
    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    chunk_tx
        .send(Ok(Bytes::from_static(b"0123456789")))
        .await
        .expect("first chunk");
    chunk_tx
        .send(Ok(Bytes::from_static(b"abcdefghij")))
        .await
        .expect("second chunk");
    drop(chunk_tx);
    let response = proxy
        .forward(
            request(
                "POST",
                "/slug/upload",
                &[("transfer-encoding", "chunked")],
                Body::from_stream(ReceiverStream::new(chunk_rx)),
            ),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, _) = collect_response(response).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn connect_failure_malformed_upstreams_and_reserved_errors_are_clean() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("missing.sock");
    let proxy = default_proxy();
    let response = proxy
        .forward(
            request("GET", "/slug/x", &[], Body::empty()),
            &missing,
            Some("/slug"),
        )
        .await;
    let (status, headers, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let text = String::from_utf8(body).unwrap();
    assert_eq!(text, "Bad Gateway");
    assert!(!text.contains("missing.sock"));
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");

    let upstream = Upstream::spawn(|mut stream| async move {
        let request = read_request(&mut stream).await;
        match request.target.as_str() {
            "/malformed-status" => {
                write_all(&mut stream, b"NOTHTTP\r\n\r\n").await;
            }
            "/malformed-header" => {
                write_all(&mut stream, b"HTTP/1.1 200 OK\r\nBroken\r\n\r\n").await;
            }
            "/oversized" => {
                let mut raw = b"HTTP/1.1 200 OK\r\nX-Long: ".to_vec();
                raw.extend_from_slice(&[b'a'; 200]);
                raw.extend_from_slice(b"\r\n\r\n");
                write_all(&mut stream, &raw).await;
            }
            "/slow-headers" => {
                sleep(Duration::from_secs(2)).await;
            }
            other => panic!("unexpected target {other}"),
        }
    });

    for target in ["/malformed-status", "/malformed-header"] {
        let response = proxy
            .forward(
                request("GET", &format!("/slug{target}"), &[], Body::empty()),
                upstream.path(),
                Some("/slug"),
            )
            .await;
        let (status, _, body) = collect_response(response).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "target {target}");
        assert_eq!(String::from_utf8(body).unwrap(), "Bad Gateway");
    }

    let limited_proxy = GatewayProxy::new(GatewayConfig {
        max_response_header_bytes: 64,
        ..GatewayConfig::default()
    });
    let response = limited_proxy
        .forward(
            request("GET", "/slug/oversized", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, _) = collect_response(response).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);

    let timeout_proxy = GatewayProxy::new(GatewayConfig {
        connect_timeout: Duration::from_millis(100),
        response_header_timeout: Duration::from_millis(50),
        ..GatewayConfig::default()
    });
    let started = Instant::now();
    let response = timeout_proxy
        .forward(
            request("GET", "/slug/slow-headers", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, body) = collect_response(response).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(String::from_utf8(body).unwrap(), "Gateway Timeout");
    assert!(started.elapsed() < Duration::from_secs(1));

    // Direct error mapping checks for timeout/concurrency variants.
    let error = GatewayError::ConnectTimeout {
        path: PathBuf::from("/tmp/unused.sock"),
        timeout: Duration::from_millis(5),
    };
    assert_eq!(error.status_code(), StatusCode::GATEWAY_TIMEOUT);
    let error = GatewayError::ConcurrencyLimit;
    assert_eq!(error.status_code(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn client_disconnect_drops_upstream_stream_and_stops_pump_task() {
    let closed = Arc::new(Notify::new());
    let closed_handler = Arc::clone(&closed);
    let upstream = Upstream::spawn(move |mut stream| {
        let closed = Arc::clone(&closed_handler);
        async move {
            let request = read_request(&mut stream).await;
            assert_eq!(request.target, "/api/events");
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await
                .expect("write headers");
            write_chunk(&mut stream, b"data: first\n\n")
                .await
                .expect("write first frame");
            let (mut read_half, mut write_half) = stream.into_split();
            let mut read_buffer = [0_u8; 64];
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            interval.tick().await;
            loop {
                tokio::select! {
                    result = read_half.read(&mut read_buffer) => {
                        match result {
                            Ok(0) | Err(_) => {
                                closed.notify_one();
                                return;
                            }
                            Ok(_) => {}
                        }
                    }
                    _ = interval.tick() => {
                        if write_chunk(&mut write_half, b"data: tick\n\n").await.is_err() {
                            closed.notify_one();
                            return;
                        }
                    }
                }
            }
        }
    });

    let response = default_proxy()
        .forward(
            request("GET", "/slug/api/events", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(1), body.next())
        .await
        .expect("first frame")
        .expect("item")
        .expect("chunk");
    assert!(String::from_utf8_lossy(&first).contains("data: first"));
    drop(body);
    timeout(Duration::from_secs(1), closed.notified())
        .await
        .expect("upstream should observe client disconnect");
}

#[tokio::test]
async fn concurrency_limit_returns_503_and_releases_permit() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_handler = Arc::clone(&started);
    let release_handler = Arc::clone(&release);
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_handler = Arc::clone(&requests);
    let upstream = Upstream::spawn(move |mut stream| {
        let started = Arc::clone(&started_handler);
        let release = Arc::clone(&release_handler);
        let requests = Arc::clone(&requests_handler);
        async move {
            let request = read_request(&mut stream).await;
            requests.fetch_add(1, Ordering::SeqCst);
            if request.target == "/slow" {
                started.notify_one();
                release.notified().await;
                write_all(&mut stream, b"HTTP/1.1 204 No Content\r\n\r\n").await;
            } else {
                write_all(&mut stream, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
            }
        }
    });
    let proxy = GatewayProxy::new(GatewayConfig {
        max_concurrent_requests: 1,
        ..GatewayConfig::default()
    });
    let path = upstream.path().to_path_buf();
    let first_proxy = proxy.clone();
    let first = tokio::spawn(async move {
        first_proxy
            .forward(
                request("GET", "/slug/slow", &[], Body::empty()),
                &path,
                Some("/slug"),
            )
            .await
    });
    timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("slow upstream request started");
    let second = proxy
        .forward(
            request("GET", "/slug/fast", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, body) = collect_response(second).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(String::from_utf8(body).unwrap(), "Service Unavailable");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    release.notify_one();
    let first_response = timeout(Duration::from_secs(1), first)
        .await
        .expect("first task completes")
        .expect("join");
    let (status, _, body) = collect_response(first_response).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());

    let third = proxy
        .forward(
            request("GET", "/slug/fast", &[], Body::empty()),
            upstream.path(),
            Some("/slug"),
        )
        .await;
    let (status, _, body) = collect_response(third).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

#[tokio::test]
async fn sse_from_real_axum_hyper_upstream_is_not_cancelled_by_half_close() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("axum.sock");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_handler = Arc::clone(&started);
    let release_handler = Arc::clone(&release);
    let app = axum::Router::new().route(
        "/events",
        axum::routing::get(move || {
            let started = Arc::clone(&started_handler);
            let release = Arc::clone(&release_handler);
            async move {
                let (sender, receiver) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                let _ = sender
                    .send(Ok(Bytes::from_static(b"data: first\n\n")))
                    .await;
                started.notify_one();
                tokio::spawn(async move {
                    release.notified().await;
                    let _ = sender
                        .send(Ok(Bytes::from_static(b"data: second\n\n")))
                        .await;
                });
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .header(header::CACHE_CONTROL, "no-cache")
                    .body(Body::from_stream(ReceiverStream::new(receiver)))
                    .expect("response")
            }
        }),
    );
    let listener = UnixListener::bind(&path).expect("bind axum unix listener");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let response = default_proxy()
        .forward(
            request("GET", "/slug/events", &[], Body::empty()),
            &path,
            Some("/slug"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/event-stream"
    );
    assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");
    let mut body = response.into_body().into_data_stream();
    let first = timeout(Duration::from_secs(2), body.next())
        .await
        .expect("first frame before release")
        .expect("first item")
        .expect("first chunk");
    assert!(String::from_utf8_lossy(&first).contains("data: first"));
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("upstream started streaming");
    release.notify_one();
    let second = timeout(Duration::from_secs(2), body.next())
        .await
        .expect("second frame after release")
        .expect("second item")
        .expect("second chunk");
    assert!(String::from_utf8_lossy(&second).contains("data: second"));
    server.abort();
}
