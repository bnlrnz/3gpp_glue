//! 3GPP portal client, credentials and HTTP transport (P4-05).
//!
//! The legacy Python client posted JSON to three fixed HTTPS endpoints, kept
//! the `.DOTNETNUKE` session cookie from the login `Set-Cookie` headers and
//! retried transient failures with exponential backoff. This module keeps the
//! same wire behavior behind an offline-testable [`PortalHttp`] seam.
//!
//! Credentials come from an explicit value, an environment variable
//! (`GPPSTATS_USER` / `GPPSTATS_PASSWORD`) or a config-referenced secret file
//! via [`glue_core::config::SecretRef`]. There is deliberately **no keyring
//! fallback** in Glue: the specification restricts secrets to environment
//! variables and config-referenced files, which works for headless services
//! without a session keyring. `Debug` output redacts usernames, passwords and
//! session cookies, and error messages never include resolved secret values.

use std::collections::BTreeSet;
use std::fmt;
use std::io::Read;
use std::time::Duration;

use glue_core::config::SecretRef;
use serde_json::Value;
use thiserror::Error;

use crate::settings::EnvMap;

/// Portal login endpoint.
pub const URL_LOGIN: &str = "https://portal.3gpp.org/ETSIPages/LoginEOL.ashx";
/// Portal meetings endpoint.
pub const URL_MEETINGS: &str = "https://portal.3gpp.org/webservices/Rest/Meetings.svc/GetMeetings";
/// Portal participants endpoint.
pub const URL_PARTICIPANTS: &str =
    "https://portal.3gpp.org/webservices/Rest/Meetings.svc/GetParticipants";

/// Legacy browser user agent sent with every portal request.
pub const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";

/// Environment variable holding the portal username.
pub const ENV_USER: &str = "GPPSTATS_USER";
/// Environment variable holding the portal password.
pub const ENV_PASSWORD: &str = "GPPSTATS_PASSWORD";

/// Default per-attempt retry count for portal JSON posts.
pub const DEFAULT_RETRIES: usize = 3;
/// Default pacing/backoff base delay.
pub const DEFAULT_DELAY: Duration = Duration::from_millis(200);
/// Default login request timeout.
pub const DEFAULT_LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Default JSON post request timeout.
pub const DEFAULT_POST_TIMEOUT: Duration = Duration::from_secs(60);
/// Default maximum accepted response body size (64 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Portal username/password pair. `Debug` redacts both values and no accessor
/// exposes the password.
#[derive(Clone, PartialEq, Eq)]
pub struct PortalCredentials {
    username: String,
    password: String,
}

impl PortalCredentials {
    /// Build explicit credentials. Both values must be non-empty; the username
    /// is trimmed, the password is preserved verbatim.
    pub fn new(
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, crate::fetch::FetchError> {
        let username = username.into().trim().to_owned();
        let password = password.into();
        if username.is_empty() {
            return Err(crate::fetch::FetchError::Credentials(
                "portal username is empty".to_owned(),
            ));
        }
        if password.is_empty() {
            return Err(crate::fetch::FetchError::Credentials(
                "portal password is empty".to_owned(),
            ));
        }
        Ok(Self { username, password })
    }

    /// Resolve credentials from `GPPSTATS_USER` and `GPPSTATS_PASSWORD` in the
    /// supplied environment snapshot.
    pub fn from_env_map(env: &EnvMap) -> Result<Self, crate::fetch::FetchError> {
        Self::from_sources(
            None,
            &SecretRef::Env {
                env: ENV_PASSWORD.to_owned(),
            },
            env,
        )
    }

    /// Resolve credentials from an optional explicit username, the
    /// `GPPSTATS_USER` environment fallback, and a password [`SecretRef`]
    /// (environment or config-referenced file).
    ///
    /// Environment secret references are resolved from `env` rather than the
    /// process environment so callers and tests get deterministic behavior.
    pub fn from_sources(
        username: Option<&str>,
        password_ref: &SecretRef,
        env: &EnvMap,
    ) -> Result<Self, crate::fetch::FetchError> {
        let username = username
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| env.non_empty(ENV_USER).map(str::to_owned))
            .ok_or_else(|| {
                crate::fetch::FetchError::Credentials(format!(
                    "no portal username: pass an explicit username or set {ENV_USER}"
                ))
            })?;
        let password = resolve_secret_ref(password_ref, env)?;
        Self::new(username, password)
    }

