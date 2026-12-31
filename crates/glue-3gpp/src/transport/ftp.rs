//! Minimal synchronous FTP/FTPS (explicit `AUTH TLS`) backend.
//!
//! The client opens one fresh control connection per attempt (the caller owns
//! retry/backoff), logs in anonymously by default, switches to binary mode,
//! uses EPSV with PASV fallback, lists with CWD + NLST, reads metadata with
//! SIZE/MDTM and streams RETR downloads through a bounded sink. Server reply
//! parsing handles multi-line replies, and all reply/listing buffers are
//! bounded. Explicit FTPS uses rustls with webpki roots and protects both the
//! control and data connections.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDateTime, Utc};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};

use super::config::{RemoteEntry, RemoteMetadata};
use super::error::TransportError;
use super::hash::DataSink;
use super::path::normalize_remote_path;

const MAX_REPLY_LINE_BYTES: usize = 4096;
const MAX_REPLY_TOTAL_BYTES: usize = 32 * 1024;
const MAX_REPLY_LINES: usize = 128;
const MAX_LISTING_BODY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LISTING_LINE_BYTES: usize = 4096;

pub(crate) struct FtpBackend {
    host: String,
    port: u16,
    tls: bool,
    username: String,
    password: String,
    timeout: Duration,
    tls_config: Option<Arc<ClientConfig>>,
}

impl FtpBackend {
    pub(crate) fn new(
        host: &str,
        port: u16,
        tls: bool,
        username: Option<String>,
        password: Option<String>,
        timeout: Duration,
    ) -> Result<Self, TransportError> {
        let host = host.trim().to_string();
        validate_host(&host)?;
        if port == 0 {
            return Err(TransportError::Config(
                "FTP port must not be zero".to_string(),
            ));
        }
        let username = username.unwrap_or_else(|| "anonymous".to_string());
        if username.is_empty() {
            return Err(TransportError::Config(
                "FTP username must not be empty".to_string(),
            ));
        }
        validate_credential_part(&username, "FTP username")?;
        let password = password.unwrap_or_else(|| {
            if username == "anonymous" {
                "anonymous@".to_string()
            } else {
                String::new()
            }
        });
        validate_credential_part(&password, "FTP password")?;

        let tls_config = if tls { Some(build_tls_config()?) } else { None };

        Ok(Self {
            host,
            port,
            tls,
            username,
            password,
            timeout,
            tls_config,
        })
    }

    fn connect(&self) -> Result<FtpConnection, TransportError> {
        let tcp = connect_host(&self.host, self.port, self.timeout)?;
        let peer_ip = tcp
            .peer_addr()
            .map(|address| address.ip())
            .map_err(|source| TransportError::from_io("reading FTP peer address", source))?;
        let mut connection = FtpConnection {
            stream: FtpStream::Plain(tcp),
            peer_ip,
            host: self.host.clone(),
        };

        let greeting = connection.read_reply("reading FTP greeting")?;
        let greeting = if greeting.code == 120 {
            connection.read_reply("reading FTP greeting")?
        } else {
            greeting
        };
        if greeting.code != 220 {
            return Err(reply_error("FTP greeting", &greeting));
        }

        if self.tls {
            let auth = connection.send_command("AUTH", Some("TLS"))?;
            if auth.code != 234 {
                return Err(reply_error("FTP AUTH TLS", &auth));
            }
            let tls_config = self.tls_config.clone().ok_or_else(|| {
                TransportError::Config("FTPS requested without a TLS configuration".to_string())
            })?;
            connection = connection.upgrade_tls(tls_config)?;
        }

        let user = connection.send_command("USER", Some(&self.username))?;
        match user.code {
            230 | 202 => {}
            331 => {
                let pass = connection.send_command("PASS", Some(&self.password))?;
                if !matches!(pass.code, 230 | 202) {
                    return Err(login_error(pass.code));
                }
            }
            code => return Err(login_error(code)),
        }

        let type_reply = connection.send_command("TYPE", Some("I"))?;
        if type_reply.code != 200 {
            return Err(reply_error("FTP TYPE I", &type_reply));
        }
        if self.tls {
            for (verb, argument) in [("PBSZ", "0"), ("PROT", "P")] {
                let reply = connection.send_command(verb, Some(argument))?;
                if reply.code != 200 {
                    return Err(reply_error(&format!("FTP {verb} {argument}"), &reply));
                }
            }
        }
        Ok(connection)
    }

