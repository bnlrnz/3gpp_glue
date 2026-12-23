//! Hub SMTP notification, digest formatting and watchlist matching core.
//!
//! This module owns the offline-testable parts of SPEC §4.4 / §9.8:
//!
//! * a bounded blocking SMTP client (plain, STARTTLS and implicit TLS) using
//!   rustls with webpki roots plus optional extra DER trust anchors;
//! * SMTP password resolution from an environment variable or a secret file;
//! * mail/digest message construction with CRLF normalization and dot
//!   stuffing;
//! * digest formatting, error summaries and watchlist matching compatible
//!   with the legacy Hub helpers.
//!
//! Credentials are never included in `Debug`, errors or returned values.
//! Plain SMTP with AUTH is allowed when the server advertises an AUTH
//! mechanism (for local relays/tests), but deployments should use STARTTLS or
//! implicit TLS whenever credentials are configured; no credentials are sent
//! before the selected TLS upgrade completes.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use glue_core::config::{HubNotifyConfig, HubWatchlist};
use glue_core::events::Severity;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Default SMTP connect/read/write timeout.
pub const DEFAULT_SMTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Default environment variable holding the SMTP password.
pub const DEFAULT_PASSWORD_ENV: &str = "HUB_SMTP_PASSWORD";

/// SCAS event kinds that are filtered by the watchlist's `scas` entries.
pub const SCAS_KINDS: &[&str] = &[
    "scas.new_document",
    "scas.divergence",
    "scas.divergence_cleared",
];

/// Spec event kinds that are filtered by the watchlist's `specs` entries.
pub const SPEC_KINDS: &[&str] = &[
    "spec.new_pdf",
    "spec.removed_pdf",
    "spec.docx_fallback",
    "spec.docx_fallback_cleared",
    "spec.catalog_updated",
];

/// Event kinds that announce a newly available document version.
pub const NEW_DOCUMENT_KINDS: &[&str] = &["scas.new_document", "spec.new_pdf"];

const MAX_SMTP_REPLY_LINE_BYTES: usize = 4096;
const MAX_SMTP_REPLY_BYTES: usize = 32 * 1024;
const MAX_SMTP_REPLY_LINES: usize = 128;
const MAX_SMTP_REPLY_TEXT_CHARS: usize = 200;
const MAX_ERROR_SUMMARY_CHARS: usize = 300;

/// Typed Hub notification errors. No variant carries a password or message
/// body; server replies are sanitized, bounded and redacted before storage.
#[derive(Debug, Error)]
pub enum NotifyError {
    #[error("invalid SMTP configuration: {0}")]
    Config(String),
    #[error("invalid mail header {field}: {reason}")]
    InvalidHeader {
        field: &'static str,
        reason: &'static str,
    },
    #[error("SMTP username is configured but no password was resolved")]
    MissingPassword,
    #[error("failed to read SMTP password file {path:?}: {source}")]
    PasswordFile { path: PathBuf, source: io::Error },
    #[error("failed to resolve SMTP host {host}:{port}: {source}")]
    Resolve {
        host: String,
        port: u16,
        source: io::Error,
    },
    #[error("failed to connect to SMTP {host}:{port}: {source}")]
    Connect {
        host: String,
        port: u16,
        source: io::Error,
    },
    #[error("SMTP {stage} timed out after {timeout_ms} ms")]
    Timeout {
        stage: &'static str,
        timeout_ms: u128,
    },
    #[error("SMTP {stage} I/O failed: {source}")]
    Io {
        stage: &'static str,
        source: io::Error,
    },
    #[error("SMTP {stage} failed: {message}")]
    Protocol {
        stage: &'static str,
        message: String,
    },
    #[error("SMTP {stage} failed: {message}")]
    Tls {
        stage: &'static str,
        message: String,
    },
    #[error("SMTP {stage} failed with status {code}: {reply}")]
    Status {
        stage: &'static str,
        code: u16,
        reply: String,
    },
    #[error("SMTP server does not advertise AUTH")]
    AuthUnavailable,
    #[error("SMTP server does not advertise a supported AUTH mechanism")]
    AuthUnsupported,
    #[error("SMTP AUTH {mechanism} failed with status {code}")]
    AuthFailed { mechanism: &'static str, code: u16 },
}

/// Resolves the SMTP password from the configured environment variable
/// (`password_env`, default [`DEFAULT_PASSWORD_ENV`]) or `password_file`.
///
/// The environment value wins when set and non-empty. A file value has
/// trailing CR/LF trimmed. No secret is included in errors.
pub fn resolve_smtp_password(notify: &HubNotifyConfig) -> Result<Option<String>, NotifyError> {
    resolve_password_with(
        notify,
        |name| std::env::var(name).ok(),
        |path| std::fs::read_to_string(path),
    )
}

/// Testable password resolver seam.
///
/// `env_lookup` receives the resolved variable name; `read_file` is only
/// called when no non-empty environment value exists. An unreadable file
/// becomes [`NotifyError::PasswordFile`] including the path. The file is
/// read as UTF-8 and trailing CR/LF characters are trimmed.
pub fn resolve_password_with<E, R>(
    notify: &HubNotifyConfig,
    env_lookup: E,
    read_file: R,
) -> Result<Option<String>, NotifyError>
where
    E: FnOnce(&str) -> Option<String>,
    R: FnOnce(&Path) -> Result<String, io::Error>,
{
    let env_name = notify
        .password_env
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_PASSWORD_ENV);
    if let Some(value) = env_lookup(env_name) {
        if !value.is_empty() {
            return Ok(Some(value));
        }
    }
    if let Some(path) = &notify.password_file {
        let raw = read_file(path).map_err(|source| NotifyError::PasswordFile {
            path: path.clone(),
            source,
        })?;
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            return Ok(Some(trimmed.to_owned()));
        }
    }
    Ok(None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TlsMode {
    Plain,
    StartTls,
    ImplicitTls,
}

/// Bounded blocking SMTP client.
///
/// Construct from [`HubNotifyConfig`] with [`SmtpClient::from_config`] (real
/// environment/file password resolution) or
/// [`SmtpClient::from_config_with_password`] (explicit password for tests or
/// callers with their own secret seam). Use [`SmtpClient::with_timeout`] and
/// [`SmtpClient::with_extra_root_der`] for test/private-CA overrides.
#[derive(Clone)]
pub struct SmtpClient {
    host: String,
    port: u16,
    mode: TlsMode,
    username: String,
    password: Option<String>,
    sender: String,
    recipients: Vec<String>,
    subject_prefix: String,
    timeout: Duration,
    extra_root_der: Vec<Vec<u8>>,
}

impl fmt::Debug for SmtpClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SmtpClient")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("mode", &self.mode)
            .field("has_username", &!self.username.is_empty())
            .field("has_password", &self.password.is_some())
            .field("password", &"[redacted]")
            .field("sender", &self.sender)
            .field("recipients", &self.recipients)
            .field("subject_prefix", &self.subject_prefix)
            .field("timeout", &self.timeout)
            .field("extra_root_count", &self.extra_root_der.len())
            .finish()
    }
}

