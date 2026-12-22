//! HTTP/HTTPS backend built on blocking `ureq` with rustls + webpki roots.
//!
//! Redirects are limited to five hops and automatically followed (including
//! cross-origin, because the client sends no credentials, cookies or
//! authorization headers). Automatic transfer decompression is not enabled
//! (`Accept-Encoding: identity`), bodies stream through bounded sinks, and
//! listings parse ordinary Apache/nginx-style `<a href="...">` indexes.

use std::collections::HashSet;
use std::io::{self, Read};
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use regex::Regex;
use url::Url;

use super::config::{RemoteEntry, RemoteMetadata};
use super::error::TransportError;
use super::hash::DataSink;
use super::path::{build_http_url, normalize_remote_path, percent_decode};

const MAX_REDIRECTS: u32 = 5;
const MAX_LISTING_BODY_BYTES: u64 = 4 * 1024 * 1024;

static HREF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<a\b[^>]*?\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'<>`]+))"#)
        .expect("HTTP listing href regex is valid")
});

pub(crate) struct HttpBackend {
    base: Url,
    agent: ureq::Agent,
    timeout: Duration,
}

impl HttpBackend {
    pub(crate) fn new(base_url: &str, timeout: Duration) -> Result<Self, TransportError> {
        let base = validate_base_url(base_url)?;
        let agent = ureq::AgentBuilder::new()
            .timeout(timeout)
            .timeout_connect(timeout)
            .timeout_read(timeout)
            .timeout_write(timeout)
            .redirects(MAX_REDIRECTS)
            .user_agent("glue/0.1")
            .build();
        Ok(Self {
            base,
            agent,
            timeout,
        })
    }

    fn url_for(&self, remote_path: &str, trailing_slash: bool) -> Result<Url, TransportError> {
        build_http_url(&self.base, remote_path, trailing_slash)
    }

    // ureq's Error type is large by design (contains a Response for status
    // errors); boxing it here would add an allocation on every request.
    #[allow(clippy::result_large_err)]
    fn send(&self, method: &str, url: &Url) -> Result<ureq::Response, ureq::Error> {
        self.agent
            .request(method, url.as_str())
            .timeout(self.timeout)
            .set("Accept-Encoding", "identity")
            .call()
    }

    pub(crate) fn list_dir(
        &self,
        remote_dir: &str,
        max_entries: usize,
    ) -> Result<Vec<RemoteEntry>, TransportError> {
        let directory = normalize_remote_path(remote_dir)?;
        let url = self.url_for(&directory, true)?;
        let action = format!("HTTP list {}", url.path());
        let response = self
            .send("GET", &url)
            .map_err(|error| map_ureq_error(error, &action))?;
        let status = response.status();
        if !(200..300).contains(&status) {
            return Err(http_status_error(&action, status));
        }
        if let Some(length) = content_length(&response, &action)? {
            if length > MAX_LISTING_BODY_BYTES {
                return Err(TransportError::TooLarge {
                    limit: MAX_LISTING_BODY_BYTES,
                    context: action,
                });
            }
        }
        let reader = response.into_reader();
        let mut limited = reader.take(MAX_LISTING_BODY_BYTES.saturating_add(1));
        let mut body = Vec::new();
        limited.read_to_end(&mut body).map_err(|source| {
            TransportError::from_io(format!("reading HTTP listing {}", url.path()), source)
        })?;
        if u64::try_from(body.len()).unwrap_or(u64::MAX) > MAX_LISTING_BODY_BYTES {
            return Err(TransportError::TooLarge {
                limit: MAX_LISTING_BODY_BYTES,
                context: action,
            });
        }
        let html = String::from_utf8_lossy(&body);
        parse_http_listing(&html, max_entries)
    }