    pub(crate) fn list_dir(
        &self,
        remote_dir: &str,
        max_entries: usize,
    ) -> Result<Vec<RemoteEntry>, TransportError> {
        let directory = normalize_remote_path(remote_dir)?;
        let mut connection = self.connect()?;
        let result = (|| {
            let cwd = connection.send_command("CWD", Some(&directory))?;
            if cwd.code != 250 {
                return Err(reply_error(&format!("FTP CWD {directory}"), &cwd));
            }
            let entries = match self.list_via_list(&mut connection, &directory, max_entries)? {
                Some(entries) => entries,
                None => self.list_via_nlst(&mut connection, &directory, max_entries)?,
            };
            Ok(entries)
        })();
        if result.is_ok() {
            let _ = connection.send_command("QUIT", None);
        }
        result
    }

    /// List using `LIST`, which distinguishes directories from files (many
    /// servers return bare names from `NLST` without a trailing slash, making
    /// directories indistinguishable from files). Returns `Ok(None)` when the
    /// server rejects `LIST`, allowing the caller to fall back to `NLST`.
    fn list_via_list(
        &self,
        connection: &mut FtpConnection,
        directory: &str,
        max_entries: usize,
    ) -> Result<Option<Vec<RemoteEntry>>, TransportError> {
        let action = format!("FTP LIST {directory}");
        let data_port = connection.enter_passive()?;
        let data_tcp = connect_peer(connection.peer_ip, data_port, self.timeout)?;
        let listing = connection.send_command("LIST", None)?;
        if matches!(listing.code, 500 | 501 | 502 | 504) {
            drop(data_tcp);
            return Ok(None);
        }
        if !matches!(listing.code, 125 | 150) {
            drop(data_tcp);
            return Err(reply_error(&action, &listing));
        }
        let mut data = self.wrap_data_stream(data_tcp)?;
        let body = read_listing_body(&mut data, &action)?;
        drop(data);
        let final_reply = connection.read_reply(&action)?;
        if !matches!(final_reply.code, 226 | 250) {
            return Err(reply_error(&action, &final_reply));
        }
        let (recognized, entries) = parse_list(&body, max_entries)?;
        if recognized == 0 && !body.iter().all(|byte| byte.is_ascii_whitespace()) {
            return Ok(None);
        }
        Ok(Some(entries))
    }

    fn list_via_nlst(
        &self,
        connection: &mut FtpConnection,
        directory: &str,
        max_entries: usize,
    ) -> Result<Vec<RemoteEntry>, TransportError> {
        let action = format!("FTP NLST {directory}");
        let data_port = connection.enter_passive()?;
        let data_tcp = connect_peer(connection.peer_ip, data_port, self.timeout)?;
        let listing = connection.send_command("NLST", None)?;
        if !matches!(listing.code, 125 | 150) {
            drop(data_tcp);
            return Err(reply_error(&action, &listing));
        }
        let mut data = self.wrap_data_stream(data_tcp)?;
        let body = read_listing_body(&mut data, &action)?;
        drop(data);
        let final_reply = connection.read_reply(&action)?;
        if !matches!(final_reply.code, 226 | 250) {
            return Err(reply_error(&action, &final_reply));
        }
        parse_nlst(&body, max_entries, directory)
    }

