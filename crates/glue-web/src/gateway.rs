//! Streaming reverse-proxy engine for the Mirko public gateway (S7-05).
//!
//! The supervisor public gateway resolves a public slug to a session's
//! internal Unix socket and forwards the request with the `/<slug>` prefix
//! stripped. This module implements only the transport engine (no registry,
//! slug lookup, authentication or session-specific routes), so it can be
//! driven directly by tests and composed by the S7-13 gateway router.
//!
//! # Behaviour
//!
//! - Requests are encoded as HTTP/1.1 over a [`tokio::net::UnixStream`] with
//!   `Host: localhost` and `Connection: close`. Hop-by-hop headers (including
//!   any header named in `Connection`) are stripped, request bodies are
//!   streamed as `Content-Length` or `Transfer-Encoding: chunked` and capped at
//!   [`GatewayConfig::max_request_bytes`] (oversize requests return `413`).
//! - Responses are parsed with bounded headers, streamed without buffering
//!   (Content-Length, chunked decoding, or connection-close framing) and
//!   returned with end-to-end headers preserved (including multiple
//!   `Set-Cookie`). `text/event-stream` responses always get
//!   `X-Accel-Buffering: no`. Hop-by-hop response headers are stripped.
//! - Only connect and response-header waits have timeouts. Response bodies
//!   (SSE streams and large artifacts) have no total timeout. Dropping the
//!   downstream body closes the upstream socket and stops the pump task.
//! - Errors map to generic downstream responses (`400`, `413`, `502`, `503`,
//!   `504`); internal details are never sent to the client.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, BodyDataStream, Bytes};
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

/// Default timeout for establishing a Unix-socket connection to a session.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Default timeout for receiving the upstream response headers.
pub const DEFAULT_RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
/// Default maximum size of the upstream response header section.
pub const DEFAULT_MAX_RESPONSE_HEADER_BYTES: usize = 64 * 1024;
/// Default maximum number of concurrent proxied requests/streams.
pub const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 256;
/// Maximum public slug length accepted by [`validate_public_slug`].
pub const MAX_PUBLIC_SLUG_BYTES: usize = 128;
/// Maximum request target (path + query) length accepted by the gateway.
pub const MAX_REQUEST_TARGET_BYTES: usize = 16 * 1024;
/// Maximum chunk-size line length accepted from an upstream chunked body.
const MAX_CHUNK_LINE_BYTES: usize = 1024;
/// Bounded channel depth between the upstream pump and the downstream body.
const STREAM_CHANNEL_CAPACITY: usize = 32;
/// Size of each upstream read when streaming a response body.
const READ_BUFFER_BYTES: usize = 16 * 1024;

/// Slugs that must not be allocated to sessions because they collide with
/// supervisor/gateway or conventional public routes. Matching is
/// case-insensitive.
pub const RESERVED_SLUGS: &[&str] = &[
    "admin",
    "api",
    "assets",
    "favicon.ico",
    "health",
    "healthz",
    "internal",
    "login",
    "logout",
    "metrics",
    "robots.txt",
    "static",
    "status",
];

/// Gateway engine limits and timeouts. Values are deliberately injectable so
/// tests can exercise short timeouts and small body/header bounds.
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// Maximum request body bytes forwarded upstream; oversize requests are
    /// rejected with `413`. Defaults to the configured gateway limit (1 MiB).
    pub max_request_bytes: u64,
    /// Maximum upstream response header section bytes (including final CRLF).
    pub max_response_header_bytes: usize,
    /// Timeout for connecting to the upstream Unix socket.
    pub connect_timeout: Duration,
    /// Timeout for receiving upstream response headers (never applies to body
    /// streaming).
    pub response_header_timeout: Duration,
    /// Maximum concurrent in-flight proxied requests/streams. Requests over
    /// the limit receive `503` immediately instead of queueing unboundedly.
    pub max_concurrent_requests: usize,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            max_request_bytes: glue_core::config::DEFAULT_GATEWAY_MAX_REQUEST_BYTES,
            max_response_header_bytes: DEFAULT_MAX_RESPONSE_HEADER_BYTES,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            response_header_timeout: DEFAULT_RESPONSE_HEADER_TIMEOUT,
            max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
        }
    }
}

/// Typed gateway failures. Client-facing responses are always generic; the
/// rich message is for logs/tests only.
#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("invalid gateway request: {0}")]
    InvalidRequest(String),
    #[error("invalid gateway path: {0}")]
    InvalidPath(String),
    #[error("request body exceeds {limit} bytes")]
    BodyTooLarge { limit: u64 },
    #[error("gateway concurrency limit reached")]
    ConcurrencyLimit,
    #[error("failed to connect to upstream socket {}: {source}", path.display())]
    Connect {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(
        "timed out connecting to upstream socket {} after {:?}",
        path.display(),
        timeout
    )]
    ConnectTimeout { path: PathBuf, timeout: Duration },
    #[error("timed out waiting for upstream response headers after {timeout:?}")]
    HeaderTimeout { timeout: Duration },
    #[error("malformed upstream response: {0}")]
    MalformedResponse(String),
}