    pub(crate) fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        let path = normalize_remote_path(remote_path)?;
        let url = self.url_for(&path, false)?;
        let action = format!("HTTP metadata {}", url.path());
        let response = match self.send("HEAD", &url) {
            Ok(response) => response,
            Err(ureq::Error::Status(code, _)) if code == 405 || code == 501 => {
                // Some static servers reject HEAD. Fetch headers with GET and
                // drop the body without reading it.
                self.send("GET", &url)
                    .map_err(|error| map_ureq_error(error, &action))?
            }
            Err(error) => return Err(map_ureq_error(error, &action)),
        };
        let status = response.status();
        if !(200..300).contains(&status) {
            return Err(http_status_error(&action, status));
        }
        let size = content_length(&response, &action)?;
        let modified = response
            .header("Last-Modified")
            .and_then(|value| parse_http_date(value.trim()));
        Ok(RemoteMetadata { size, modified })
    }

    pub(crate) fn download_to(
        &self,
        remote_path: &str,
        sink: &mut dyn DataSink,
        limit: u64,
    ) -> Result<(), TransportError> {
        let path = normalize_remote_path(remote_path)?;
        let url = self.url_for(&path, false)?;
        let action = format!("HTTP download {}", url.path());
        let response = self
            .send("GET", &url)
            .map_err(|error| map_ureq_error(error, &action))?;
        let status = response.status();
        if !(200..300).contains(&status) {
            return Err(http_status_error(&action, status));
        }
        let declared_length = content_length(&response, &action)?;
        if let Some(length) = declared_length {
            if length > limit {
                return Err(TransportError::TooLarge {
                    limit,
                    context: action,
                });
            }
        }

        let mut reader = response.into_reader();
        let mut buffer = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let read = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(TransportError::from_io(
                        format!("reading HTTP body for {path}"),
                        source,
                    ));
                }
            };
            total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            if total > limit {
                return Err(TransportError::TooLarge {
                    limit,
                    context: format!("HTTP download {path}"),
                });
            }
            sink.write_data(&buffer[..read])?;
        }
        if let Some(expected) = declared_length {
            if total != expected {
                return Err(TransportError::Protocol(format!(
                    "HTTP body length mismatch for {path}: expected {expected} bytes, got {total}"
                )));
            }
        }
        Ok(())
    }
}

fn validate_base_url(base_url: &str) -> Result<Url, TransportError> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err(TransportError::Config(
            "HTTP base_url must not be empty".to_string(),
        ));
    }
    let base = Url::parse(trimmed)
        .map_err(|error| TransportError::Config(format!("invalid HTTP base_url: {error}")))?;
    match base.scheme() {
        "http" | "https" => {}
        other => {
            return Err(TransportError::Config(format!(
                "HTTP base_url scheme must be http or https, got {other:?}"
            )));
        }
    }
    if base.host_str().is_none() {
        return Err(TransportError::Config(
            "HTTP base_url must include a host".to_string(),
        ));
    }
    if !base.username().is_empty() || base.password().is_some() {
        return Err(TransportError::Config(
            "HTTP base_url must not contain credentials".to_string(),
        ));
    }
    if base.query().is_some() || base.fragment().is_some() {
        return Err(TransportError::Config(
            "HTTP base_url must not contain a query or fragment".to_string(),
        ));
    }
    Ok(base)
}

fn content_length(response: &ureq::Response, action: &str) -> Result<Option<u64>, TransportError> {
    match response.header("Content-Length") {
        None => Ok(None),
        Some(value) => {
            let value = value.trim();
            if value.is_empty() {
                return Ok(None);
            }
            value.parse::<u64>().map(Some).map_err(|_| {
                TransportError::Protocol(format!(
                    "invalid Content-Length header for {action}: {value:?}"
                ))
            })
        }
    }
}

fn parse_http_date(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = DateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT") {
        return Some(parsed.with_timezone(&Utc));
    }
    DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

fn http_status_error(action: &str, status: u16) -> TransportError {
    let message = format!("{action}: HTTP {status}");
    if status == 408 || status == 429 || (500..600).contains(&status) {
        TransportError::TransientStatus {
            protocol: "HTTP",
            status: Some(status),
            message,
        }
    } else if (400..500).contains(&status) || (300..400).contains(&status) {
        TransportError::PermanentStatus {
            protocol: "HTTP",
            status: Some(status),
            message,
        }
    } else {
        TransportError::Protocol(format!("unexpected HTTP status {status} for {action}"))
    }
}