    pub(crate) fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, TransportError> {
        let path = normalize_remote_path(remote_path)?;
        let mut connection = self.connect()?;
        let result = (|| {
            let size_reply = connection.send_command("SIZE", Some(&path))?;
            let size = match size_reply.code {
                213 => MetaValue::Value(parse_size_reply(&size_reply, &path)?),
                500 | 501 | 502 | 504 => MetaValue::Unsupported,
                550 => MetaValue::Missing,
                _ => return Err(reply_error(&format!("FTP SIZE {path}"), &size_reply)),
            };

            let mdtm_reply = connection.send_command("MDTM", Some(&path))?;
            let modified = match mdtm_reply.code {
                213 => MetaValue::Value(parse_mdtm_reply(&mdtm_reply, &path)?),
                500 | 501 | 502 | 504 => MetaValue::Unsupported,
                550 => MetaValue::Missing,
                _ => return Err(reply_error(&format!("FTP MDTM {path}"), &mdtm_reply)),
            };

            if matches!(size, MetaValue::Missing) && matches!(modified, MetaValue::Missing) {
                return Err(TransportError::PermanentStatus {
                    protocol: "FTP",
                    status: Some(550),
                    message: format!("FTP metadata {path}: file not found"),
                });
            }

            Ok(RemoteMetadata {
                size: match size {
                    MetaValue::Value(value) => Some(value),
                    MetaValue::Unsupported | MetaValue::Missing => None,
                },
                modified: match modified {
                    MetaValue::Value(value) => Some(value),
                    MetaValue::Unsupported | MetaValue::Missing => None,
                },
            })
        })();
        if result.is_ok() {
            let _ = connection.send_command("QUIT", None);
        }
        result
    }

    pub(crate) fn download_to(
        &self,
        remote_path: &str,
        sink: &mut dyn DataSink,
        limit: u64,
    ) -> Result<(), TransportError> {
        let path = normalize_remote_path(remote_path)?;
        let mut connection = self.connect()?;
        let result = (|| {
            let size_reply = connection.send_command("SIZE", Some(&path))?;
            let known_size = match size_reply.code {
                213 => {
                    let size = parse_size_reply(&size_reply, &path)?;
                    if size > limit {
                        return Err(TransportError::TooLarge {
                            limit,
                            context: format!("FTP download {path}"),
                        });
                    }
                    Some(size)
                }
                400..=499 => return Err(reply_error(&format!("FTP SIZE {path}"), &size_reply)),
                // Unsupported or missing SIZE is handled by RETR itself.
                _ => None,
            };

            let data_port = connection.enter_passive()?;
            let data_tcp = connect_peer(connection.peer_ip, data_port, self.timeout)?;
            let action = format!("FTP RETR {path}");
            let retr = connection.send_command("RETR", Some(&path))?;
            if !matches!(retr.code, 125 | 150) {
                drop(data_tcp);
                return Err(reply_error(&action, &retr));
            }
            let mut data = self.wrap_data_stream(data_tcp)?;
            let mut buffer = [0u8; 64 * 1024];
            let mut total: u64 = 0;
            loop {
                let read = match data.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(source) => {
                        return Err(TransportError::from_io(
                            format!("reading FTP data for {path}"),
                            source,
                        ));
                    }
                };
                total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
                sink.write_data(&buffer[..read])?;
            }
            drop(data);
            let final_reply = connection.read_reply(&action)?;
            if !matches!(final_reply.code, 226 | 250) {
                return Err(reply_error(&action, &final_reply));
            }
            if let Some(expected) = known_size {
                if total != expected {
                    return Err(TransportError::Protocol(format!(
                        "FTP transfer size mismatch for {path}: expected {expected} bytes, got {total}"
                    )));
                }
            }
            Ok(())
        })();
        if result.is_ok() {
            let _ = connection.send_command("QUIT", None);
        }
        result
    }

    fn wrap_data_stream(&self, tcp: TcpStream) -> Result<DataStream, TransportError> {
        if self.tls {
            let config = self.tls_config.clone().ok_or_else(|| {
                TransportError::Config("FTPS data connection without TLS configuration".to_string())
            })?;
            let stream = tls_wrap(tcp, &self.host, config)?;
            Ok(DataStream::Tls(Box::new(stream)))
        } else {
            Ok(DataStream::Plain(tcp))
        }
    }
}

enum MetaValue<T> {
    Value(T),
    Unsupported,
    Missing,
}