impl SmtpClient {
    /// Builds a client from config, resolving the password when a username
    /// is configured. Fails closed before any connection when a username has
    /// no password.
    pub fn from_config(notify: &HubNotifyConfig) -> Result<Self, NotifyError> {
        let password = if notify.username.is_empty() {
            None
        } else {
            match resolve_smtp_password(notify)? {
                Some(password) if !password.is_empty() => Some(password),
                _ => return Err(NotifyError::MissingPassword),
            }
        };
        Self::from_config_with_password(notify, password)
    }

    /// Builds a client from config with an explicit password. A configured
    /// username still requires a non-empty password; an empty username skips
    /// authentication and ignores the password.
    pub fn from_config_with_password(
        notify: &HubNotifyConfig,
        password: Option<String>,
    ) -> Result<Self, NotifyError> {
        let mode = if notify.starttls && notify.ssl {
            return Err(NotifyError::Config(
                "starttls and ssl must not both be enabled".to_owned(),
            ));
        } else if notify.ssl {
            TlsMode::ImplicitTls
        } else if notify.starttls {
            TlsMode::StartTls
        } else {
            TlsMode::Plain
        };
        validate_host(&notify.host)?;
        if notify.port == 0 {
            return Err(NotifyError::Config("SMTP port must not be zero".to_owned()));
        }
        validate_address("From", &notify.sender)?;
        for recipient in &notify.recipients {
            validate_address("To", recipient)?;
        }
        validate_header_value("Subject", &notify.subject_prefix)?;
        if !notify.username.is_empty() && password.as_deref().is_none_or(str::is_empty) {
            return Err(NotifyError::MissingPassword);
        }
        let password = if notify.username.is_empty() {
            None
        } else {
            password
        };
        Ok(Self {
            host: notify.host.clone(),
            port: notify.port,
            mode,
            username: notify.username.clone(),
            password,
            sender: notify.sender.clone(),
            recipients: notify.recipients.clone(),
            subject_prefix: notify.subject_prefix.clone(),
            timeout: DEFAULT_SMTP_TIMEOUT,
            extra_root_der: Vec::new(),
        })
    }

    /// Overrides the connect/read/write timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Adds an extra DER-encoded root certificate to the trust store. The
    /// standard webpki roots remain enabled and certificate verification is
    /// never disabled.
    pub fn with_extra_root_der(mut self, der: impl AsRef<[u8]>) -> Self {
        self.extra_root_der.push(der.as_ref().to_vec());
        self
    }