impl GatewayError {
    /// HTTP status returned to the public client for this failure.
    pub fn status_code(&self) -> StatusCode {
        match self {
            GatewayError::InvalidRequest(_) | GatewayError::InvalidPath(_) => {
                StatusCode::BAD_REQUEST
            }
            GatewayError::BodyTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            GatewayError::ConcurrencyLimit => StatusCode::SERVICE_UNAVAILABLE,
            GatewayError::Connect { .. } | GatewayError::MalformedResponse(_) => {
                StatusCode::BAD_GATEWAY
            }
            GatewayError::ConnectTimeout { .. } | GatewayError::HeaderTimeout { .. } => {
                StatusCode::GATEWAY_TIMEOUT
            }
        }
    }
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        generic_error_response(self.status_code())
    }
}

/// Generic public error response with no upstream/session details.
pub fn generic_error_response(status: StatusCode) -> Response {
    let text = status.canonical_reason().unwrap_or("request failed");
    let mut response = (status, text.to_owned()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Generic `404 Not Found` used for unknown gateway slugs.
pub fn generic_not_found() -> Response {
    generic_error_response(StatusCode::NOT_FOUND)
}

/// Returns whether `slug` collides with reserved supervisor/gateway routes.
pub fn is_reserved_slug(slug: &str) -> bool {
    RESERVED_SLUGS
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(slug))
}

/// Validates a public session slug: 1..=128 ASCII alphanumeric/`-`/`_` bytes
/// and not reserved. The same lexical rule as `meetings.session_slug`.
pub fn validate_public_slug(slug: &str) -> Result<(), GatewayError> {
    if slug.is_empty() || slug.len() > MAX_PUBLIC_SLUG_BYTES {
        return Err(GatewayError::InvalidPath(
            "slug must be 1..=128 bytes".to_owned(),
        ));
    }
    if !slug
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(GatewayError::InvalidPath(
            "slug contains unsupported characters".to_owned(),
        ));
    }
    if is_reserved_slug(slug) {
        return Err(GatewayError::InvalidPath("slug is reserved".to_owned()));
    }
    Ok(())
}

/// Returns whether a header is hop-by-hop and must not be forwarded across the
/// gateway in either direction.
pub fn is_hop_by_hop_header(name: &HeaderName) -> bool {
    let name = name.as_str();
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
            | "http2-settings"
    ) || name.starts_with("proxy-")
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn contains_ctl_or_space(value: &str) -> bool {
    value
        .bytes()
        .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\')
}

fn validate_percent_encoded_segment(segment: &str) -> Result<Vec<u8>, GatewayError> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = bytes
                    .get(index + 1)
                    .copied()
                    .and_then(hex_value)
                    .ok_or_else(|| {
                        GatewayError::InvalidPath("malformed percent-encoding in path".to_owned())
                    })?;
                let low = bytes
                    .get(index + 2)
                    .copied()
                    .and_then(hex_value)
                    .ok_or_else(|| {
                        GatewayError::InvalidPath("malformed percent-encoding in path".to_owned())
                    })?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    if decoded
        .iter()
        .any(|byte| *byte < 0x20 || *byte == 0x7f || matches!(*byte, b'/' | b'\\'))
    {
        return Err(GatewayError::InvalidPath(
            "encoded control or separator in path".to_owned(),
        ));
    }
    if decoded.as_slice() == b"." || decoded.as_slice() == b".." {
        return Err(GatewayError::InvalidPath(
            "dot path segments are not allowed".to_owned(),
        ));
    }
    Ok(decoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn validate_path(path: &str) -> Result<(), GatewayError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(GatewayError::InvalidPath(
            "path must start with `/`".to_owned(),
        ));
    }
    if path.len() > MAX_REQUEST_TARGET_BYTES {
        return Err(GatewayError::InvalidPath("path is too long".to_owned()));
    }
    if contains_ctl_or_space(path) {
        return Err(GatewayError::InvalidPath(
            "path contains control or unsafe characters".to_owned(),
        ));
    }
    for segment in path[1..].split('/') {
        validate_percent_encoded_segment(segment)?;
    }
    Ok(())
}

fn canonical_prefix(prefix: Option<&str>) -> Result<Option<String>, GatewayError> {
    let Some(prefix) = prefix else {
        return Ok(None);
    };
    if prefix.is_empty() || prefix == "/" {
        return Ok(None);
    }
    if !prefix.starts_with('/') {
        return Err(GatewayError::InvalidPath(
            "prefix must start with `/`".to_owned(),
        ));
    }
    if prefix.contains('?') || prefix.contains('#') {
        return Err(GatewayError::InvalidPath(
            "prefix must not contain a query or fragment".to_owned(),
        ));
    }
    let trimmed = prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(None);
    }
    validate_path(trimmed)?;
    Ok(Some(trimmed.to_owned()))
}