enum FtpStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for FtpStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for FtpStream {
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

enum DataStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for DataStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

struct FtpReply {
    code: u16,
    text: String,
}

struct FtpConnection {
    stream: FtpStream,
    peer_ip: IpAddr,
    host: String,
}

impl FtpConnection {
    fn write_command_line(&mut self, line: &[u8]) -> Result<(), TransportError> {
        self.stream
            .write_all(line)
            .map_err(|source| TransportError::from_io("sending FTP command", source))?;
        self.stream
            .flush()
            .map_err(|source| TransportError::from_io("flushing FTP command", source))
    }

    fn send_command(
        &mut self,
        verb: &str,
        arguments: Option<&str>,
    ) -> Result<FtpReply, TransportError> {
        if verb.is_empty()
            || !verb
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        {
            return Err(TransportError::Protocol(format!(
                "invalid FTP command verb: {verb:?}"
            )));
        }
        if let Some(args) = arguments {
            if args.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | 0)) {
                return Err(TransportError::InvalidPath(
                    "FTP command argument contains control characters".to_string(),
                ));
            }
        }
        let mut line = String::with_capacity(verb.len() + arguments.map_or(0, str::len) + 3);
        line.push_str(verb);
        if let Some(args) = arguments {
            line.push(' ');
            line.push_str(args);
        }
        line.push_str("\r\n");
        self.write_command_line(line.as_bytes())?;
        self.read_reply(&format!("reading FTP {verb} reply"))
    }

    fn read_reply(&mut self, context: &str) -> Result<FtpReply, TransportError> {
        let first = self.read_control_line(context)?;
        let bytes = first.as_bytes();
        let (code, multiline, text) = parse_reply_head(&first)?;
        let mut text = text.to_string();
        if !multiline {
            return Ok(FtpReply { code, text });
        }

        let mut total_bytes = bytes.len() + 2;
        let mut line_count = 1usize;
        loop {
            let line = self.read_control_line(context)?;
            line_count += 1;
            total_bytes = total_bytes.saturating_add(line.len() + 2);
            if line_count > MAX_REPLY_LINES || total_bytes > MAX_REPLY_TOTAL_BYTES {
                return Err(TransportError::Protocol(
                    "FTP multi-line reply exceeds bounds".to_string(),
                ));
            }
            let line_bytes = line.as_bytes();
            let is_final =
                line_bytes.len() >= 4 && line_bytes[..3] == bytes[..3] && line_bytes[3] == b' ';
            if is_final {
                if line.len() > 4 {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&line[4..]);
                }
                return Ok(FtpReply { code, text });
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line);
        }
    }

    fn read_control_line(&mut self, context: &str) -> Result<String, TransportError> {
        let mut line = Vec::new();
        let mut buffer = [0u8; 1];
        loop {
            match self.stream.read(&mut buffer) {
                Ok(0) => {
                    return Err(TransportError::Io {
                        context: context.to_string(),
                        source: io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "FTP control connection closed",
                        ),
                    });
                }
                Ok(_) => match buffer[0] {
                    b'\n' => break,
                    b'\r' => {}
                    byte => {
                        if line.len() >= MAX_REPLY_LINE_BYTES {
                            return Err(TransportError::Protocol(
                                "FTP reply line exceeds bounds".to_string(),
                            ));
                        }
                        line.push(byte);
                    }
                },
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(TransportError::from_io(context.to_string(), source));
                }
            }
        }
        String::from_utf8(line)
            .map_err(|_| TransportError::Protocol("FTP reply is not valid UTF-8".to_string()))
    }

    fn enter_passive(&mut self) -> Result<u16, TransportError> {
        let epsv = self.send_command("EPSV", None)?;
        match epsv.code {
            229 => return parse_epsv_port(&epsv.text),
            500 | 501 | 502 | 504 | 522 => {}
            _ => return Err(reply_error("FTP EPSV", &epsv)),
        }
        let pasv = self.send_command("PASV", None)?;
        if pasv.code == 227 {
            parse_pasv_port(&pasv.text)
        } else {
            Err(reply_error("FTP PASV", &pasv))
        }
    }

    fn upgrade_tls(mut self, config: Arc<ClientConfig>) -> Result<Self, TransportError> {
        let plain = match self.stream {
            FtpStream::Plain(stream) => stream,
            FtpStream::Tls(_) => {
                return Err(TransportError::Protocol(
                    "FTP control connection is already using TLS".to_string(),
                ));
            }
        };
        let stream = tls_wrap(plain, &self.host, config)?;
        self.stream = FtpStream::Tls(Box::new(stream));
        Ok(self)
    }
}