    /// Sends one plain-text UTF-8 mail message. Returns `Ok(())` once the
    /// server accepts DATA; a failure while sending or reading the final
    /// `QUIT` is ignored after acceptance.
    pub fn send_mail(&self, subject: &str, body: &str) -> Result<(), NotifyError> {
        let message = self.build_message(subject, body)?;
        if !self.username.is_empty() && self.password.as_deref().is_none_or(str::is_empty) {
            return Err(NotifyError::MissingPassword);
        }
        let tls_config = if self.mode == TlsMode::Plain {
            None
        } else {
            Some(build_tls_config(&self.extra_root_der)?)
        };
        let stream = connect_tcp(&self.host, self.port, self.timeout)?;
        let mut connection = match self.mode {
            TlsMode::Plain | TlsMode::StartTls => {
                SmtpConnection::new(Transport::Plain(stream), self.timeout)
            }
            TlsMode::ImplicitTls => {
                let config = tls_config.as_ref().ok_or_else(|| {
                    NotifyError::Config("missing SMTP TLS configuration".to_owned())
                })?;
                let transport =
                    wrap_tls(stream, config, &self.host, self.timeout, "TLS handshake")?;
                SmtpConnection::new(transport, self.timeout)
            }
        };

        let greeting = connection.read_reply("greeting")?;
        if greeting.code != 220 {
            return Err(self.status_error("greeting", &greeting));
        }
        let mut capabilities = self.ehlo(&mut connection)?;
        if self.mode == TlsMode::StartTls {
            if !capabilities.starttls {
                return Err(NotifyError::Protocol {
                    stage: "STARTTLS",
                    message: "server does not advertise STARTTLS".to_owned(),
                });
            }
            connection.write_all("STARTTLS", b"STARTTLS\r\n")?;
            let reply = connection.read_reply("STARTTLS")?;
            if reply.code != 220 {
                return Err(self.status_error("STARTTLS", &reply));
            }
            let config = tls_config
                .as_ref()
                .ok_or_else(|| NotifyError::Config("missing SMTP TLS configuration".to_owned()))?;
            connection = connection.upgrade_to_tls(config, &self.host)?;
            capabilities = self.ehlo(&mut connection)?;
        }
        self.authenticate(&mut connection, &capabilities)?;

        connection.write_all(
            "MAIL FROM",
            format!("MAIL FROM:<{}>\r\n", self.sender).as_bytes(),
        )?;
        let reply = connection.read_reply("MAIL FROM")?;
        if reply.code != 250 {
            return Err(self.status_error("MAIL FROM", &reply));
        }
        for recipient in &self.recipients {
            connection.write_all("RCPT TO", format!("RCPT TO:<{recipient}>\r\n").as_bytes())?;
            let reply = connection.read_reply("RCPT TO")?;
            if !matches!(reply.code, 250 | 251) {
                return Err(self.status_error("RCPT TO", &reply));
            }
        }
        connection.write_all("DATA", b"DATA\r\n")?;
        let reply = connection.read_reply("DATA")?;
        if reply.code != 354 {
            return Err(self.status_error("DATA", &reply));
        }
        connection.write_all("DATA body", &message)?;
        let reply = connection.read_reply("DATA body")?;
        if reply.code != 250 {
            return Err(self.status_error("DATA body", &reply));
        }
        // The message was accepted; a QUIT failure must not turn this into a
        // delivery failure that would trigger a duplicate retry mail.
        let _ = connection.write_all("QUIT", b"QUIT\r\n");
        let _ = connection.read_reply("QUIT");
        Ok(())
    }

    fn build_message(&self, subject: &str, body: &str) -> Result<Vec<u8>, NotifyError> {
        if self.recipients.is_empty() {
            return Err(NotifyError::Config(
                "SMTP recipients must not be empty".to_owned(),
            ));
        }
        validate_header_value("Subject", subject)?;
        validate_header_value("Subject", &self.subject_prefix)?;
        validate_address("From", &self.sender)?;
        for recipient in &self.recipients {
            validate_address("To", recipient)?;
        }
        let subject_line = if self.subject_prefix.is_empty() {
            subject.to_owned()
        } else {
            format!("{} {subject}", self.subject_prefix)
        };
        let to_line = self.recipients.join(", ");
        let mut message = String::new();
        message.push_str("From: ");
        message.push_str(&self.sender);
        message.push_str("\r\nTo: ");
        message.push_str(&to_line);
        message.push_str("\r\nSubject: ");
        message.push_str(&subject_line);
        message.push_str(
            "\r\nMIME-Version: 1.0\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Transfer-Encoding: 8bit\r\n\r\n",
        );
        message.push_str(&normalize_crlf(body));
        if !message.ends_with("\r\n") {
            message.push_str("\r\n");
        }
        let mut wire = dot_stuff(message.as_bytes());
        wire.extend_from_slice(b".\r\n");
        Ok(wire)
    }

    fn ehlo(&self, connection: &mut SmtpConnection) -> Result<SmtpCapabilities, NotifyError> {
        connection.write_all("EHLO", b"EHLO localhost\r\n")?;
        let reply = connection.read_reply("EHLO")?;
        if reply.code != 250 {
            return Err(self.status_error("EHLO", &reply));
        }
        Ok(SmtpCapabilities::from_reply(&reply))
    }

    fn authenticate(
        &self,
        connection: &mut SmtpConnection,
        capabilities: &SmtpCapabilities,
    ) -> Result<(), NotifyError> {
        if self.username.is_empty() {
            return Ok(());
        }
        let password = self
            .password
            .as_deref()
            .filter(|password| !password.is_empty())
            .ok_or(NotifyError::MissingPassword)?;
        if !capabilities.supports_auth() {
            return Err(NotifyError::AuthUnavailable);
        }
        if capabilities.supports("PLAIN") {
            self.auth_plain(connection, password)
        } else if capabilities.supports("LOGIN") {
            self.auth_login(connection, password)
        } else {
            Err(NotifyError::AuthUnsupported)
        }
    }