    /// Resolve credentials from the current process environment.
    pub fn from_process_env() -> Result<Self, crate::fetch::FetchError> {
        Self::from_env_map(&EnvMap::from_process_env())
    }

    /// Portal username (not the password).
    pub fn username(&self) -> &str {
        &self.username
    }

    pub(crate) fn password(&self) -> &str {
        &self.password
    }
}

impl fmt::Debug for PortalCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortalCredentials")
            .field("username", &"<redacted>")
            .field("password", &"<redacted>")
            .finish()
    }
}

fn resolve_secret_ref(
    secret: &SecretRef,
    env: &EnvMap,
) -> Result<String, crate::fetch::FetchError> {
    secret.validate().map_err(|message| {
        crate::fetch::FetchError::Credentials(format!(
            "invalid password secret reference {}: {message}",
            secret.reference()
        ))
    })?;
    let raw = match secret {
        SecretRef::Env { env: name } => env.get(name).map(str::to_owned).ok_or_else(|| {
            crate::fetch::FetchError::Credentials(format!(
                "portal password secret {} is not set",
                secret.reference()
            ))
        })?,
        SecretRef::File { file } => std::fs::read_to_string(file).map_err(|source| {
            crate::fetch::FetchError::Credentials(format!(
                "failed to read portal password secret {}: {source}",
                secret.reference()
            ))
        })?,
    };
    let value = raw.trim_end_matches(['\r', '\n']).to_owned();
    if value.is_empty() {
        return Err(crate::fetch::FetchError::Credentials(format!(
            "portal password secret {} resolved to an empty value",
            secret.reference()
        )));
    }
    Ok(value)
}

/// One raw HTTP response returned by [`PortalHttp`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalHttpResponse {
    pub status: u16,
    /// Headers preserving repeated names (for example multiple `Set-Cookie`).
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// Classified HTTP transport failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PortalHttpError {
    #[error("transport error for {url}: {message}")]
    Transport {
        url: String,
        message: String,
        retryable: bool,
    },

    #[error("response from {url} exceeds the limit of {limit} bytes")]
    ResponseTooLarge { url: String, limit: usize },

    #[error("response from {url} is not valid UTF-8: {message}")]
    InvalidUtf8 { url: String, message: String },
}

impl PortalHttpError {
    /// Whether a retry can reasonably succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            PortalHttpError::Transport {
                retryable: true,
                ..
            }
        )
    }
}

/// Blocking JSON POST transport used by [`PortalClient`].
///
/// Implementations receive the complete header list (including the session
/// cookie when logged in), the serialized JSON body and the per-request
/// timeout. Tests provide an in-memory fake; production uses
/// [`UreqPortalHttp`].
pub trait PortalHttp {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &str,
        timeout: Duration,
    ) -> Result<PortalHttpResponse, PortalHttpError>;
}

/// Production blocking `ureq` transport with fixed no-redirect POSTs and a
/// bounded response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UreqPortalHttp {
    max_response_bytes: usize,
}

impl Default for UreqPortalHttp {
    fn default() -> Self {
        Self {
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

impl UreqPortalHttp {
    /// Create a transport with the default response-size bound.
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the maximum accepted response body size.
    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
    }
}

impl PortalHttp for UreqPortalHttp {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &str,
        timeout: Duration,
    ) -> Result<PortalHttpResponse, PortalHttpError> {
        let agent = ureq::AgentBuilder::new()
            .timeout(timeout)
            .timeout_connect(timeout)
            .timeout_read(timeout)
            .timeout_write(timeout)
            .redirects(0)
            .user_agent(USER_AGENT)
            .build();
        let mut request = agent.post(url);
        for (name, value) in headers {
            request = request.set(name, value);
        }
        match request.send_string(body) {
            Ok(response) => read_response(url, response, self.max_response_bytes),
            Err(ureq::Error::Status(_, response)) => {
                read_response(url, response, self.max_response_bytes)
            }
            Err(ureq::Error::Transport(transport)) => {
                let retryable = matches!(
                    transport.kind(),
                    ureq::ErrorKind::Dns
                        | ureq::ErrorKind::ConnectionFailed
                        | ureq::ErrorKind::Io
                        | ureq::ErrorKind::ProxyConnect
                );
                Err(PortalHttpError::Transport {
                    url: url.to_owned(),
                    message: transport.to_string(),
                    retryable,
                })
            }
        }
    }
}

fn read_response(
    url: &str,
    response: ureq::Response,
    max_response_bytes: usize,
) -> Result<PortalHttpResponse, PortalHttpError> {
    let status = response.status();
    if let Some(length) = response
        .header("Content-Length")
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        if length > u64::try_from(max_response_bytes).unwrap_or(u64::MAX) {
            return Err(PortalHttpError::ResponseTooLarge {
                url: url.to_owned(),
                limit: max_response_bytes,
            });
        }
    }
    let mut headers = Vec::new();
    let mut seen = BTreeSet::new();
    for name in response.headers_names() {
        if seen.insert(name.clone()) {
            for value in response.all(&name) {
                headers.push((name.clone(), value.to_owned()));
            }
        }
    }
    let limit = u64::try_from(max_response_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|source| PortalHttpError::Transport {
            url: url.to_owned(),
            message: source.to_string(),
            retryable: true,
        })?;
    if bytes.len() > max_response_bytes {
        return Err(PortalHttpError::ResponseTooLarge {
            url: url.to_owned(),
            limit: max_response_bytes,
        });
    }
    let body = String::from_utf8(bytes).map_err(|error| PortalHttpError::InvalidUtf8 {
        url: url.to_owned(),
        message: error.to_string(),
    })?;
    Ok(PortalHttpResponse {
        status,
        headers,
        body,
    })
}