fn tls_wrap(
    tcp: TcpStream,
    host: &str,
    config: Arc<ClientConfig>,
) -> Result<StreamOwned<ClientConnection, TcpStream>, TransportError> {
    let server_name = ServerName::try_from(host.to_string())
        .map_err(|_| TransportError::Config(format!("invalid TLS server name: {host}")))?;
    let connection = ClientConnection::new(config, server_name)
        .map_err(|error| TransportError::Protocol(format!("TLS setup failed: {error}")))?;
    Ok(StreamOwned::new(connection, tcp))
}

// rustls 0.23.48 deprecated the ring-backed default builder/provider in favor
// of post-quantum-capable providers. Glue deliberately uses ring + webpki roots
// for a small, Nix-reproducible, OpenSSL-free TLS stack; keep the explicit
// ring provider and allow the deprecation until a neutral builder is needed.
#[allow(deprecated)]
fn build_tls_config() -> Result<Arc<ClientConfig>, TransportError> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .roots
        .extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| TransportError::Config(format!("TLS configuration error: {error}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn validate_host(host: &str) -> Result<(), TransportError> {
    if host.is_empty() {
        return Err(TransportError::Config(
            "FTP host must not be empty".to_string(),
        ));
    }
    if host.len() > 253 {
        return Err(TransportError::Config("FTP host is too long".to_string()));
    }
    if host.chars().any(|ch| {
        ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '\\' | '@' | '?' | '#')
    }) {
        return Err(TransportError::Config(
            "FTP host contains invalid characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_credential_part(value: &str, label: &str) -> Result<(), TransportError> {
    if value.contains(['\r', '\n', '\0']) || value.chars().any(char::is_control) {
        return Err(TransportError::Config(format!(
            "{label} contains control characters"
        )));
    }
    Ok(())
}

fn connect_host(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, TransportError> {
    let addresses: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|source| {
            TransportError::from_io(format!("resolving FTP host {host}:{port}"), source)
        })?
        .collect();
    if addresses.is_empty() {
        return Err(TransportError::Io {
            context: format!("resolving FTP host {host}:{port}"),
            source: io::Error::new(io::ErrorKind::NotFound, "no addresses resolved"),
        });
    }
    let mut last_error = None;
    for address in addresses {
        match connect_addr(address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| TransportError::Io {
        context: format!("connecting to FTP {host}:{port}"),
        source: io::Error::other("connection failed"),
    }))
}

fn connect_peer(ip: IpAddr, port: u16, timeout: Duration) -> Result<TcpStream, TransportError> {
    connect_addr(SocketAddr::new(ip, port), timeout)
}

fn connect_addr(address: SocketAddr, timeout: Duration) -> Result<TcpStream, TransportError> {
    let stream = TcpStream::connect_timeout(&address, timeout).map_err(|source| {
        TransportError::from_io(format!("connecting to FTP data address {address}"), source)
    })?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|source| TransportError::from_io("setting FTP read timeout", source))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|source| TransportError::from_io("setting FTP write timeout", source))?;
    Ok(stream)
}

fn parse_reply_head(line: &str) -> Result<(u16, bool, &str), TransportError> {
    let bytes = line.as_bytes();
    if bytes.len() < 3 || !bytes[..3].iter().all(u8::is_ascii_digit) {
        return Err(TransportError::Protocol(format!(
            "malformed FTP reply line: {line:?}"
        )));
    }
    let code = line[..3]
        .parse::<u16>()
        .map_err(|_| TransportError::Protocol("invalid FTP reply code".to_string()))?;
    match bytes.get(3).copied() {
        Some(b'-') => {
            let text = if line.len() > 4 { &line[4..] } else { "" };
            Ok((code, true, text))
        }
        Some(b' ') | None => {
            let text = if line.len() > 4 { &line[4..] } else { "" };
            Ok((code, false, text))
        }
        Some(_) => Err(TransportError::Protocol(
            "malformed FTP reply separator".to_string(),
        )),
    }
}

fn reply_error(action: &str, reply: &FtpReply) -> TransportError {
    let message = format!("{action}: {} {}", reply.code, reply.text.trim());
    status_error(action, reply.code, message)
}

fn login_error(code: u16) -> TransportError {
    // Never include server reply text for login failures: a hostile server
    // could echo credentials back into an error message.
    let message = format!("FTP login failed with status {code}");
    status_error("FTP login", code, message)
}

fn status_error(action: &str, code: u16, message: String) -> TransportError {
    if (400..500).contains(&code) {
        TransportError::TransientStatus {
            protocol: "FTP",
            status: Some(code),
            message,
        }
    } else if (500..600).contains(&code) {
        TransportError::PermanentStatus {
            protocol: "FTP",
            status: Some(code),
            message,
        }
    } else {
        TransportError::Protocol(format!(
            "unexpected FTP status {code} for {action}: {message}"
        ))
    }
}

fn parse_size_reply(reply: &FtpReply, path: &str) -> Result<u64, TransportError> {
    reply.text.trim().parse::<u64>().map_err(|_| {
        TransportError::Protocol(format!("invalid FTP SIZE reply for {path}: {}", reply.text))
    })
}

fn parse_mdtm_reply(reply: &FtpReply, path: &str) -> Result<chrono::DateTime<Utc>, TransportError> {
    let token = reply.text.split_whitespace().next().unwrap_or("");
    let core = token.split('.').next().unwrap_or(token);
    if core.len() != 14 || !core.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(TransportError::Protocol(format!(
            "invalid FTP MDTM reply for {path}: {}",
            reply.text
        )));
    }
    NaiveDateTime::parse_from_str(core, "%Y%m%d%H%M%S")
        .map(|timestamp| timestamp.and_utc())
        .map_err(|_| {
            TransportError::Protocol(format!(
                "invalid FTP MDTM timestamp for {path}: {}",
                reply.text
            ))
        })
}