/// Strips an optional gateway prefix from an origin-form request target,
/// preserving the query string. `/slug/api/x?y=1` becomes `/api/x?y=1`; an
/// exact `/slug` match (with or without trailing slash) becomes `/`.
///
/// Paths are validated strictly: absolute targets, control characters,
/// backslashes, malformed percent escapes, encoded separators and dot-segment
/// traversal (literal or percent-encoded) are rejected. Queries are kept raw
/// but must not contain raw controls, whitespace or fragments.
pub fn sanitize_upstream_path(
    raw_path_and_query: &str,
    strip_prefix: Option<&str>,
) -> Result<String, GatewayError> {
    if raw_path_and_query.is_empty() {
        return Err(GatewayError::InvalidPath(
            "request target is empty".to_owned(),
        ));
    }
    if raw_path_and_query.len() > MAX_REQUEST_TARGET_BYTES {
        return Err(GatewayError::InvalidPath(
            "request target is too long".to_owned(),
        ));
    }
    if !raw_path_and_query.starts_with('/') {
        return Err(GatewayError::InvalidPath(
            "only origin-form request targets are supported".to_owned(),
        ));
    }
    if raw_path_and_query.contains('#') {
        return Err(GatewayError::InvalidPath(
            "request target must not contain a fragment".to_owned(),
        ));
    }
    let (raw_path, query) = match raw_path_and_query.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (raw_path_and_query, None),
    };
    validate_path(raw_path)?;
    let prefix = canonical_prefix(strip_prefix)?;
    let mut target = match prefix {
        None => raw_path.to_owned(),
        Some(prefix) => {
            if raw_path == prefix {
                "/".to_owned()
            } else if let Some(rest) = raw_path.strip_prefix(&prefix) {
                if rest.starts_with('/') {
                    if rest.is_empty() {
                        "/".to_owned()
                    } else {
                        rest.to_owned()
                    }
                } else {
                    return Err(GatewayError::InvalidPath(
                        "request path does not match gateway prefix".to_owned(),
                    ));
                }
            } else {
                return Err(GatewayError::InvalidPath(
                    "request path does not match gateway prefix".to_owned(),
                ));
            }
        }
    };
    if target == "/internal" || target.starts_with("/internal/") {
        return Err(GatewayError::InvalidPath(
            "internal paths are not proxied".to_owned(),
        ));
    }
    if let Some(query) = query {
        if query
            .bytes()
            .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\')
        {
            return Err(GatewayError::InvalidPath(
                "query contains control or unsafe characters".to_owned(),
            ));
        }
        target.push('?');
        target.push_str(query);
    }
    Ok(target)
}

fn header_value_is_safe(value: &HeaderValue) -> bool {
    !value
        .as_bytes()
        .iter()
        .any(|byte| (*byte < 0x20 && *byte != b'\t') || *byte == 0x7f)
}

fn connection_tokens<'a>(
    headers: impl IntoIterator<Item = &'a HeaderValue>,
) -> HashSet<HeaderName> {
    let mut tokens = HashSet::new();
    for value in headers {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for token in text.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            if let Ok(name) = HeaderName::from_bytes(token.to_ascii_lowercase().as_bytes()) {
                tokens.insert(name);
            }
        }
    }
    tokens
}