/// Injectable sleeper used for success pacing and retry backoff.
pub trait PortalSleeper {
    fn sleep(&self, duration: Duration);
}

/// Production sleeper using `std::thread::sleep`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemSleeper;

impl PortalSleeper for SystemSleeper {
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// High-level portal session used by meetings/participants fetchers.
pub trait PortalTransport {
    /// Authenticate and establish the portal session cookie.
    fn login(&mut self) -> Result<(), crate::fetch::FetchError>;

    /// POST a JSON body to a fixed portal endpoint and return the parsed JSON
    /// response.
    fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, crate::fetch::FetchError>;
}

/// Production portal client with login cookie handling, retries and backoff.
pub struct PortalClient<H = UreqPortalHttp> {
    http: H,
    credentials: PortalCredentials,
    cookie: Option<String>,
    delay: Duration,
    retries: usize,
    login_timeout: Duration,
    post_timeout: Duration,
    sleeper: Box<dyn PortalSleeper>,
}

impl<H: PortalHttp> fmt::Debug for PortalClient<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortalClient")
            .field("credentials", &self.credentials)
            .field("cookie", &self.cookie.as_ref().map(|_| "<redacted>"))
            .field("delay", &self.delay)
            .field("retries", &self.retries)
            .field("login_timeout", &self.login_timeout)
            .field("post_timeout", &self.post_timeout)
            .finish()
    }
}

impl PortalClient<UreqPortalHttp> {
    /// Create a production client using [`UreqPortalHttp`].
    pub fn new(credentials: PortalCredentials) -> Self {
        Self::with_http(UreqPortalHttp::default(), credentials)
    }
}

impl<H: PortalHttp> PortalClient<H> {
    /// Create a client over an explicit HTTP transport (tests use a fake).
    pub fn with_http(http: H, credentials: PortalCredentials) -> Self {
        Self {
            http,
            credentials,
            cookie: None,
            delay: DEFAULT_DELAY,
            retries: DEFAULT_RETRIES,
            login_timeout: DEFAULT_LOGIN_TIMEOUT,
            post_timeout: DEFAULT_POST_TIMEOUT,
            sleeper: Box::new(SystemSleeper),
        }
    }

    /// Override the pacing/backoff base delay.
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Override the number of post attempts (minimum one).
    pub fn with_retries(mut self, retries: usize) -> Self {
        self.retries = retries.max(1);
        self
    }

    /// Override the login and post timeouts.
    pub fn with_timeouts(mut self, login_timeout: Duration, post_timeout: Duration) -> Self {
        self.login_timeout = login_timeout;
        self.post_timeout = post_timeout;
        self
    }

    /// Replace the sleeper (tests record backoff delays).
    pub fn with_sleeper<S: PortalSleeper + 'static>(mut self, sleeper: S) -> Self {
        self.sleeper = Box::new(sleeper);
        self
    }

    fn base_headers() -> Vec<(String, String)> {
        vec![
            (
                "Content-Type".to_owned(),
                "application/json; charset=UTF-8".to_owned(),
            ),
            ("Accept".to_owned(), "*/*".to_owned()),
            ("User-Agent".to_owned(), USER_AGENT.to_owned()),
        ]
    }

    fn request_headers(&self) -> Vec<(String, String)> {
        let mut headers = Self::base_headers();
        if let Some(cookie) = &self.cookie {
            headers.push(("cookie".to_owned(), cookie.clone()));
        }
        headers
    }
}