fn parse_epsv_port(text: &str) -> Result<u16, TransportError> {
    let open = text
        .find('(')
        .ok_or_else(|| TransportError::Protocol("malformed FTP EPSV reply".to_string()))?;
    let close = text[open + 1..]
        .find(')')
        .ok_or_else(|| TransportError::Protocol("malformed FTP EPSV reply".to_string()))?;
    let inner = &text[open + 1..open + 1 + close];
    let fields: Vec<&str> = inner.split('|').collect();
    if fields.len() != 5
        || !fields[..3].iter().all(|field| field.is_empty())
        || !fields[4].is_empty()
    {
        return Err(TransportError::Protocol(
            "malformed FTP EPSV reply".to_string(),
        ));
    }
    let port = fields[3]
        .trim()
        .parse::<u16>()
        .map_err(|_| TransportError::Protocol("invalid FTP EPSV port".to_string()))?;
    if port == 0 {
        return Err(TransportError::Protocol(
            "FTP EPSV returned port zero".to_string(),
        ));
    }
    Ok(port)
}

fn parse_pasv_port(text: &str) -> Result<u16, TransportError> {
    let open = text
        .find('(')
        .ok_or_else(|| TransportError::Protocol("malformed FTP PASV reply".to_string()))?;
    let close = text[open + 1..]
        .find(')')
        .ok_or_else(|| TransportError::Protocol("malformed FTP PASV reply".to_string()))?;
    let inner = &text[open + 1..open + 1 + close];
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if parts.len() != 6 {
        return Err(TransportError::Protocol(
            "malformed FTP PASV reply".to_string(),
        ));
    }
    let mut numbers = [0u8; 6];
    for (slot, part) in numbers.iter_mut().zip(parts.iter()) {
        *slot = part
            .parse::<u8>()
            .map_err(|_| TransportError::Protocol("invalid FTP PASV reply".to_string()))?;
    }
    let port = u16::from(numbers[4]) * 256 + u16::from(numbers[5]);
    if port == 0 {
        return Err(TransportError::Protocol(
            "FTP PASV returned port zero".to_string(),
        ));
    }
    Ok(port)
}