/// Returns sanitized end-to-end request headers (hop-by-hop headers, any
/// `Connection`-listed headers, `Host`, `Content-Length` and `Expect` removed).
pub fn sanitize_request_headers(
    headers: &HeaderMap,
) -> Result<Vec<(HeaderName, HeaderValue)>, GatewayError> {
    let connection = connection_tokens(headers.get_all(header::CONNECTION).iter());
    let mut sanitized = Vec::new();
    for (name, value) in headers.iter() {
        if is_hop_by_hop_header(name)
            || connection.contains(name)
            || name == header::HOST
            || name == header::CONTENT_LENGTH
            || name == header::EXPECT
        {
            continue;
        }
        if !header_value_is_safe(value) {
            return Err(GatewayError::InvalidRequest(format!(
                "invalid request header value for {name}"
            )));
        }
        sanitized.push((name.clone(), value.clone()));
    }
    Ok(sanitized)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestFraming {
    Empty,
    ContentLength(u64),
    Chunked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeclaredRequestFraming {
    None,
    ContentLength(u64),
    Chunked,
}

fn inspect_request_framing(
    headers: &HeaderMap,
    max_bytes: u64,
) -> Result<DeclaredRequestFraming, GatewayError> {
    let mut content_length: Option<u64> = None;
    for value in headers.get_all(header::CONTENT_LENGTH) {
        let text = value
            .to_str()
            .map_err(|_| GatewayError::InvalidRequest("invalid Content-Length".to_owned()))?
            .trim();
        let parsed = text
            .parse::<u64>()
            .map_err(|_| GatewayError::InvalidRequest("invalid Content-Length".to_owned()))?;
        match content_length {
            Some(existing) if existing != parsed => {
                return Err(GatewayError::InvalidRequest(
                    "conflicting Content-Length headers".to_owned(),
                ));
            }
            _ => content_length = Some(parsed),
        }
    }

    let mut chunked = false;
    let mut saw_transfer_encoding = false;
    for value in headers.get_all(header::TRANSFER_ENCODING) {
        saw_transfer_encoding = true;
        let text = value
            .to_str()
            .map_err(|_| GatewayError::InvalidRequest("invalid Transfer-Encoding".to_owned()))?;
        let tokens: Vec<String> = text
            .split(',')
            .map(|token| token.trim().to_ascii_lowercase())
            .filter(|token| !token.is_empty())
            .collect();
        if tokens.len() == 1 && tokens[0] == "chunked" {
            chunked = true;
        } else if !tokens.is_empty() {
            return Err(GatewayError::InvalidRequest(
                "unsupported request Transfer-Encoding".to_owned(),
            ));
        }
    }
    if saw_transfer_encoding && content_length.is_some() {
        return Err(GatewayError::InvalidRequest(
            "request has both Content-Length and Transfer-Encoding".to_owned(),
        ));
    }
    if let Some(length) = content_length {
        if length > max_bytes {
            return Err(GatewayError::BodyTooLarge { limit: max_bytes });
        }
        return Ok(DeclaredRequestFraming::ContentLength(length));
    }
    if chunked {
        return Ok(DeclaredRequestFraming::Chunked);
    }
    Ok(DeclaredRequestFraming::None)
}

struct RequestBodySource {
    stream: Pin<Box<BodyDataStream>>,
    pending: Option<Bytes>,
}

impl RequestBodySource {
    fn new(body: Body) -> Self {
        Self {
            stream: Box::pin(body.into_data_stream()),
            pending: None,
        }
    }

    fn push_back(&mut self, bytes: Bytes) {
        self.pending = Some(bytes);
    }

    async fn next_chunk(&mut self) -> Option<Result<Bytes, axum::Error>> {
        if let Some(bytes) = self.pending.take() {
            return Some(Ok(bytes));
        }
        loop {
            match self.stream.next().await {
                Some(Ok(bytes)) if bytes.is_empty() => continue,
                other => return other,
            }
        }
    }
}

/// Streaming Unix-socket gateway engine with bounded concurrency.
#[derive(Clone)]
pub struct GatewayProxy {
    config: GatewayConfig,
    permits: Arc<Semaphore>,
}

impl GatewayProxy {
    /// Creates a proxy with the supplied limits/timeouts.
    pub fn new(config: GatewayConfig) -> Self {
        let permits = Arc::new(Semaphore::new(config.max_concurrent_requests.max(1)));
        Self { config, permits }
    }

    /// Returns the active configuration.
    pub fn config(&self) -> &GatewayConfig {
        &self.config
    }

    /// Proxies `request` to the upstream Unix socket at `socket`, optionally
    /// stripping `strip_prefix` (for example `/slug`) from the path and
    /// forwarding the remaining path and query string.
    pub async fn forward(
        &self,
        request: Request<Body>,
        socket: &Path,
        strip_prefix: Option<&str>,
    ) -> Response {
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return generic_error_response(StatusCode::SERVICE_UNAVAILABLE),
        };
        match self
            .forward_inner(request, socket, strip_prefix, permit)
            .await
        {
            Ok(response) => response,
            Err(error) => error.into_response(),
        }
    }

    async fn forward_inner(
        &self,
        request: Request<Body>,
        socket: &Path,
        strip_prefix: Option<&str>,
        permit: OwnedSemaphorePermit,
    ) -> Result<Response, GatewayError> {
        let (parts, body) = request.into_parts();
        let method = parts.method;
        validate_method(&method)?;
        let target = upstream_target(&parts.uri, strip_prefix)?;
        let sanitized_headers = sanitize_request_headers(&parts.headers)?;
        let max_request_bytes = self.config.max_request_bytes;
        let declared = inspect_request_framing(&parts.headers, max_request_bytes)?;

        let mut body_source = RequestBodySource::new(body);
        let framing = match declared {
            DeclaredRequestFraming::None => {
                // Peek an undeclared body stream (for example HTTP/2 or a
                // manually built request without Content-Length). Once a
                // chunk is observed, stream with chunked framing so arbitrarily
                // large bodies remain unbuffered.
                match body_source.next_chunk().await {
                    Some(Ok(bytes)) => {
                        if bytes.len() as u64 > max_request_bytes {
                            return Err(GatewayError::BodyTooLarge {
                                limit: max_request_bytes,
                            });
                        }
                        body_source.push_back(bytes);
                        RequestFraming::Chunked
                    }
                    Some(Err(_)) => {
                        return Err(GatewayError::InvalidRequest(
                            "failed to read request body".to_owned(),
                        ))
                    }
                    None => RequestFraming::Empty,
                }
            }
            DeclaredRequestFraming::ContentLength(0) => RequestFraming::Empty,
            DeclaredRequestFraming::ContentLength(length) => RequestFraming::ContentLength(length),
            DeclaredRequestFraming::Chunked => RequestFraming::Chunked,
        };

        let stream = connect_upstream(
            socket,
            self.config.connect_timeout,
            UnixStream::connect(socket),
        )
        .await?;

        let request_head = encode_request_head(&method, &target, &sanitized_headers, framing);
        let (mut read_half, mut write_half) = stream.into_split();
        write_half
            .write_all(&request_head)
            .await
            .map_err(|source| GatewayError::Connect {
                path: socket.to_path_buf(),
                source,
            })?;

        let mut body_fut = Box::pin(forward_request_body(
            &mut write_half,
            &mut body_source,
            framing,
            max_request_bytes,
        ));
        let mut head_fut = Box::pin(read_response_head(
            &mut read_half,
            self.config.max_response_header_bytes,
            self.config.response_header_timeout,
        ));

        let mut body_result: Option<Result<(), BodyForwardError>> = None;
        let head_result = loop {
            if let Some(result) = body_result.take() {
                match result {
                    Ok(()) => break head_fut.as_mut().await,
                    Err(BodyForwardError::TooLarge) => {
                        return Err(GatewayError::BodyTooLarge {
                            limit: max_request_bytes,
                        })
                    }
                    Err(BodyForwardError::InvalidRequest(message)) => {
                        return Err(GatewayError::InvalidRequest(message))
                    }
                    Err(BodyForwardError::Io) => {
                        // The upstream may have responded early and closed.
                        break head_fut.as_mut().await;
                    }
                }
            }
            tokio::select! {
                result = body_fut.as_mut() => {
                    body_result = Some(result);
                }
                result = head_fut.as_mut() => {
                    break result;
                }
            }
        };
        drop(body_fut);
        let (head, leftover) = match head_result {
            Ok(value) => value,
            Err(HeadError::Timeout) => {
                return Err(GatewayError::HeaderTimeout {
                    timeout: self.config.response_header_timeout,
                })
            }
            Err(HeadError::Malformed(message)) => {
                return Err(GatewayError::MalformedResponse(message))
            }
            Err(HeadError::Io(source)) => {
                return Err(GatewayError::MalformedResponse(format!(
                    "upstream connection failed before headers: {source}"
                )))
            }
        };
        drop(head_fut);

        let (response_headers, no_body) = build_response_headers(&head, &method)?;
        let mut response = Response::new(Body::empty());
        *response.status_mut() = head.status;
        *response.headers_mut() = response_headers;

        let needs_pump = !no_body && !matches!(head.framing, UpstreamFraming::ContentLength(0));
        if !needs_pump {
            drop(write_half);
            drop(read_half);
            drop(permit);
            return Ok(response);
        }

        let (sender, receiver) = mpsc::channel::<Result<Bytes, io::Error>>(STREAM_CHANNEL_CAPACITY);
        let max_header_bytes = self.config.max_response_header_bytes;
        let framing = head.framing;
        let permit_for_task = permit;
        tokio::spawn(async move {
            let _permit = permit_for_task;
            // Keep the request write half open until the response body stream
            // completes. Shutting it down early sends a client half-close that
            // HTTP/1.1 servers such as hyper interpret as a cancelled/aborted
            // request, causing streaming responses (SSE) to end after headers.
            let _write_half = write_half;
            let upstream = BufferedUpstream::new(read_half, leftover);
            pump_upstream_body(upstream, framing, sender, max_header_bytes).await;
        });
        *response.body_mut() = Body::from_stream(ReceiverStream::new(receiver));
        Ok(response)
    }
}

async fn connect_upstream<F>(
    socket: &Path,
    timeout: Duration,
    connect: F,
) -> Result<UnixStream, GatewayError>
where
    F: Future<Output = io::Result<UnixStream>>,
{
    match tokio::time::timeout(timeout, connect).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(source)) => Err(GatewayError::Connect {
            path: socket.to_path_buf(),
            source,
        }),
        Err(_) => Err(GatewayError::ConnectTimeout {
            path: socket.to_path_buf(),
            timeout,
        }),
    }
}