    fn auth_plain(
        &self,
        connection: &mut SmtpConnection,
        password: &str,
    ) -> Result<(), NotifyError> {
        let mut blob = Vec::with_capacity(self.username.len() + password.len() + 2);
        blob.push(0);
        blob.extend_from_slice(self.username.as_bytes());
        blob.push(0);
        blob.extend_from_slice(password.as_bytes());
        let encoded = base64_encode(&blob);
        connection.write_all("AUTH PLAIN", format!("AUTH PLAIN {encoded}\r\n").as_bytes())?;
        let reply = connection.read_reply("AUTH PLAIN")?;
        match reply.code {
            235 => Ok(()),
            334 => {
                connection.write_all("AUTH PLAIN", format!("{encoded}\r\n").as_bytes())?;
                let reply = connection.read_reply("AUTH PLAIN")?;
                if reply.code == 235 {
                    Ok(())
                } else {
                    Err(NotifyError::AuthFailed {
                        mechanism: "PLAIN",
                        code: reply.code,
                    })
                }
            }
            code => Err(NotifyError::AuthFailed {
                mechanism: "PLAIN",
                code,
            }),
        }
    }

    fn auth_login(
        &self,
        connection: &mut SmtpConnection,
        password: &str,
    ) -> Result<(), NotifyError> {
        connection.write_all("AUTH LOGIN", b"AUTH LOGIN\r\n")?;
        let reply = connection.read_reply("AUTH LOGIN")?;
        if reply.code == 235 {
            return Ok(());
        }
        if reply.code != 334 {
            return Err(NotifyError::AuthFailed {
                mechanism: "LOGIN",
                code: reply.code,
            });
        }
        let user = base64_encode(self.username.as_bytes());
        connection.write_all("AUTH LOGIN", format!("{user}\r\n").as_bytes())?;
        let reply = connection.read_reply("AUTH LOGIN")?;
        if reply.code != 334 {
            return Err(NotifyError::AuthFailed {
                mechanism: "LOGIN",
                code: reply.code,
            });
        }
        let pass = base64_encode(password.as_bytes());
        connection.write_all("AUTH LOGIN", format!("{pass}\r\n").as_bytes())?;
        let reply = connection.read_reply("AUTH LOGIN")?;
        if reply.code != 235 {
            return Err(NotifyError::AuthFailed {
                mechanism: "LOGIN",
                code: reply.code,
            });
        }
        Ok(())
    }

    fn status_error(&self, stage: &'static str, reply: &SmtpReply) -> NotifyError {
        let summary = reply.summary();
        let redacted = self.redact_secret(&summary);
        NotifyError::Status {
            stage,
            code: reply.code,
            reply: sanitize_text(&redacted, MAX_SMTP_REPLY_TEXT_CHARS),
        }
    }

    fn redact_secret(&self, raw: &str) -> String {
        let mut text = raw.to_owned();
        if let Some(password) = self.password.as_deref().filter(|value| !value.is_empty()) {
            text = text.replace(password, "[redacted]");
            let encoded_password = base64_encode(password.as_bytes());
            if encoded_password.len() >= 4 {
                text = text.replace(&encoded_password, "[redacted]");
            }
            if !self.username.is_empty() {
                let mut blob = Vec::with_capacity(self.username.len() + password.len() + 2);
                blob.push(0);
                blob.extend_from_slice(self.username.as_bytes());
                blob.push(0);
                blob.extend_from_slice(password.as_bytes());
                let encoded_blob = base64_encode(&blob);
                if encoded_blob.len() >= 4 {
                    text = text.replace(&encoded_blob, "[redacted]");
                }
            }
        }
        if !self.username.is_empty() {
            text = text.replace(&self.username, "[redacted]");
            let encoded_user = base64_encode(self.username.as_bytes());
            if encoded_user.len() >= 4 {
                text = text.replace(&encoded_user, "[redacted]");
            }
        }
        text
    }
}

/// Sends one direct SMTP mail using config and default timeout, resolving the
/// password from config.
pub fn send_mail(notify: &HubNotifyConfig, subject: &str, body: &str) -> Result<(), NotifyError> {
    SmtpClient::from_config(notify)?.send_mail(subject, body)
}

/// Sends a digest mail according to Hub notification config.
///
/// Returns `Ok(false)` without connecting when notifications are disabled or
/// no recipients are configured. Uses `subject` or `"daily update"` when
/// `None`.
pub fn send_digest(
    notify: &HubNotifyConfig,
    body: &str,
    subject: Option<&str>,
) -> Result<bool, NotifyError> {
    if !notify.enabled || notify.recipients.is_empty() {
        return Ok(false);
    }
    let subject = subject.unwrap_or("daily update");
    SmtpClient::from_config(notify)?.send_mail(subject, body)?;
    Ok(true)
}