fn read_listing_body(data: &mut DataStream, context: &str) -> Result<Vec<u8>, TransportError> {
    let mut body = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = match data.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(TransportError::from_io(context.to_string(), source));
            }
        };
        let new_len = body.len().saturating_add(read);
        if u64::try_from(new_len).unwrap_or(u64::MAX) > MAX_LISTING_BODY_BYTES {
            return Err(TransportError::TooLarge {
                limit: MAX_LISTING_BODY_BYTES,
                context: context.to_string(),
            });
        }
        body.extend_from_slice(&buffer[..read]);
    }
    Ok(body)
}

fn skip_whitespace_fields(line: &str, count: usize) -> Option<&str> {
    let mut seen = 0usize;
    let mut in_field = false;
    for (index, ch) in line.char_indices() {
        if ch.is_whitespace() {
            if in_field {
                seen += 1;
                in_field = false;
                if seen == count {
                    return Some(line[index..].trim_start());
                }
            }
        } else {
            in_field = true;
        }
    }
    None
}

fn parse_list_line(line: &str) -> Option<(&str, bool)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // DOS/Windows listing: `09-02-26  03:04PM       <DIR>          Docs`
    // or `09-02-26  03:04PM           12345 file.zip`.
    if let Some(index) = trimmed.find("<DIR>") {
        let name = trimmed[index + "<DIR>".len()..].trim();
        if !name.is_empty() {
            return Some((name, true));
        }
    }

    // Unix listing: `drwxr-xr-x 2 owner group 4096 Jan  2 03:04 name`.
    if let Some(perms) = trimmed.split_whitespace().next() {
        if perms.len() == 10
            && matches!(perms.as_bytes()[0], b'd' | b'-' | b'l')
            && perms[1..]
                .chars()
                .all(|ch| matches!(ch, 'r' | 'w' | 'x' | 's' | 'S' | 't' | 'T' | '-'))
        {
            let rest = skip_whitespace_fields(trimmed, 8)?;
            let name = if perms.starts_with('l') {
                rest.split(" -> ").next().unwrap_or(rest)
            } else {
                rest
            };
            if !name.trim().is_empty() {
                return Some((name.trim(), perms.starts_with('d')));
            }
        }
    }

    // DOS file entries have date, time, size, then the name (which may
    // contain spaces).
    let fields: Vec<&str> = trimmed.split_whitespace().collect();
    if fields.len() >= 4 {
        let date_like = fields[0].matches('-').count() == 2
            && fields[0].chars().any(|ch| ch.is_ascii_digit());
        let time_like = fields[1].contains(':');
        if date_like && time_like {
            let name = skip_whitespace_fields(trimmed, 3)?;
            if !name.trim().is_empty() {
                return Some((name.trim(), false));
            }
        }
    }
    None
}

fn parse_list(
    body: &[u8],
    max_entries: usize,
) -> Result<(usize, Vec<RemoteEntry>), TransportError> {
    let text = String::from_utf8_lossy(body);
    let mut recognized = 0usize;
    let mut entries = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("total ") {
            continue;
        }
        let Some((name, is_dir)) = parse_list_line(line) else {
            continue;
        };
        recognized += 1;
        if name.len() > MAX_LISTING_LINE_BYTES
            || name.contains('\\')
            || name.chars().any(|ch| ch == '\0' || ch.is_control())
        {
            continue;
        }
        if name == "." || name == ".." || name.contains('/') {
            continue;
        }
        if entries.len() >= max_entries {
            return Err(TransportError::ListingTooLarge { limit: max_entries });
        }
        entries.push(RemoteEntry {
            name: name.to_string(),
            size: None,
            modified: None,
            is_dir,
        });
    }
    Ok((recognized, entries))
}