fn map_ureq_error(error: ureq::Error, action: &str) -> TransportError {
    match error {
        ureq::Error::Status(code, _response) => http_status_error(action, code),
        ureq::Error::Transport(transport) => {
            if is_timeout_error(&transport) {
                TransportError::Timeout {
                    context: action.to_string(),
                }
            } else {
                TransportError::Io {
                    context: action.to_string(),
                    source: io::Error::other(transport.to_string()),
                }
            }
        }
    }
}

fn is_timeout_error(transport: &ureq::Transport) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> =
        std::error::Error::source(transport);
    while let Some(error) = current {
        if let Some(io_error) = error.downcast_ref::<io::Error>() {
            if matches!(
                io_error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                return true;
            }
        }
        current = error.source();
    }
    false
}

fn parse_http_listing(html: &str, max_entries: usize) -> Result<Vec<RemoteEntry>, TransportError> {
    let mut entries = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for captures in HREF_RE.captures_iter(html) {
        let raw = captures
            .get(1)
            .or_else(|| captures.get(2))
            .or_else(|| captures.get(3))
            .map(|capture| capture.as_str().trim())
            .unwrap_or("");
        if raw.is_empty()
            || raw.starts_with('#')
            || raw.contains('?')
            || raw.contains('#')
            || raw.starts_with('/')
        {
            continue;
        }
        let lower = raw.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") || has_scheme(raw) {
            continue;
        }
        if raw == ".." || raw.starts_with("../") || raw == "." {
            continue;
        }
        let raw = raw.strip_prefix("./").unwrap_or(raw);
        if raw.is_empty() {
            continue;
        }
        let is_dir = raw.ends_with('/');
        let raw_name = raw.trim_end_matches('/');
        if raw_name.is_empty() || raw_name.contains('/') {
            continue;
        }
        let Some(name) = percent_decode(raw_name) else {
            continue;
        };
        if !valid_entry_name(&name) {
            continue;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        if entries.len() >= max_entries {
            return Err(TransportError::ListingTooLarge { limit: max_entries });
        }
        entries.push(RemoteEntry {
            name,
            size: None,
            modified: None,
            is_dir,
        });
    }
    Ok(entries)
}

fn has_scheme(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return false;
    };
    let prefix = &value[..colon];
    let mut chars = prefix.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn valid_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '?', '#'])
        && !name.chars().any(|ch| ch == '\0' || ch.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_dates() {
        let parsed = parse_http_date("Fri, 02 Jan 2026 03:04:05 GMT").unwrap();
        assert_eq!(parsed.to_rfc3339(), "2026-01-02T03:04:05+00:00");
        assert!(parse_http_date("not a date").is_none());
    }

    #[test]
    fn parses_html_listing_entries() {
        let html = r#"
            <html><body><h1>Index of /Specs</h1>
            <a href="../">Parent</a>
            <a href="file%20one%2Bplus.zip">file one+plus.zip</a>
            <a href='dir/'>dir</a>
            <a href="https://example.test/abs.zip">abs</a>
            <a href="/rooted.zip">rooted</a>
            <a href="?C=N;O=D">sort</a>
            <a href="sub/nested.zip">nested</a>
            <a href="file%20one%2Bplus.zip">duplicate</a>
            <a href="frag.zip#x">frag</a>
            <a href="%2e%2e/">traversal</a>
            </body></html>
        "#;
        let entries = parse_http_listing(html, 10).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "file one+plus.zip");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[1].name, "dir");
        assert!(entries[1].is_dir);
        assert!(matches!(
            parse_http_listing(html, 1),
            Err(TransportError::ListingTooLarge { limit: 1 })
        ));
    }

    #[test]
    fn validates_base_urls() {
        assert!(validate_base_url("https://example.test/base").is_ok());
        assert!(validate_base_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_base_url("ftp://example.test").is_err());
        assert!(validate_base_url("http://user:pass@example.test").is_err());
        assert!(validate_base_url("https://example.test/?x=1").is_err());
        assert!(validate_base_url("not a url").is_err());
    }
}