fn validate_host(host: &str) -> Result<(), NotifyError> {
    if host.trim().is_empty() {
        return Err(NotifyError::Config(
            "SMTP host must not be empty".to_owned(),
        ));
    }
    if host.len() > 253 {
        return Err(NotifyError::Config("SMTP host is too long".to_owned()));
    }
    if host
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(NotifyError::Config(
            "SMTP host must not contain whitespace or control characters".to_owned(),
        ));
    }
    if host.contains('/') || host.contains('\\') {
        return Err(NotifyError::Config(
            "SMTP host must not contain path separators".to_owned(),
        ));
    }
    Ok(())
}

fn validate_header_value(field: &'static str, value: &str) -> Result<(), NotifyError> {
    if value.chars().any(char::is_control) {
        return Err(NotifyError::InvalidHeader {
            field,
            reason: "must not contain control characters or line breaks",
        });
    }
    Ok(())
}

fn validate_address(field: &'static str, value: &str) -> Result<(), NotifyError> {
    if value.trim().is_empty() {
        return Err(NotifyError::InvalidHeader {
            field,
            reason: "must not be empty",
        });
    }
    validate_header_value(field, value)?;
    if value.contains(['<', '>']) {
        return Err(NotifyError::InvalidHeader {
            field,
            reason: "must not contain angle brackets",
        });
    }
    Ok(())
}

fn normalize_crlf(input: &str) -> String {
    let mut output = String::with_capacity(input.len() + 16);
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                output.push_str("\r\n");
            }
            '\n' => output.push_str("\r\n"),
            _ => output.push(character),
        }
    }
    output
}

fn dot_stuff(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(data.len() + data.len() / 32);
    let mut at_line_start = true;
    for &byte in data {
        if at_line_start && byte == b'.' {
            output.push(b'.');
        }
        output.push(byte);
        at_line_start = byte == b'\n';
    }
    output
}

fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars * 4));
    let mut pending_space = false;
    for character in raw.chars() {
        if character.is_control() || character.is_whitespace() {
            if !cleaned.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                cleaned.push(' ');
                pending_space = false;
            }
            cleaned.push(character);
        }
    }
    truncate_chars(&cleaned, max_chars)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_none() {
        return head;
    }
    let mut truncated: String = head.chars().take(max_chars.saturating_sub(3)).collect();
    truncated.push_str("...");
    truncated
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        output.push(TABLE[(first >> 2) as usize] as char);
        output.push(TABLE[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            output.push(TABLE[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(TABLE[(third & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}

#[allow(deprecated)]
fn build_tls_config(extra_roots: &[Vec<u8>]) -> Result<Arc<ClientConfig>, NotifyError> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .roots
        .extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for (index, der) in extra_roots.iter().enumerate() {
        roots.add(CertificateDer::from(der.clone())).map_err(|_| {
            NotifyError::Config(format!(
                "invalid extra SMTP TLS root certificate at index {index}"
            ))
        })?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| NotifyError::Config(format!("TLS configuration error: {error}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn wrap_tls(
    tcp: TcpStream,
    config: &Arc<ClientConfig>,
    host: &str,
    timeout: Duration,
    stage: &'static str,
) -> Result<Transport, NotifyError> {
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|_| NotifyError::Config(format!("invalid TLS server name: {host}")))?;
    let connection =
        ClientConnection::new(config.clone(), server_name).map_err(|error| NotifyError::Tls {
            stage,
            message: sanitize_text(&error.to_string(), MAX_SMTP_REPLY_TEXT_CHARS),
        })?;
    let mut stream = StreamOwned::new(connection, tcp);
    while stream.conn.is_handshaking() {
        match stream.conn.complete_io(&mut stream.sock) {
            Ok((0, 0)) => {
                return Err(NotifyError::Tls {
                    stage,
                    message: "connection closed during TLS handshake".to_owned(),
                });
            }
            Ok(_) => {}
            Err(error) => {
                return Err(map_transport_error(stage, true, timeout, error));
            }
        }
    }
    Ok(Transport::Tls(Box::new(stream)))
}

fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, NotifyError> {
    let addresses: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|source| NotifyError::Resolve {
            host: host.to_owned(),
            port,
            source,
        })?
        .collect();
    if addresses.is_empty() {
        return Err(NotifyError::Connect {
            host: host.to_owned(),
            port,
            source: io::Error::new(io::ErrorKind::NotFound, "no addresses resolved"),
        });
    }
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(timeout))
                    .map_err(|source| NotifyError::Io {
                        stage: "socket setup",
                        source,
                    })?;
                stream
                    .set_write_timeout(Some(timeout))
                    .map_err(|source| NotifyError::Io {
                        stage: "socket setup",
                        source,
                    })?;
                return Ok(stream);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(NotifyError::Connect {
        host: host.to_owned(),
        port,
        source: last_error.unwrap_or_else(|| io::Error::other("connection failed")),
    })
}

fn map_transport_error(
    stage: &'static str,
    tls: bool,
    timeout: Duration,
    error: io::Error,
) -> NotifyError {
    if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        return NotifyError::Timeout {
            stage,
            timeout_ms: timeout.as_millis(),
        };
    }
    if tls {
        NotifyError::Tls {
            stage,
            message: sanitize_text(&error.to_string(), MAX_SMTP_REPLY_TEXT_CHARS),
        }
    } else {
        NotifyError::Io {
            stage,
            source: error,
        }
    }
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Transport {
    fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_))
    }

    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }

    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

struct SmtpConnection {
    transport: Transport,
    read_buf: Vec<u8>,
    timeout: Duration,
}

impl SmtpConnection {
    fn new(transport: Transport, timeout: Duration) -> Self {
        Self {
            transport,
            read_buf: Vec::new(),
            timeout,
        }
    }

    fn write_all(&mut self, stage: &'static str, bytes: &[u8]) -> Result<(), NotifyError> {
        let tls = self.transport.is_tls();
        let mut offset = 0;
        while offset < bytes.len() {
            match self.transport.write(&bytes[offset..]) {
                Ok(0) => {
                    return Err(NotifyError::Io {
                        stage,
                        source: io::Error::new(
                            io::ErrorKind::WriteZero,
                            "failed to write SMTP command",
                        ),
                    });
                }
                Ok(written) => offset += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(map_transport_error(stage, tls, self.timeout, error));
                }
            }
        }
        loop {
            match self.transport.flush() {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(map_transport_error(stage, tls, self.timeout, error));
                }
            }
        }
        Ok(())
    }

    fn read_line(&mut self, stage: &'static str) -> Result<String, NotifyError> {
        let tls = self.transport.is_tls();
        loop {
            if let Some(position) = self.read_buf.iter().position(|&byte| byte == b'\n') {
                let mut line: Vec<u8> = self.read_buf.drain(..=position).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.len() > MAX_SMTP_REPLY_LINE_BYTES {
                    return Err(NotifyError::Protocol {
                        stage,
                        message: "SMTP reply line exceeds size limit".to_owned(),
                    });
                }
                return String::from_utf8(line).map_err(|_| NotifyError::Protocol {
                    stage,
                    message: "SMTP reply is not valid UTF-8".to_owned(),
                });
            }
            if self.read_buf.len() > MAX_SMTP_REPLY_LINE_BYTES {
                return Err(NotifyError::Protocol {
                    stage,
                    message: "SMTP reply line exceeds size limit".to_owned(),
                });
            }
            let mut chunk = [0_u8; 2048];
            match self.transport.read(&mut chunk) {
                Ok(0) => {
                    return Err(NotifyError::Protocol {
                        stage,
                        message: "SMTP connection closed before reply completed".to_owned(),
                    });
                }
                Ok(read) => self.read_buf.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(map_transport_error(stage, tls, self.timeout, error));
                }
            }
        }
    }

    fn read_reply(&mut self, stage: &'static str) -> Result<SmtpReply, NotifyError> {
        let first = self.read_line(stage)?;
        let (code, multiline, text) = parse_reply_line(&first, stage)?;
        let mut lines = vec![text];
        if multiline {
            let mut total_bytes = first.len();
            let mut line_count = 1_usize;
            loop {
                let line = self.read_line(stage)?;
                total_bytes = total_bytes.saturating_add(line.len());
                line_count += 1;
                if total_bytes > MAX_SMTP_REPLY_BYTES || line_count > MAX_SMTP_REPLY_LINES {
                    return Err(NotifyError::Protocol {
                        stage,
                        message: "SMTP reply exceeds size limit".to_owned(),
                    });
                }
                let (next_code, next_multiline, text) = parse_reply_line(&line, stage)?;
                if next_code != code {
                    return Err(NotifyError::Protocol {
                        stage,
                        message: "inconsistent multiline SMTP reply code".to_owned(),
                    });
                }
                lines.push(text);
                if !next_multiline {
                    break;
                }
            }
        }
        Ok(SmtpReply { code, lines })
    }

    fn upgrade_to_tls(self, config: &Arc<ClientConfig>, host: &str) -> Result<Self, NotifyError> {
        if !self.read_buf.is_empty() {
            return Err(NotifyError::Protocol {
                stage: "STARTTLS",
                message: "unexpected plaintext data after STARTTLS reply".to_owned(),
            });
        }
        match self.transport {
            Transport::Plain(stream) => {
                let transport = wrap_tls(stream, config, host, self.timeout, "TLS handshake")?;
                Ok(Self {
                    transport,
                    read_buf: Vec::new(),
                    timeout: self.timeout,
                })
            }
            Transport::Tls(_) => Err(NotifyError::Protocol {
                stage: "STARTTLS",
                message: "connection is already using TLS".to_owned(),
            }),
        }
    }
}

struct SmtpReply {
    code: u16,
    lines: Vec<String>,
}

