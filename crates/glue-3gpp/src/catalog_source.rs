//! Native title-page source for 3GPP series catalog pages.
//!
//! The legacy updater fetches `https://www.3gpp.org/dynareport?code=<series>-series.htm`
//! with a browser-like user agent and a 30 second timeout. [`NativeTitleSource`]
//! preserves that request shape with `ureq` while allowing the URL template,
//! timeout, user agent, response-size bound and HTTP agent to be configured or
//! injected for offline tests. Series numbers are validated as exactly two
//! ASCII digits before URL substitution so a selector cannot inject a path or
//! query fragment.

use std::io::Read;
use std::time::Duration;

/// Default series-page URL template (`{series}` is replaced by a validated
/// two-digit series number).
pub const DEFAULT_TITLE_SOURCE_BASE_URL: &str =
    "https://www.3gpp.org/dynareport?code={series}-series.htm";

/// Default per-series request timeout (legacy updater default).
pub const DEFAULT_TITLE_SOURCE_TIMEOUT: Duration = Duration::from_secs(30);

/// Default browser-like user agent (legacy updater default).
pub const DEFAULT_TITLE_SOURCE_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36";

/// Maximum accepted title-page body size (4 MiB).
pub const MAX_TITLE_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum redirects followed by the default agent, matching the shared HTTP
/// transport.
const MAX_REDIRECTS: u32 = 5;

/// Maximum characters retained in an error detail string.
const MAX_ERROR_CHARS: usize = 400;

/// Injectable title-page source used by catalog updates and checks.
///
/// The trait is object-safe and `Send + Sync` so CLI, HTTP operation and test
/// code can share one source across threads. Closures of the shape
/// `Fn(&str) -> Result<String, String> + Send + Sync` also implement it.
pub trait TitlePageSource: Send + Sync {
    /// Fetch the raw HTML of one series index page.
    fn fetch_series(&self, series: &str) -> Result<String, String>;
}

impl<F> TitlePageSource for F
where
    F: Fn(&str) -> Result<String, String> + Send + Sync,
{
    fn fetch_series(&self, series: &str) -> Result<String, String> {
        self(series)
    }
}

/// Validate a series selector before it is substituted into a URL.
///
/// Only exactly two ASCII digits are accepted, matching the 3GPP series
/// numbering and preventing path/query injection through selectors.
pub fn validate_series(series: &str) -> Result<(), String> {
    if series.len() == 2 && series.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(());
    }
    Err(format!(
        "invalid series {:?}: expected exactly two ASCII digits",
        excerpt(series)
    ))
}

/// Build the default series-page URL for a validated series number.
pub fn series_url(series: &str) -> Result<String, String> {
    series_url_with_template(DEFAULT_TITLE_SOURCE_BASE_URL, series)
}

/// Build a series-page URL from a custom template containing `{series}`.
pub fn series_url_with_template(template: &str, series: &str) -> Result<String, String> {
    validate_series(series)?;
    if !template.contains("{series}") {
        return Err("title source URL template must contain {series}".to_owned());
    }
    Ok(template.replace("{series}", series))
}

/// Native blocking HTTP title-page source built on `ureq`.
///
/// Construction never performs network I/O. API compatibility defaults match
/// the legacy updater (public 3GPP URL template, 30 second timeout, Chrome-like
/// user agent). The source contains no credentials.
#[derive(Clone)]
pub struct NativeTitleSource {
    base_url: String,
    timeout: Duration,
    user_agent: String,
    max_response_bytes: usize,
    injected_agent: Option<ureq::Agent>,
}

impl std::fmt::Debug for NativeTitleSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeTitleSource")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .field("user_agent", &self.user_agent)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("injected_agent", &self.injected_agent.is_some())
            .finish()
    }
}

impl Default for NativeTitleSource {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeTitleSource {
    /// Create a source with legacy-compatible defaults. No connection is
    /// opened until [`Self::fetch_series`] is called.
    pub fn new() -> Self {
        Self {
            base_url: DEFAULT_TITLE_SOURCE_BASE_URL.to_owned(),
            timeout: DEFAULT_TITLE_SOURCE_TIMEOUT,
            user_agent: DEFAULT_TITLE_SOURCE_USER_AGENT.to_owned(),
            max_response_bytes: MAX_TITLE_PAGE_BYTES,
            injected_agent: None,
        }
    }