fn validate_method(method: &Method) -> Result<(), GatewayError> {
    let text = method.as_str();
    if text.is_empty() || !text.bytes().all(is_token_byte) {
        return Err(GatewayError::InvalidRequest(
            "invalid HTTP method".to_owned(),
        ));
    }
    Ok(())
}

fn upstream_target(uri: &Uri, strip_prefix: Option<&str>) -> Result<String, GatewayError> {
    if uri.scheme().is_some() || uri.authority().is_some() {
        return Err(GatewayError::InvalidPath(
            "absolute-form request targets are not allowed".to_owned(),
        ));
    }
    let path_and_query = uri
        .path_and_query()
        .map(|value| value.as_str())
        .ok_or_else(|| GatewayError::InvalidPath("request target is missing".to_owned()))?;
    sanitize_upstream_path(path_and_query, strip_prefix)
}

fn encode_request_head(
    method: &Method,
    target: &str,
    headers: &[(HeaderName, HeaderValue)],
    framing: RequestFraming,
) -> Vec<u8> {
    let mut head = Vec::with_capacity(256);
    head.extend_from_slice(method.as_str().as_bytes());
    head.push(b' ');
    head.extend_from_slice(target.as_bytes());
    head.extend_from_slice(b" HTTP/1.1\r\nHost: localhost\r\n");
    for (name, value) in headers {
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    match framing {
        RequestFraming::Empty => head.extend_from_slice(b"Content-Length: 0\r\n"),
        RequestFraming::ContentLength(length) => {
            head.extend_from_slice(format!("Content-Length: {length}\r\n").as_bytes());
        }
        RequestFraming::Chunked => {
            head.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
        }
    }
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    head
}

#[derive(Debug)]
enum BodyForwardError {
    TooLarge,
    InvalidRequest(String),
    Io,
}

async fn forward_request_body(
    write_half: &mut OwnedWriteHalf,
    body_source: &mut RequestBodySource,
    framing: RequestFraming,
    max_bytes: u64,
) -> Result<(), BodyForwardError> {
    match framing {
        RequestFraming::Empty => Ok(()),
        RequestFraming::ContentLength(expected) => {
            let mut forwarded: u64 = 0;
            while let Some(chunk) = body_source.next_chunk().await {
                let chunk = chunk.map_err(|_| {
                    BodyForwardError::InvalidRequest("failed to read request body".to_owned())
                })?;
                if chunk.is_empty() {
                    continue;
                }
                let next_total = forwarded.saturating_add(chunk.len() as u64);
                if next_total > max_bytes {
                    return Err(BodyForwardError::TooLarge);
                }
                if next_total > expected {
                    return Err(BodyForwardError::InvalidRequest(
                        "request body is longer than Content-Length".to_owned(),
                    ));
                }
                write_half
                    .write_all(&chunk)
                    .await
                    .map_err(|_| BodyForwardError::Io)?;
                forwarded = next_total;
            }
            if forwarded != expected {
                return Err(BodyForwardError::InvalidRequest(
                    "request body is shorter than Content-Length".to_owned(),
                ));
            }
            Ok(())
        }
        RequestFraming::Chunked => {
            let mut forwarded: u64 = 0;
            while let Some(chunk) = body_source.next_chunk().await {
                let chunk = chunk.map_err(|_| {
                    BodyForwardError::InvalidRequest("failed to read request body".to_owned())
                })?;
                if chunk.is_empty() {
                    continue;
                }
                let next_total = forwarded.saturating_add(chunk.len() as u64);
                if next_total > max_bytes {
                    return Err(BodyForwardError::TooLarge);
                }
                let size_line = format!("{:x}\r\n", chunk.len());
                write_half
                    .write_all(size_line.as_bytes())
                    .await
                    .map_err(|_| BodyForwardError::Io)?;
                write_half
                    .write_all(&chunk)
                    .await
                    .map_err(|_| BodyForwardError::Io)?;
                write_half
                    .write_all(b"\r\n")
                    .await
                    .map_err(|_| BodyForwardError::Io)?;
                forwarded = next_total;
            }
            write_half
                .write_all(b"0\r\n\r\n")
                .await
                .map_err(|_| BodyForwardError::Io)?;
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpstreamFraming {
    ContentLength(u64),
    Chunked,
    Close,
}

struct UpstreamHead {
    status: StatusCode,
    headers: Vec<(HeaderName, HeaderValue)>,
    framing: UpstreamFraming,
    content_length: Option<u64>,
}

enum HeadError {
    Timeout,
    Malformed(String),
    Io(io::Error),
}

async fn read_response_head(
    reader: &mut OwnedReadHalf,
    max_header_bytes: usize,
    timeout: Duration,
) -> Result<(UpstreamHead, Vec<u8>), HeadError> {
    match tokio::time::timeout(timeout, read_response_head_inner(reader, max_header_bytes)).await {
        Err(_) => Err(HeadError::Timeout),
        Ok(result) => result,
    }
}

async fn read_response_head_inner(
    reader: &mut OwnedReadHalf,
    max_header_bytes: usize,
) -> Result<(UpstreamHead, Vec<u8>), HeadError> {
    let max_header_bytes = max_header_bytes.max(4);
    let mut raw = Vec::new();
    let mut temp = [0_u8; 8192];
    loop {
        if let Some(position) = find_header_end(&raw) {
            let head_end = position + 4;
            if head_end > max_header_bytes {
                return Err(HeadError::Malformed(
                    "upstream response headers exceed limit".to_owned(),
                ));
            }
            let head = parse_response_head(&raw[..position])?;
            let leftover = raw[position + 4..].to_vec();
            return Ok((head, leftover));
        }
        if raw.len() > max_header_bytes {
            return Err(HeadError::Malformed(
                "upstream response headers exceed limit".to_owned(),
            ));
        }
        match reader.read(&mut temp).await {
            Ok(0) => {
                return Err(HeadError::Malformed(
                    "upstream closed before sending response headers".to_owned(),
                ))
            }
            Ok(read) => raw.extend_from_slice(&temp[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(HeadError::Io(error)),
        }
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_response_head(head_bytes: &[u8]) -> Result<UpstreamHead, HeadError> {
    let head_text = std::str::from_utf8(head_bytes)
        .map_err(|_| HeadError::Malformed("response headers are not valid UTF-8".to_owned()))?;
    let mut lines = head_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| HeadError::Malformed("missing response status line".to_owned()))?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts
        .next()
        .ok_or_else(|| HeadError::Malformed("missing HTTP version".to_owned()))?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(HeadError::Malformed(
            "unsupported upstream HTTP version".to_owned(),
        ));
    }
    let code = status_parts
        .next()
        .ok_or_else(|| HeadError::Malformed("missing status code".to_owned()))?;
    if code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(HeadError::Malformed(
            "malformed upstream status code".to_owned(),
        ));
    }
    let status = code
        .parse::<u16>()
        .ok()
        .filter(|code| (100..=599).contains(code))
        .and_then(|code| StatusCode::from_u16(code).ok())
        .ok_or_else(|| HeadError::Malformed("invalid upstream status code".to_owned()))?;

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            return Err(HeadError::Malformed(
                "unexpected empty header line".to_owned(),
            ));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(HeadError::Malformed(
                "malformed upstream header line".to_owned(),
            ));
        };
        if name.is_empty() || !name.bytes().all(is_token_byte) {
            return Err(HeadError::Malformed(
                "invalid upstream header name".to_owned(),
            ));
        }
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| HeadError::Malformed("invalid upstream header name".to_owned()))?;
        let value = value.trim_matches(|character| character == ' ' || character == '\t');
        if value
            .bytes()
            .any(|byte| (byte < 0x20 && byte != b'\t') || byte == 0x7f)
        {
            return Err(HeadError::Malformed(
                "invalid upstream header value".to_owned(),
            ));
        }
        let value = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| HeadError::Malformed("invalid upstream header value".to_owned()))?;
        headers.push((name, value));
    }

    let mut content_length: Option<u64> = None;
    for (name, value) in &headers {
        if name != header::CONTENT_LENGTH {
            continue;
        }
        let text = value
            .to_str()
            .map_err(|_| HeadError::Malformed("invalid upstream Content-Length".to_owned()))?;
        for part in text.split(',') {
            let parsed = part
                .trim()
                .parse::<u64>()
                .map_err(|_| HeadError::Malformed("invalid upstream Content-Length".to_owned()))?;
            match content_length {
                Some(existing) if existing != parsed => {
                    return Err(HeadError::Malformed(
                        "conflicting upstream Content-Length headers".to_owned(),
                    ))
                }
                _ => content_length = Some(parsed),
            }
        }
    }

    let mut chunked = false;
    let mut saw_transfer_encoding = false;
    for (name, value) in &headers {
        if name != header::TRANSFER_ENCODING {
            continue;
        }
        saw_transfer_encoding = true;
        let text = value
            .to_str()
            .map_err(|_| HeadError::Malformed("invalid upstream Transfer-Encoding".to_owned()))?;
        let tokens: Vec<String> = text
            .split(',')
            .map(|token| token.trim().to_ascii_lowercase())
            .filter(|token| !token.is_empty())
            .collect();
        if tokens.len() == 1 && tokens[0] == "chunked" {
            chunked = true;
        } else if !tokens.is_empty() {
            return Err(HeadError::Malformed(
                "unsupported upstream Transfer-Encoding".to_owned(),
            ));
        }
    }
    if saw_transfer_encoding && !chunked {
        return Err(HeadError::Malformed(
            "invalid upstream Transfer-Encoding".to_owned(),
        ));
    }
    let framing = if chunked {
        UpstreamFraming::Chunked
    } else if let Some(length) = content_length {
        UpstreamFraming::ContentLength(length)
    } else {
        UpstreamFraming::Close
    };
    Ok(UpstreamHead {
        status,
        headers,
        framing,
        content_length: if chunked { None } else { content_length },
    })
}

fn build_response_headers(
    head: &UpstreamHead,
    method: &Method,
) -> Result<(HeaderMap, bool), GatewayError> {
    let connection = connection_tokens(
        head.headers
            .iter()
            .filter(|(name, _)| name == header::CONNECTION)
            .map(|(_, value)| value),
    );
    let mut output = HeaderMap::new();
    let mut is_sse = false;
    for (name, value) in &head.headers {
        if is_hop_by_hop_header(name) || connection.contains(name) || name == header::CONTENT_LENGTH
        {
            continue;
        }
        if name == header::CONTENT_TYPE {
            if let Ok(text) = value.to_str() {
                if text
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("text/event-stream")
                {
                    is_sse = true;
                }
            }
        }
        output.append(name.clone(), value.clone());
    }

    let is_head = method == Method::HEAD;
    let status_forbids_body = matches!(
        head.status,
        StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::RESET_CONTENT
    ) || head.status.is_informational();
    let no_body = is_head || status_forbids_body;
    if is_head && !status_forbids_body {
        if let Some(length) = head.content_length {
            output.insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&length.to_string()).map_err(|_| {
                    GatewayError::MalformedResponse("invalid upstream Content-Length".to_owned())
                })?,
            );
        }
    } else if !no_body {
        if let UpstreamFraming::ContentLength(length) = head.framing {
            output.insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&length.to_string()).map_err(|_| {
                    GatewayError::MalformedResponse("invalid upstream Content-Length".to_owned())
                })?,
            );
        }
    }
    if is_sse {
        output.insert(
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );
    }
    Ok((output, no_body))
}