impl SmtpReply {
    fn summary(&self) -> String {
        self.lines
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn parse_reply_line(line: &str, stage: &'static str) -> Result<(u16, bool, String), NotifyError> {
    let bytes = line.as_bytes();
    if bytes.len() < 3 || !bytes[..3].iter().all(u8::is_ascii_digit) {
        return Err(NotifyError::Protocol {
            stage,
            message: "malformed SMTP reply".to_owned(),
        });
    }
    let code = line[..3]
        .parse::<u16>()
        .map_err(|_| NotifyError::Protocol {
            stage,
            message: "malformed SMTP reply code".to_owned(),
        })?;
    match bytes.get(3).copied() {
        None => Ok((code, false, String::new())),
        Some(b'-') => Ok((code, true, line.get(4..).unwrap_or_default().to_owned())),
        Some(b' ') => Ok((code, false, line.get(4..).unwrap_or_default().to_owned())),
        Some(_) => Err(NotifyError::Protocol {
            stage,
            message: "malformed SMTP reply separator".to_owned(),
        }),
    }
}

#[derive(Debug, Default, Clone)]
struct SmtpCapabilities {
    starttls: bool,
    auth_mechanisms: Vec<String>,
}

impl SmtpCapabilities {
    fn from_reply(reply: &SmtpReply) -> Self {
        let mut capabilities = Self::default();
        for raw_line in &reply.lines {
            let upper = raw_line.trim().to_ascii_uppercase();
            if upper == "STARTTLS" || upper.starts_with("STARTTLS ") {
                capabilities.starttls = true;
            }
            for prefix in ["AUTH ", "AUTH="] {
                if let Some(rest) = upper.strip_prefix(prefix) {
                    for mechanism in rest.split_whitespace() {
                        if !mechanism.is_empty()
                            && !capabilities
                                .auth_mechanisms
                                .iter()
                                .any(|known| known == mechanism)
                        {
                            capabilities.auth_mechanisms.push(mechanism.to_owned());
                        }
                    }
                    break;
                }
            }
        }
        capabilities
    }

    fn supports_auth(&self) -> bool {
        !self.auth_mechanisms.is_empty()
    }

    fn supports(&self, mechanism: &str) -> bool {
        self.auth_mechanisms
            .iter()
            .any(|known| known.eq_ignore_ascii_case(mechanism))
    }
}

/// Normalizes a spec reference or filename like the legacy Hub
/// `normalize_spec`.
pub fn normalize_spec(value: &str) -> String {
    let text = value.trim();
    if text.is_empty() {
        return String::new();
    }
    let leaf = text.rsplit('/').next().unwrap_or(text);
    let leaf = leaf.rsplit('\\').next().unwrap_or(leaf);
    let name = strip_known_suffix(leaf);
    if name.contains('.') {
        let parts = digit_runs(name);
        if parts.len() >= 2 {
            return format!("{}.{}", parts[0], parts[1]);
        }
        return name.to_owned();
    }
    if let Some((series, number)) = parse_doc_id(name) {
        return format!("{series}.{number}");
    }
    name.to_owned()
}

fn strip_known_suffix(mut name: &str) -> &str {
    for suffix in [".pdf", ".docx", ".doc"] {
        if name.len() < suffix.len() {
            continue;
        }
        let start = name.len() - suffix.len();
        let Some(tail) = name.as_bytes().get(start..) else {
            continue;
        };
        if !tail.eq_ignore_ascii_case(suffix.as_bytes()) {
            continue;
        }
        if let Some(stem) = name.get(..start) {
            name = stem;
            break;
        }
    }
    name
}

fn parse_doc_id(name: &str) -> Option<(&str, &str)> {
    let bytes = name.as_bytes();
    if bytes.len() < 5 || !bytes[..5].iter().all(u8::is_ascii_digit) {
        return None;
    }
    if bytes.len() == 5 || matches!(bytes[5], b'-' | b'_') {
        Some((&name[..2], &name[2..5]))
    } else {
        None
    }
}

fn digit_runs(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = None;
    for (index, character) in value.char_indices() {
        if character.is_ascii_digit() {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(begin) = start.take() {
            parts.push(&value[begin..index]);
        }
    }
    if let Some(begin) = start {
        parts.push(&value[begin..]);
    }
    parts
}

/// Event view used by watchlist matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchEvent {
    pub kind: String,
    pub severity: Severity,
    pub subject: Option<String>,
}

impl WatchEvent {
    pub fn new(kind: impl Into<String>, severity: Severity) -> Self {
        Self {
            kind: kind.into(),
            severity,
            subject: None,
        }
    }

    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }
}

/// Returns whether `event` matches the Hub watchlist, matching legacy
/// `matches_watchlist` ordering and kind-category rules.
pub fn matches_watchlist(watchlist: &HubWatchlist, event: &WatchEvent) -> bool {
    let kinds: HashSet<&str> = watchlist
        .kinds
        .iter()
        .map(|kind| kind.trim())
        .filter(|kind| !kind.is_empty())
        .collect();
    if !kinds.is_empty() && !kinds.contains(event.kind.as_str()) {
        return false;
    }
    if event.severity == Severity::Error {
        return true;
    }
    let subject = normalize_spec(event.subject.as_deref().unwrap_or(""));
    if subject.is_empty() {
        return true;
    }
    let specs = normalized_entries(&watchlist.specs);
    let scas = normalized_entries(&watchlist.scas);
    if specs.is_empty() && scas.is_empty() {
        return true;
    }
    if contains_kind(SCAS_KINDS, &event.kind) {
        return scas.contains(&subject);
    }
    if contains_kind(SPEC_KINDS, &event.kind) {
        return specs.contains(&subject);
    }
    specs.contains(&subject) || scas.contains(&subject)
}

fn contains_kind(kinds: &[&str], kind: &str) -> bool {
    kinds.contains(&kind)
}

fn normalized_entries(values: &[String]) -> HashSet<String> {
    values
        .iter()
        .filter_map(|value| {
            let normalized = normalize_spec(value);
            if normalized.is_empty() {
                None
            } else {
                Some(normalized)
            }
        })
        .collect()
}

/// Extracts and normalizes a document subject from an event payload using
/// legacy field priority.
pub fn event_subject_from_payload(payload: &Value) -> Option<String> {
    const FIELDS: [&str; 6] = [
        "subject",
        "document",
        "doc_id",
        "doc_number",
        "filename",
        "path",
    ];
    for field in FIELDS {
        if let Some(raw) = payload.get(field).and_then(Value::as_str) {
            let normalized = normalize_spec(raw);
            if !normalized.is_empty() {
                return Some(normalized);
            }
        }
    }
    None
}

/// Per-job entry in the daily digest report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestResult {
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub new_documents: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub divergence: Option<DigestDivergence>,
}