    /// Replace the URL template (must contain `{series}`).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Set the overall/connect/read/write request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set the `User-Agent` header sent with each request.
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    /// Set the maximum accepted response body size in bytes.
    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
    }

    /// Inject a preconfigured `ureq::Agent`. Request timeout, user agent and
    /// redirect behavior are still applied per request.
    pub fn with_agent(mut self, agent: ureq::Agent) -> Self {
        self.injected_agent = Some(agent);
        self
    }

    /// Configured URL template.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Configured request timeout.
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Configured `User-Agent` header value.
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// Configured maximum accepted response size.
    pub const fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Build the request URL for a validated series number.
    pub fn url_for(&self, series: &str) -> Result<String, String> {
        series_url_with_template(&self.base_url, series)
    }

    /// Fetch one series index page, mapping transport/status/size failures to
    /// bounded plain strings (no response bodies or credentials).
    pub fn fetch_series(&self, series: &str) -> Result<String, String> {
        let url = self.url_for(series)?;
        let agent = self
            .injected_agent
            .clone()
            .unwrap_or_else(|| self.build_agent());
        let response = agent
            .get(&url)
            .timeout(self.timeout)
            .set("User-Agent", &self.user_agent)
            .set("Accept-Encoding", "identity")
            .call()
            .map_err(|error| map_request_error(error, &url))?;

        let status = response.status();
        if !(200..300).contains(&status) {
            return Err(bounded_error(format!("HTTP {status} for {url}")));
        }

        let limit = self.max_response_bytes;
        if let Some(declared) = response
            .header("Content-Length")
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            if declared > u64::try_from(limit).unwrap_or(u64::MAX) {
                return Err(bounded_error(format!(
                    "response for {url} exceeds limit of {limit} bytes"
                )));
            }
        }

        let mut body = Vec::new();
        let read_limit = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
        response
            .into_reader()
            .take(read_limit)
            .read_to_end(&mut body)
            .map_err(|error| {
                bounded_error(format!(
                    "failed reading response for {url}: {}",
                    error_message(&error)
                ))
            })?;
        if body.len() > limit {
            return Err(bounded_error(format!(
                "response for {url} exceeds limit of {limit} bytes"
            )));
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    fn build_agent(&self) -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout(self.timeout)
            .timeout_connect(self.timeout)
            .timeout_read(self.timeout)
            .timeout_write(self.timeout)
            .redirects(MAX_REDIRECTS)
            .user_agent(&self.user_agent)
            .build()
    }
}

impl TitlePageSource for NativeTitleSource {
    fn fetch_series(&self, series: &str) -> Result<String, String> {
        NativeTitleSource::fetch_series(self, series)
    }
}

fn map_request_error(error: ureq::Error, url: &str) -> String {
    match error {
        ureq::Error::Status(status, _response) => bounded_error(format!("HTTP {status} for {url}")),
        ureq::Error::Transport(transport) => {
            if is_timeout_transport(&transport) {
                bounded_error(format!("request timed out for {url}"))
            } else {
                bounded_error(format!(
                    "request failed for {url}: {}",
                    error_message(&transport)
                ))
            }
        }
    }
}

fn is_timeout_transport(transport: &ureq::Transport) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> =
        std::error::Error::source(transport);
    while let Some(error) = current {
        if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
            if matches!(
                io_error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                return true;
            }
        }
        current = error.source();
    }
    false
}

fn error_message(error: &(dyn std::error::Error + 'static)) -> String {
    truncate(&error.to_string())
}

fn bounded_error(message: String) -> String {
    truncate(&message)
}

fn truncate(text: &str) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(MAX_ERROR_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn excerpt(value: &str) -> String {
    let mut chars = value.chars();
    let mut shown: String = chars.by_ref().take(32).collect();
    if chars.next().is_some() {
        shown.push_str("...");
    }
    shown
}