struct BufferedUpstream {
    reader: OwnedReadHalf,
    buffer: Vec<u8>,
}

impl BufferedUpstream {
    fn new(reader: OwnedReadHalf, leftover: Vec<u8>) -> Self {
        Self {
            reader,
            buffer: leftover,
        }
    }

    async fn fill(
        &mut self,
        sender: &mpsc::Sender<Result<Bytes, io::Error>>,
    ) -> Result<bool, PumpError> {
        let mut temp = [0_u8; READ_BUFFER_BYTES];
        loop {
            let read_result = tokio::select! {
                biased;
                _ = sender.closed() => return Err(PumpError::ClientGone),
                result = self.reader.read(&mut temp) => result,
            };
            match read_result {
                Ok(0) => return Ok(false),
                Ok(read) => {
                    self.buffer.extend_from_slice(&temp[..read]);
                    return Ok(true);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(PumpError::Io(error)),
            }
        }
    }

    async fn read_line(
        &mut self,
        sender: &mpsc::Sender<Result<Bytes, io::Error>>,
        max_len: usize,
    ) -> Result<Vec<u8>, PumpError> {
        loop {
            if let Some(position) = self.buffer.windows(2).position(|window| window == b"\r\n") {
                if position > max_len {
                    return Err(PumpError::Malformed("upstream chunk line too long"));
                }
                let line = self.buffer[..position].to_vec();
                self.buffer.drain(..position + 2);
                return Ok(line);
            }
            if self.buffer.len() > max_len {
                return Err(PumpError::Malformed("upstream chunk line too long"));
            }
            if !self.fill(sender).await? {
                return Err(PumpError::Malformed(
                    "unexpected end of upstream chunked body",
                ));
            }
        }
    }

    async fn read_exact_bytes(
        &mut self,
        sender: &mpsc::Sender<Result<Bytes, io::Error>>,
        count: usize,
    ) -> Result<Vec<u8>, PumpError> {
        while self.buffer.len() < count {
            if !self.fill(sender).await? {
                return Err(PumpError::Malformed(
                    "unexpected end of upstream chunked body",
                ));
            }
        }
        Ok(self.buffer.drain(..count).collect())
    }
}

enum PumpError {
    ClientGone,
    Malformed(&'static str),
    Io(io::Error),
}

async fn send_body_chunk(
    sender: &mpsc::Sender<Result<Bytes, io::Error>>,
    bytes: Bytes,
) -> Result<(), PumpError> {
    if bytes.is_empty() {
        return Ok(());
    }
    sender
        .send(Ok(bytes))
        .await
        .map_err(|_| PumpError::ClientGone)
}

async fn stream_fixed_length(
    upstream: &mut BufferedUpstream,
    sender: &mpsc::Sender<Result<Bytes, io::Error>>,
    length: u64,
) -> Result<(), PumpError> {
    let mut remaining = length;
    while remaining > 0 {
        if upstream.buffer.is_empty() && !upstream.fill(sender).await? {
            return Err(PumpError::Malformed("upstream body truncated"));
        }
        let take = remaining.min(upstream.buffer.len() as u64) as usize;
        let chunk: Vec<u8> = upstream.buffer.drain(..take).collect();
        remaining -= take as u64;
        send_body_chunk(sender, Bytes::from(chunk)).await?;
    }
    Ok(())
}

async fn stream_until_close(
    upstream: &mut BufferedUpstream,
    sender: &mpsc::Sender<Result<Bytes, io::Error>>,
) -> Result<(), PumpError> {
    loop {
        if !upstream.buffer.is_empty() {
            let chunk = std::mem::take(&mut upstream.buffer);
            send_body_chunk(sender, Bytes::from(chunk)).await?;
        }
        if !upstream.fill(sender).await? {
            return Ok(());
        }
    }
}

fn parse_chunk_size(line: &[u8]) -> Result<u64, PumpError> {
    let text = std::str::from_utf8(line)
        .map_err(|_| PumpError::Malformed("invalid upstream chunk size line"))?;
    let size_text = text.split(';').next().unwrap_or("").trim();
    if size_text.is_empty() || size_text.len() > 16 {
        return Err(PumpError::Malformed("invalid upstream chunk size"));
    }
    if !size_text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(PumpError::Malformed("invalid upstream chunk size"));
    }
    u64::from_str_radix(size_text, 16)
        .map_err(|_| PumpError::Malformed("invalid upstream chunk size"))
}

async fn stream_chunked(
    upstream: &mut BufferedUpstream,
    sender: &mpsc::Sender<Result<Bytes, io::Error>>,
    max_trailer_bytes: usize,
) -> Result<(), PumpError> {
    loop {
        let line = upstream.read_line(sender, MAX_CHUNK_LINE_BYTES).await?;
        let size = parse_chunk_size(&line)?;
        if size == 0 {
            let mut trailer_bytes = 0_usize;
            loop {
                let trailer = upstream.read_line(sender, max_trailer_bytes).await?;
                if trailer.is_empty() {
                    return Ok(());
                }
                trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
                if trailer_bytes > max_trailer_bytes {
                    return Err(PumpError::Malformed("upstream trailers too large"));
                }
            }
        }
        let mut remaining = size;
        while remaining > 0 {
            if upstream.buffer.is_empty() && !upstream.fill(sender).await? {
                return Err(PumpError::Malformed(
                    "unexpected end of upstream chunked body",
                ));
            }
            let take = remaining.min(upstream.buffer.len() as u64) as usize;
            let chunk: Vec<u8> = upstream.buffer.drain(..take).collect();
            remaining -= take as u64;
            send_body_chunk(sender, Bytes::from(chunk)).await?;
        }
        let terminator = upstream.read_exact_bytes(sender, 2).await?;
        if terminator != b"\r\n" {
            return Err(PumpError::Malformed("invalid upstream chunk terminator"));
        }
    }
}

async fn pump_upstream_body(
    mut upstream: BufferedUpstream,
    framing: UpstreamFraming,
    sender: mpsc::Sender<Result<Bytes, io::Error>>,
    max_trailer_bytes: usize,
) {
    let result = match framing {
        UpstreamFraming::ContentLength(length) => {
            stream_fixed_length(&mut upstream, &sender, length).await
        }
        UpstreamFraming::Chunked => stream_chunked(&mut upstream, &sender, max_trailer_bytes).await,
        UpstreamFraming::Close => stream_until_close(&mut upstream, &sender).await,
    };
    match result {
        Ok(()) | Err(PumpError::ClientGone) => {}
        Err(PumpError::Malformed(message)) => {
            let _ = sender
                .send(Err(io::Error::new(io::ErrorKind::InvalidData, message)))
                .await;
        }
        Err(PumpError::Io(error)) => {
            let _ = sender.send(Err(error)).await;
        }
    }
}

impl fmt::Debug for GatewayProxy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GatewayProxy")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::*;

    #[tokio::test]
    async fn connect_timeout_maps_to_gateway_timeout() {
        let path = Path::new("/tmp/glue-gateway-timeout-test.sock");
        let error = connect_upstream(
            path,
            Duration::from_millis(10),
            std::future::pending::<io::Result<UnixStream>>(),
        )
        .await
        .expect_err("pending connect should time out");
        assert!(matches!(error, GatewayError::ConnectTimeout { .. }));
        assert_eq!(error.status_code(), StatusCode::GATEWAY_TIMEOUT);
    }

    #[tokio::test]
    async fn connect_error_maps_to_bad_gateway() {
        let path = Path::new("/tmp/glue-gateway-timeout-test.sock");
        let error = connect_upstream(
            path,
            Duration::from_millis(10),
            std::future::ready(Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "refused",
            ))),
        )
        .await
        .expect_err("connect error should surface");
        assert!(matches!(error, GatewayError::Connect { .. }));
        assert_eq!(error.status_code(), StatusCode::BAD_GATEWAY);
    }
}