fn parse_nlst(
    body: &[u8],
    max_entries: usize,
    directory: &str,
) -> Result<Vec<RemoteEntry>, TransportError> {
    let text = String::from_utf8_lossy(body);
    let mut entries = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.len() > MAX_LISTING_LINE_BYTES {
            return Err(TransportError::Protocol(format!(
                "FTP listing line for {directory} exceeds bounds"
            )));
        }
        if line == "." || line == ".." {
            continue;
        }
        let is_dir = line.ends_with('/');
        let trimmed = line.trim_end_matches('/');
        let components: Vec<&str> = trimmed.split('/').collect();
        if components
            .iter()
            .any(|component| *component == "." || *component == "..")
        {
            continue;
        }
        let name = components.last().copied().unwrap_or("");
        if name.is_empty()
            || name.contains('\\')
            || name.chars().any(|ch| ch == '\0' || ch.is_control())
        {
            continue;
        }
        if entries.len() >= max_entries {
            return Err(TransportError::ListingTooLarge { limit: max_entries });
        }
        entries.push(RemoteEntry {
            name: name.to_string(),
            size: None,
            modified: None,
            is_dir,
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiline_reply_bounds() {
        let (code, multiline, text) = parse_reply_head("211-Features:").unwrap();
        assert_eq!(code, 211);
        assert!(multiline);
        assert_eq!(text, "Features:");
        let (code, multiline, text) = parse_reply_head("200 Ready").unwrap();
        assert_eq!(code, 200);
        assert!(!multiline);
        assert_eq!(text, "Ready");
        assert!(parse_reply_head("bad").is_err());
        assert!(parse_reply_head("200x").is_err());
    }

    #[test]
    fn parses_passive_ports() {
        assert_eq!(
            parse_epsv_port("Entering Extended Passive Mode (|||51234|)").unwrap(),
            51234
        );
        assert_eq!(
            parse_pasv_port("Entering Passive Mode (127,0,0,1,200,1).").unwrap(),
            51201
        );
        assert!(parse_epsv_port("bad").is_err());
        assert!(parse_pasv_port("Entering Passive Mode (1,2,3,4,5)").is_err());
        assert!(parse_epsv_port("Entering Extended Passive Mode (|||0|)").is_err());
    }

    #[test]
    fn parses_dos_listing_and_marks_directories() {
        let body = b"11-20-26  10:34PM              1603871 AgendaWithTdocAllocation_2026-11-20_16h35.htm\r\n11-20-26  11:05PM       <DIR>          Docs\r\n11-20-26  11:04PM       <DIR>          Inbox\r\n";
        let (recognized, entries) = parse_list(body, 10).unwrap();
        assert_eq!(recognized, 3);
        let summary: Vec<(&str, bool)> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.is_dir))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("AgendaWithTdocAllocation_2026-11-20_16h35.htm", false),
                ("Docs", true),
                ("Inbox", true),
            ]
        );
    }

    #[test]
    fn parses_unix_listing_and_names_with_spaces() {
        let body = b"total 12\r\ndrwxr-xr-x 2 owner group 4096 Jan  2 03:04 Inbox Drafts\r\n-rw-r--r-- 1 owner group 123 Jan  2 03:04 agenda file.htm\nlrwxrwxrwx 1 owner group 5 Jan  2 03:04 link -> target\n";
        let (recognized, entries) = parse_list(body, 10).unwrap();
        assert_eq!(recognized, 3);
        assert_eq!(entries[0].name, "Inbox Drafts");
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].name, "agenda file.htm");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[2].name, "link");
    }

    #[test]
    fn parses_nlst_names_and_limits() {
        let body = b"a.zip\r\n/dir/b.zip\r\n\r\n../../evil\r\nc/\r\n";
        let entries = parse_nlst(body, 10, "/dir").unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["a.zip", "b.zip", "c"]);
        assert!(!entries[0].is_dir);
        assert!(entries[2].is_dir);
        assert!(matches!(
            parse_nlst(body, 2, "/dir"),
            Err(TransportError::ListingTooLarge { limit: 2 })
        ));
    }
}