impl<H: PortalHttp> PortalTransport for PortalClient<H> {
    fn login(&mut self) -> Result<(), crate::fetch::FetchError> {
        self.cookie = None;
        let body = serde_json::json!({
            "username": self.credentials.username(),
            "password": self.credentials.password(),
        });
        let payload = serde_json::to_string(&body).map_err(|error| {
            crate::fetch::FetchError::InvalidJson {
                url: URL_LOGIN.to_owned(),
                message: error.to_string(),
            }
        })?;
        let response = self
            .http
            .post(
                URL_LOGIN,
                &Self::base_headers(),
                &payload,
                self.login_timeout,
            )
            .map_err(|error| crate::fetch::FetchError::from_http_error(URL_LOGIN, error))?;
        if response.status != 200 && response.status != 302 {
            return Err(crate::fetch::FetchError::LoginFailed {
                status: response.status,
            });
        }
        let cookie = extract_dotnetnuke_cookie(&response.headers)
            .ok_or(crate::fetch::FetchError::MissingLoginCookie)?;
        self.cookie = Some(cookie);
        Ok(())
    }

    fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, crate::fetch::FetchError> {
        let payload =
            serde_json::to_string(body).map_err(|error| crate::fetch::FetchError::InvalidJson {
                url: url.to_owned(),
                message: error.to_string(),
            })?;
        let headers = self.request_headers();
        let mut last_error: Option<crate::fetch::FetchError> = None;
        for attempt in 0..self.retries {
            match self.http.post(url, &headers, &payload, self.post_timeout) {
                Ok(response) if response.status == 200 => {
                    let parsed =
                        serde_json::from_str::<Value>(&response.body).map_err(|error| {
                            crate::fetch::FetchError::InvalidJson {
                                url: url.to_owned(),
                                message: error.to_string(),
                            }
                        })?;
                    // Legacy pacing delay after a successful post.
                    self.sleeper.sleep(self.delay);
                    return Ok(parsed);
                }
                Ok(response) => {
                    let error = crate::fetch::FetchError::HttpStatus {
                        url: url.to_owned(),
                        status: response.status,
                    };
                    if is_retryable_status(response.status) && attempt + 1 < self.retries {
                        last_error = Some(error);
                        self.sleep_backoff(attempt);
                        continue;
                    }
                    return Err(error);
                }
                Err(http_error) => {
                    let retryable = http_error.is_retryable();
                    let error = crate::fetch::FetchError::from_http_error(url, http_error);
                    if retryable && attempt + 1 < self.retries {
                        last_error = Some(error);
                        self.sleep_backoff(attempt);
                        continue;
                    }
                    return Err(error);
                }
            }
        }
        Err(
            last_error.unwrap_or_else(|| crate::fetch::FetchError::HttpStatus {
                url: url.to_owned(),
                status: 0,
            }),
        )
    }
}

impl<H: PortalHttp> PortalClient<H> {
    fn sleep_backoff(&self, attempt: usize) {
        let factor = 2u32.saturating_pow(u32::try_from(attempt).unwrap_or(u32::MAX));
        self.sleeper.sleep(self.delay.saturating_mul(factor));
    }
}

/// Classify HTTP statuses worth retrying: request timeout, too early, rate
/// limiting and server errors. Other statuses fail on the first attempt.
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500..=599)
}

fn extract_dotnetnuke_cookie(headers: &[(String, String)]) -> Option<String> {
    let mut combined = Vec::new();
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("set-cookie") {
            combined.push(value.as_str());
        }
    }
    if combined.is_empty() {
        return None;
    }
    let joined = combined.join(",");
    let mut parts = Vec::new();
    for segment in joined.split(',') {
        if segment.to_ascii_lowercase().contains(".dotnetnuke") {
            let without_httponly = strip_httponly(segment);
            let cleaned = without_httponly
                .trim()
                .trim_end_matches(';')
                .trim()
                .to_owned();
            if !cleaned.is_empty() {
                parts.push(cleaned);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(";"))
    }
}

fn strip_httponly(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    let mut out = String::with_capacity(value.len());
    let mut cursor = 0;
    while let Some(found) = lower[cursor..].find("httponly") {
        let start = cursor + found;
        out.push_str(&value[cursor..start]);
        cursor = start + "httponly".len();
    }
    out.push_str(&value[cursor..]);
    out
}