impl DigestResult {
    pub fn new(name: impl Into<String>, status: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: status.into(),
            duration_s: None,
            error: None,
            new_documents: Vec::new(),
            divergence: None,
        }
    }
}

/// Canonical/viewer divergence summary carried by a digest result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestDivergence {
    #[serde(default)]
    pub canonical: Value,
    #[serde(default)]
    pub viewer: Value,
    pub differ: bool,
}

/// Event entry rendered by [`format_events`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestEvent {
    #[serde(default)]
    pub kind: String,
    #[serde(default = "default_event_severity")]
    pub severity: Severity,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub created_at: String,
}

impl Default for DigestEvent {
    fn default() -> Self {
        Self {
            kind: String::new(),
            severity: default_event_severity(),
            title: String::new(),
            detail: String::new(),
            created_at: String::new(),
        }
    }
}

fn default_event_severity() -> Severity {
    Severity::Info
}

/// Summarizes a potentially multi-line error like legacy `error_summary`.
pub fn error_summary(error: &str) -> String {
    let lines: Vec<&str> = error
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let summary = if lines.len() == 1 || lines[0] == lines[lines.len() - 1] {
        lines[0].to_owned()
    } else {
        format!("{} {}", lines[0], lines[lines.len() - 1])
    };
    if summary.chars().count() <= MAX_ERROR_SUMMARY_CHARS {
        summary
    } else {
        let mut truncated: String = summary.chars().take(MAX_ERROR_SUMMARY_CHARS - 3).collect();
        truncated.push_str("...");
        truncated
    }
}

/// Formats daily job results as the plain-text digest body.
pub fn format_digest(results: &[DigestResult]) -> String {
    let mut lines = Vec::new();
    for result in results {
        let mut line = format!("{}: {}", result.name, result.status);
        if let Some(duration) = result.duration_s {
            line.push_str(&format!(" ({duration}s)"));
        }
        if let Some(error) = &result.error {
            if !error.is_empty() {
                line.push_str(&format!("\n  error: {}", error_summary(error)));
            }
        }
        lines.push(line);
        if !result.new_documents.is_empty() {
            lines.push(format!(
                "  new document versions: {}",
                result.new_documents.join(", ")
            ));
        }
        if let Some(divergence) = &result.divergence {
            if divergence.differ {
                lines.push(format!(
                    "  divergence: canonical {} vs viewer {}",
                    divergence.canonical, divergence.viewer
                ));
            }
        }
    }
    if lines.is_empty() {
        "No scheduled jobs ran.".to_owned()
    } else {
        lines.join("\n")
    }
}

/// Chooses the digest mail subject like legacy `_mail_subject`.
pub fn digest_subject(
    watchlist: &HubWatchlist,
    events: &[WatchEvent],
    changed: bool,
    failed: bool,
) -> Option<String> {
    if !watchlist.specs.is_empty() || !watchlist.scas.is_empty() || !watchlist.kinds.is_empty() {
        let watched: Vec<&WatchEvent> = events
            .iter()
            .filter(|event| matches_watchlist(watchlist, event))
            .collect();
        if watched.is_empty() {
            return None;
        }
        if watched
            .iter()
            .any(|event| contains_kind(NEW_DOCUMENT_KINDS, &event.kind))
        {
            return Some("new documents".to_owned());
        }
        if watched
            .iter()
            .any(|event| event.severity == Severity::Error)
        {
            return Some("daily run failed".to_owned());
        }
        return Some("changes".to_owned());
    }
    if changed {
        Some("new documents".to_owned())
    } else if failed {
        Some("daily run failed".to_owned())
    } else {
        None
    }
}

/// Formats digest events as a plain-text section for mail bodies.
pub fn format_events(events: &[DigestEvent]) -> String {
    let mut lines = Vec::new();
    for event in events {
        let title = if !event.title.is_empty() {
            event.title.as_str()
        } else if !event.kind.is_empty() {
            event.kind.as_str()
        } else {
            "event"
        };
        let mut line = format!("- {} [{}] {title}", event.created_at, event.severity)
            .trim()
            .to_owned();
        let detail = event.detail.trim();
        if !detail.is_empty() {
            line.push_str("\n  ");
            line.push_str(detail);
        }
        lines.push(line);
    }
    if lines.is_empty() {
        "No changes.".to_owned()
    } else {
        lines.join("\n")
    }
}
