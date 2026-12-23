//! Offline tests for `glue_web::hub_notify`: local fake SMTP servers,
//! synthetic TLS fixtures, digest formatting, spec normalization and
//! watchlist matching. No external network or real mail service is used.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use glue_core::config::{HubNotifyConfig, HubWatchlist};
use glue_core::events::Severity;
use glue_web::hub_notify::{
    digest_subject, error_summary, event_subject_from_payload, format_digest, format_events,
    matches_watchlist, normalize_spec, resolve_password_with, send_digest, DigestDivergence,
    DigestEvent, DigestResult, NotifyError, SmtpClient, WatchEvent, NEW_DOCUMENT_KINDS, SCAS_KINDS,
    SPEC_KINDS,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::json;
use tempfile::tempdir;

// ---------------------------------------------------------------------------
// Fake SMTP server
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ServerTls {
    None,
    StartTls,
    Implicit,
}

#[derive(Clone)]
struct ServerOptions {
    tls: ServerTls,
    advertise_starttls: bool,
    auth_mechanisms: Vec<&'static str>,
    expected_username: Option<&'static str>,
    expected_password: Option<&'static str>,
    greeting: Option<(u16, &'static str)>,
    mail_reject: Option<(u16, &'static str)>,
    rcpt_reject: Option<(u16, &'static str)>,
    data_reject: Option<(u16, &'static str)>,
    data_final_reject: Option<(u16, &'static str)>,
    hang_before_greeting: Option<Duration>,
    echo_auth_failure: bool,
    reject_includes_password: bool,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            tls: ServerTls::None,
            advertise_starttls: false,
            auth_mechanisms: Vec::new(),
            expected_username: None,
            expected_password: None,
            greeting: None,
            mail_reject: None,
            rcpt_reject: None,
            data_reject: None,
            data_final_reject: None,
            hang_before_greeting: None,
            echo_auth_failure: false,
            reject_includes_password: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Captured {
    used_tls: bool,
    starttls_used: bool,
    auth_user: Option<String>,
    auth_password: Option<String>,
    auth_mechanism: Option<String>,
    auth_attempts: usize,
    mail_from: Option<String>,
    rcpt_to: Vec<String>,
    data: Option<Vec<u8>>,
    saw_quit: bool,
    commands: Vec<String>,
}

enum ServerStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl ServerStream {
    fn into_tls(self, config: Arc<ServerConfig>) -> io::Result<Self> {
        match self {
            Self::Plain(tcp) => {
                let connection = ServerConnection::new(config).map_err(io::Error::other)?;
                Ok(Self::Tls(Box::new(StreamOwned::new(connection, tcp))))
            }
            Self::Tls(_) => Err(io::Error::other("server stream already uses TLS")),
        }
    }
}

impl Read for ServerStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for ServerStream {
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

struct FakeSmtpServer {
    addr: SocketAddr,
    captured: Arc<Mutex<Captured>>,
    handle: Option<JoinHandle<()>>,
}

impl FakeSmtpServer {
    fn start(options: ServerOptions) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake SMTP listener");
        let addr = listener.local_addr().expect("fake SMTP address");
        let captured = Arc::new(Mutex::new(Captured::default()));
        let thread_captured = Arc::clone(&captured);
        let handle = thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let _ = serve_connection(stream, options, thread_captured);
            }
        });
        Self {
            addr,
            captured,
            handle: Some(handle),
        }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn join(mut self) -> Captured {
        if let Some(handle) = self.handle.take() {
            handle.join().expect("fake SMTP thread");
        }
        self.captured.lock().expect("captured lock").clone()
    }
}

impl Drop for FakeSmtpServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/hub/tls")
        .join(name)
}

fn read_fixture(name: &str) -> Vec<u8> {
    fs::read(fixture_path(name)).expect("read synthetic TLS fixture")
}

#[allow(deprecated)]
fn server_tls_config() -> Arc<ServerConfig> {
    let certificate = CertificateDer::from(read_fixture("server.cert.der"));
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(read_fixture("server.key.der")));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("server protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .expect("server certificate/key");
    Arc::new(config)
}

fn read_server_line(stream: &mut ServerStream) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                if line.is_empty() {
                    return Ok(None);
                }
                break;
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
                if line.len() > 64 * 1024 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "server line too long",
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(Some(line))
}

fn write_server_bytes(stream: &mut ServerStream, bytes: &[u8]) -> io::Result<()> {
    stream.write_all(bytes)?;
    stream.flush()
}

fn send_reply(stream: &mut ServerStream, code: u16, text: &str) -> io::Result<()> {
    write_server_bytes(stream, format!("{code} {text}\r\n").as_bytes())
}

fn send_multiline_reply(stream: &mut ServerStream, code: u16, lines: &[String]) -> io::Result<()> {
    if lines.len() == 1 {
        return send_reply(stream, code, &lines[0]);
    }
    let mut output = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index + 1 == lines.len() {
            output.push_str(&format!("{code} {line}\r\n"));
        } else {
            output.push_str(&format!("{code}-{line}\r\n"));
        }
    }
    write_server_bytes(stream, output.as_bytes())
}

fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::new();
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

fn b64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = 0_u32;
    let mut bits = 0_u32;
    for &byte in input {
        if byte == b'=' {
            break;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = ((buffer & 0xff_ffff) << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(output)
}

fn decode_token(token: &[u8]) -> String {
    String::from_utf8_lossy(&b64_decode(token).unwrap_or_default()).into_owned()
}

fn auth_reply(options: &ServerOptions, user: &str, password: &str) -> (u16, String) {
    let expected_user = options.expected_username.unwrap_or("");
    let expected_password = options.expected_password.unwrap_or("");
    if user == expected_user && password == expected_password {
        (235, "Authentication successful".to_owned())
    } else if options.echo_auth_failure {
        (
            535,
            format!("Authentication credentials invalid for {password}"),
        )
    } else {
        (535, "Authentication credentials invalid".to_owned())
    }
}

fn record_auth(captured: &Arc<Mutex<Captured>>, mechanism: &str, user: &str, password: &str) {
    let mut state = captured.lock().expect("captured lock");
    state.auth_attempts += 1;
    state.auth_mechanism = Some(mechanism.to_owned());
    state.auth_user = Some(user.to_owned());
    state.auth_password = Some(password.to_owned());
}

fn handle_auth_plain(
    stream: &mut ServerStream,
    options: &ServerOptions,
    line: &str,
    captured: &Arc<Mutex<Captured>>,
) -> io::Result<()> {
    if !options
        .auth_mechanisms
        .iter()
        .any(|mechanism| mechanism.eq_ignore_ascii_case("PLAIN"))
    {
        return send_reply(stream, 504, "Unrecognized authentication type");
    }
    let token = line.split_whitespace().nth(2).unwrap_or("");
    let decoded = b64_decode(token.as_bytes()).unwrap_or_default();
    let parts: Vec<&[u8]> = decoded.split(|&byte| byte == 0).collect();
    let (user, password) = if parts.len() >= 3 {
        (
            String::from_utf8_lossy(parts[1]).into_owned(),
            String::from_utf8_lossy(parts[2]).into_owned(),
        )
    } else {
        (String::new(), String::new())
    };
    record_auth(captured, "PLAIN", &user, &password);
    let (code, text) = auth_reply(options, &user, &password);
    send_reply(stream, code, &text)
}

fn handle_auth_login(
    stream: &mut ServerStream,
    options: &ServerOptions,
    captured: &Arc<Mutex<Captured>>,
) -> io::Result<()> {
    if !options
        .auth_mechanisms
        .iter()
        .any(|mechanism| mechanism.eq_ignore_ascii_case("LOGIN"))
    {
        return send_reply(stream, 504, "Unrecognized authentication type");
    }
    send_reply(stream, 334, &b64_encode(b"Username:"))?;
    let Some(user_line) = read_server_line(stream)? else {
        return Ok(());
    };
    let user = decode_token(&user_line);
    send_reply(stream, 334, &b64_encode(b"Password:"))?;
    let Some(password_line) = read_server_line(stream)? else {
        return Ok(());
    };
    let password = decode_token(&password_line);
    record_auth(captured, "LOGIN", &user, &password);
    let (code, text) = auth_reply(options, &user, &password);
    send_reply(stream, code, &text)
}

fn serve_connection(
    tcp: TcpStream,
    options: ServerOptions,
    captured: Arc<Mutex<Captured>>,
) -> io::Result<()> {
    tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut tls_active = options.tls == ServerTls::Implicit;
    let mut stream = if tls_active {
        let connection = ServerConnection::new(server_tls_config()).map_err(io::Error::other)?;
        ServerStream::Tls(Box::new(StreamOwned::new(connection, tcp)))
    } else {
        ServerStream::Plain(tcp)
    };
    if tls_active {
        captured.lock().expect("captured lock").used_tls = true;
    }
    if let Some(delay) = options.hang_before_greeting {
        thread::sleep(delay);
    }
    if let Some((code, text)) = options.greeting {
        send_reply(&mut stream, code, text)?;
    } else {
        send_reply(&mut stream, 220, "localhost ESMTP ready")?;
    }

    while let Some(line_bytes) = read_server_line(&mut stream)? {
        let line = String::from_utf8_lossy(&line_bytes).into_owned();
        captured
            .lock()
            .expect("captured lock")
            .commands
            .push(line.clone());
        let upper = line.to_ascii_uppercase();

        if upper.starts_with("EHLO") {
            let mut lines = vec!["localhost".to_owned()];
            if options.tls == ServerTls::StartTls && options.advertise_starttls && !tls_active {
                lines.push("STARTTLS".to_owned());
            }
            if !options.auth_mechanisms.is_empty() {
                lines.push(format!("AUTH {}", options.auth_mechanisms.join(" ")));
            }
            send_multiline_reply(&mut stream, 250, &lines)?;
        } else if upper == "STARTTLS" {
            if options.tls == ServerTls::StartTls && options.advertise_starttls && !tls_active {
                send_reply(&mut stream, 220, "Ready to start TLS")?;
                stream = stream.into_tls(server_tls_config())?;
                tls_active = true;
                let mut state = captured.lock().expect("captured lock");
                state.used_tls = true;
                state.starttls_used = true;
            } else {
                send_reply(&mut stream, 502, "STARTTLS not available")?;
            }
        } else if upper.starts_with("AUTH PLAIN") {
            handle_auth_plain(&mut stream, &options, &line, &captured)?;
        } else if upper == "AUTH LOGIN" {
            handle_auth_login(&mut stream, &options, &captured)?;
        } else if upper.starts_with("MAIL FROM:") {
            let address = line
                .get("MAIL FROM:".len()..)
                .unwrap_or("")
                .trim()
                .to_owned();
            captured.lock().expect("captured lock").mail_from = Some(address);
            if let Some((code, text)) = options.mail_reject {
                let text = if options.reject_includes_password {
                    format!("{text} {}", options.expected_password.unwrap_or(""))
                } else {
                    text.to_owned()
                };
                send_reply(&mut stream, code, &text)?;
            } else {
                send_reply(&mut stream, 250, "OK")?;
            }
        } else if upper.starts_with("RCPT TO:") {
            let address = line.get("RCPT TO:".len()..).unwrap_or("").trim().to_owned();
            captured
                .lock()
                .expect("captured lock")
                .rcpt_to
                .push(address);
            if let Some((code, text)) = options.rcpt_reject {
                send_reply(&mut stream, code, text)?;
            } else {
                send_reply(&mut stream, 250, "OK")?;
            }
        } else if upper == "DATA" {
            if let Some((code, text)) = options.data_reject {
                send_reply(&mut stream, code, text)?;
            } else {
                send_reply(&mut stream, 354, "End data with <CR><LF>.<CR><LF>")?;
                let mut data = Vec::new();
                while let Some(line_bytes) = read_server_line(&mut stream)? {
                    if line_bytes == b"." {
                        break;
                    }
                    data.extend_from_slice(&line_bytes);
                    data.extend_from_slice(b"\r\n");
                }
                captured.lock().expect("captured lock").data = Some(data);
                if let Some((code, text)) = options.data_final_reject {
                    send_reply(&mut stream, code, text)?;
                } else {
                    send_reply(&mut stream, 250, "OK")?;
                }
            }
        } else if upper == "QUIT" {
            captured.lock().expect("captured lock").saw_quit = true;
            send_reply(&mut stream, 221, "Bye")?;
            break;
        } else {
            send_reply(&mut stream, 500, "Command not recognized")?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared test helpers
// ---------------------------------------------------------------------------

fn base_notify(port: u16) -> HubNotifyConfig {
    HubNotifyConfig {
        enabled: true,
        host: "127.0.0.1".to_owned(),
        port,
        sender: "hub@example.test".to_owned(),
        recipients: vec!["ops@example.test".to_owned()],
        ..HubNotifyConfig::default()
    }
}

fn plain_client(port: u16) -> SmtpClient {
    SmtpClient::from_config_with_password(&base_notify(port), None).expect("plain client")
}

fn assert_crlf_only(raw: &str) {
    let bytes = raw.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' {
            assert!(
                index > 0 && bytes[index - 1] == b'\r',
                "bare LF found at byte {index} in {raw:?}"
            );
        }
    }
}

fn assert_no_connection(listener: &TcpListener) {
    match listener.accept() {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Ok(_) => panic!("client connected when it should have failed closed"),
        Err(error) => panic!("unexpected accept error: {error}"),
    }
}

// ---------------------------------------------------------------------------
// Password resolution
// ---------------------------------------------------------------------------

#[test]
fn password_resolution_env_file_and_errors() {
    let mut notify = HubNotifyConfig::default();
    let mut seen_env = None;
    let password = resolve_password_with(
        &notify,
        |name| {
            seen_env = Some(name.to_owned());
            Some("env-secret".to_owned())
        },
        |_path| panic!("file must not be read when env password exists"),
    )
    .expect("env resolution");
    assert_eq!(seen_env.as_deref(), Some("HUB_SMTP_PASSWORD"));
    assert_eq!(password.as_deref(), Some("env-secret"));

    notify.password_env = Some("CUSTOM_HUB_PASSWORD".to_owned());
    let mut seen_env = None;
    let password = resolve_password_with(
        &notify,
        |name| {
            seen_env = Some(name.to_owned());
            None
        },
        |_path| panic!("no file configured"),
    )
    .expect("missing password");
    assert_eq!(seen_env.as_deref(), Some("CUSTOM_HUB_PASSWORD"));
    assert_eq!(password, None);

    let path = PathBuf::from("/run/glue/hub-smtp-secret");
    notify.password_file = Some(path.clone());
    let mut seen_path = None;
    let password = resolve_password_with(
        &notify,
        |_name| Some(String::new()),
        |requested| {
            seen_path = Some(requested.to_path_buf());
            Ok("file-secret\r\n".to_owned())
        },
    )
    .expect("file resolution");
    assert_eq!(seen_path.as_ref(), Some(&path));
    assert_eq!(password.as_deref(), Some("file-secret"));

    let empty_file =
        resolve_password_with(&notify, |_name| None, |_requested| Ok("\r\n".to_owned()))
            .expect("empty file");
    assert_eq!(empty_file, None);

    let error = resolve_password_with(
        &notify,
        |_name| None,
        |_requested| Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
    )
    .expect_err("unreadable file must fail");
    assert!(matches!(
        &error,
        NotifyError::PasswordFile { path: error_path, .. } if error_path == &path
    ));
    let rendered = error.to_string();
    assert!(rendered.contains(path.to_str().expect("utf8 path")));
    assert!(!rendered.contains("file-secret"));
}

#[test]
fn from_config_reads_password_file_and_missing_file_is_typed() {
    let options = ServerOptions {
        auth_mechanisms: vec!["PLAIN"],
        expected_username: Some("alice"),
        expected_password: Some("file-secret"),
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let directory = tempdir().expect("tempdir");
    let secret_path = directory.path().join("smtp-password");
    fs::write(&secret_path, "file-secret\r\n").expect("write secret");
    let mut notify = base_notify(server.port());
    notify.username = "alice".to_owned();
    notify.password_env = Some("GLUE_HUB_NOTIFY_TEST_UNSET_ENV".to_owned());
    notify.password_file = Some(secret_path);
    let client = SmtpClient::from_config(&notify).expect("from_config with file password");
    client
        .send_mail("auth subject", "auth body")
        .expect("send with file password");
    let captured = server.join();
    assert_eq!(captured.auth_user.as_deref(), Some("alice"));
    assert_eq!(captured.auth_password.as_deref(), Some("file-secret"));
    assert!(captured.mail_from.is_some());

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let mut missing = base_notify(listener.local_addr().expect("addr").port());
    missing.username = "alice".to_owned();
    missing.password_env = Some("GLUE_HUB_NOTIFY_TEST_UNSET_ENV".to_owned());
    missing.password_file = Some(PathBuf::from("/no/such/glue/smtp-secret"));
    let error = SmtpClient::from_config(&missing).expect_err("missing file must fail");
    assert!(matches!(error, NotifyError::PasswordFile { .. }));
    assert!(error.to_string().contains("/no/such/glue/smtp-secret"));
    assert_no_connection(&listener);
}

#[test]
fn missing_password_fails_closed_before_connect_and_empty_username_skips_auth() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let mut notify = base_notify(listener.local_addr().expect("addr").port());
    notify.username = "alice".to_owned();
    notify.password_env = Some("GLUE_HUB_NOTIFY_TEST_UNSET_ENV".to_owned());
    notify.password_file = None;

    let error = SmtpClient::from_config(&notify).expect_err("missing password");
    assert!(matches!(error, NotifyError::MissingPassword));
    assert_no_connection(&listener);

    let error = send_digest(&notify, "body", None).expect_err("send_digest missing password");
    assert!(matches!(error, NotifyError::MissingPassword));
    assert_no_connection(&listener);

    let error = SmtpClient::from_config_with_password(&notify, None)
        .expect_err("explicit missing password");
    assert!(matches!(error, NotifyError::MissingPassword));
    assert_no_connection(&listener);

    let mut no_username = notify;
    no_username.username.clear();
    no_username.password_file = Some(PathBuf::from("/no/such/glue/smtp-secret"));
    let client = SmtpClient::from_config(&no_username)
        .expect("username-free config must not require password file");
    assert!(!format!("{client:?}").contains("redacted-secret"));
    assert_no_connection(&listener);
}

// ---------------------------------------------------------------------------
// Plain SMTP delivery and message formatting
// ---------------------------------------------------------------------------

#[test]
fn plain_smtp_delivery_formats_headers_crlf_and_dot_stuffing() {
    let server = FakeSmtpServer::start(ServerOptions::default());
    let mut notify = base_notify(server.port());
    notify.recipients = vec![
        "first@example.test".to_owned(),
        "second@example.test".to_owned(),
    ];
    let client = SmtpClient::from_config_with_password(&notify, None).expect("client");
    let body = "line one\nline two\r\nline three\r.leading dot\n.\n.end";
    client
        .send_mail("digest subject", body)
        .expect("plain send");
    let captured = server.join();

    assert!(!captured.used_tls);
    assert!(captured.saw_quit);
    assert_eq!(captured.mail_from.as_deref(), Some("<hub@example.test>"));
    assert_eq!(
        captured.rcpt_to,
        vec!["<first@example.test>", "<second@example.test>"]
    );
    let raw = String::from_utf8(captured.data.expect("captured DATA")).expect("utf8 data");
    assert_crlf_only(&raw);
    let expected_headers = concat!(
        "From: hub@example.test\r\n",
        "To: first@example.test, second@example.test\r\n",
        "Subject: [3GPP Hub] digest subject\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "Content-Transfer-Encoding: 8bit\r\n",
        "\r\n"
    );
    assert!(
        raw.starts_with(expected_headers),
        "unexpected headers: {raw:?}"
    );
    let body_part = &raw[expected_headers.len()..];
    assert_eq!(
        body_part,
        "line one\r\nline two\r\nline three\r\n..leading dot\r\n..\r\n..end\r\n"
    );
}

#[test]
fn empty_subject_prefix_uses_subject_without_leading_space() {
    let server = FakeSmtpServer::start(ServerOptions::default());
    let mut notify = base_notify(server.port());
    notify.subject_prefix.clear();
    let client = SmtpClient::from_config_with_password(&notify, None).expect("client");
    client.send_mail("custom subject", "body").expect("send");
    let captured = server.join();
    let raw = String::from_utf8(captured.data.expect("data")).expect("utf8");
    assert!(raw.contains("\r\nSubject: custom subject\r\n"));
    assert!(!raw.contains("Subject:  custom subject"));
}

#[test]
fn send_digest_returns_false_without_connecting_when_disabled_or_empty() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("addr").port();

    let mut disabled = base_notify(port);
    disabled.enabled = false;
    assert!(!send_digest(&disabled, "body", None).expect("disabled digest"));
    assert_no_connection(&listener);

    let mut empty_recipients = base_notify(port);
    empty_recipients.recipients.clear();
    assert!(
        !send_digest(&empty_recipients, "body", Some("subject")).expect("empty recipients digest")
    );
    assert_no_connection(&listener);

    let disabled_but_bad_config = {
        let mut config = base_notify(port);
        config.enabled = false;
        config.host.clear();
        config.username = "alice".to_owned();
        config
    };
    assert!(!send_digest(&disabled_but_bad_config, "body", None)
        .expect("disabled config bypasses validation"));
    assert_no_connection(&listener);
}

#[test]
fn send_digest_uses_default_and_custom_subjects() {
    let server = FakeSmtpServer::start(ServerOptions::default());
    let notify = base_notify(server.port());
    assert!(send_digest(&notify, "daily body", None).expect("default subject digest"));
    let captured = server.join();
    let raw = String::from_utf8(captured.data.expect("data")).expect("utf8");
    assert!(raw.contains("\r\nSubject: [3GPP Hub] daily update\r\n"));
    assert!(raw.ends_with("\r\n\r\ndaily body\r\n"));
    assert!(captured.saw_quit);

    let server = FakeSmtpServer::start(ServerOptions::default());
    let notify = base_notify(server.port());
    assert!(send_digest(&notify, "body", Some("new documents")).expect("custom subject digest"));
    let captured = server.join();
    let raw = String::from_utf8(captured.data.expect("data")).expect("utf8");
    assert!(raw.contains("\r\nSubject: [3GPP Hub] new documents\r\n"));
}

// ---------------------------------------------------------------------------
// SMTP AUTH
// ---------------------------------------------------------------------------

#[test]
fn auth_plain_succeeds_on_advertising_plain_server() {
    let options = ServerOptions {
        auth_mechanisms: vec!["PLAIN"],
        expected_username: Some("alice"),
        expected_password: Some("s3cret-password"),
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let mut notify = base_notify(server.port());
    notify.username = "alice".to_owned();
    let client = SmtpClient::from_config_with_password(&notify, Some("s3cret-password".to_owned()))
        .expect("auth client");
    let debug = format!("{client:?}");
    assert!(!debug.contains("s3cret-password"));
    assert!(!debug.contains("alice"));
    client
        .send_mail("auth subject", "auth body")
        .expect("auth send");
    let captured = server.join();
    assert_eq!(captured.auth_mechanism.as_deref(), Some("PLAIN"));
    assert_eq!(captured.auth_user.as_deref(), Some("alice"));
    assert_eq!(captured.auth_password.as_deref(), Some("s3cret-password"));
    assert_eq!(captured.rcpt_to, vec!["<ops@example.test>"]);
    assert!(captured.saw_quit);
}

#[test]
fn auth_failures_are_typed_and_never_echo_password() {
    let options = ServerOptions {
        auth_mechanisms: vec!["PLAIN"],
        expected_username: Some("alice"),
        expected_password: Some("right-password"),
        echo_auth_failure: true,
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let mut notify = base_notify(server.port());
    notify.username = "alice".to_owned();
    let client = SmtpClient::from_config_with_password(&notify, Some("wrong-secret-pw".to_owned()))
        .expect("client");
    let error = client
        .send_mail("subject", "body")
        .expect_err("wrong password must fail");
    assert!(matches!(
        error,
        NotifyError::AuthFailed {
            mechanism: "PLAIN",
            code: 535
        }
    ));
    let rendered = error.to_string();
    assert!(!rendered.contains("wrong-secret-pw"));
    assert!(!format!("{error:?}").contains("wrong-secret-pw"));
    let captured = server.join();
    assert_eq!(captured.auth_attempts, 1);
    assert!(captured.mail_from.is_none());
    assert!(captured.data.is_none());
}

#[test]
fn auth_login_fallback_succeeds() {
    let options = ServerOptions {
        auth_mechanisms: vec!["LOGIN"],
        expected_username: Some("bob"),
        expected_password: Some("login-secret"),
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let mut notify = base_notify(server.port());
    notify.username = "bob".to_owned();
    let client = SmtpClient::from_config_with_password(&notify, Some("login-secret".to_owned()))
        .expect("login client");
    client
        .send_mail("login subject", "login body")
        .expect("login send");
    let captured = server.join();
    assert_eq!(captured.auth_mechanism.as_deref(), Some("LOGIN"));
    assert_eq!(captured.auth_user.as_deref(), Some("bob"));
    assert_eq!(captured.auth_password.as_deref(), Some("login-secret"));
    assert!(captured.mail_from.is_some());
    assert!(captured.data.is_some());
}

#[test]
fn username_with_no_auth_capability_is_typed_error() {
    let server = FakeSmtpServer::start(ServerOptions::default());
    let mut notify = base_notify(server.port());
    notify.username = "alice".to_owned();
    let client =
        SmtpClient::from_config_with_password(&notify, Some("secret".to_owned())).expect("client");
    let error = client
        .send_mail("subject", "body")
        .expect_err("no AUTH capability");
    assert!(matches!(error, NotifyError::AuthUnavailable));
    assert!(!error.to_string().contains("secret"));
    let captured = server.join();
    assert_eq!(captured.auth_attempts, 0);
    assert!(!captured
        .commands
        .iter()
        .any(|command| command.to_ascii_uppercase().starts_with("AUTH")));
    assert!(captured.mail_from.is_none());
}

// ---------------------------------------------------------------------------
// TLS (STARTTLS + implicit TLS)
// ---------------------------------------------------------------------------

#[test]
fn starttls_delivery_upgrades_and_sends_over_tls() {
    let options = ServerOptions {
        tls: ServerTls::StartTls,
        advertise_starttls: true,
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let mut notify = base_notify(server.port());
    notify.starttls = true;
    let client = SmtpClient::from_config_with_password(&notify, None)
        .expect("starttls client")
        .with_extra_root_der(read_fixture("ca.cert.der"))
        .with_timeout(Duration::from_secs(2));
    client
        .send_mail("starttls subject", "starttls body")
        .expect("starttls send");
    let captured = server.join();
    assert!(captured.used_tls);
    assert!(captured.starttls_used);
    assert_eq!(captured.mail_from.as_deref(), Some("<hub@example.test>"));
    let raw = String::from_utf8(captured.data.expect("data")).expect("utf8");
    assert!(raw.contains("\r\nSubject: [3GPP Hub] starttls subject\r\n"));
    assert!(raw.ends_with("\r\n\r\nstarttls body\r\n"));
}

#[test]
fn implicit_tls_delivery_connects_with_tls() {
    let options = ServerOptions {
        tls: ServerTls::Implicit,
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let mut notify = base_notify(server.port());
    notify.ssl = true;
    let client = SmtpClient::from_config_with_password(&notify, None)
        .expect("ssl client")
        .with_extra_root_der(read_fixture("ca.cert.der"))
        .with_timeout(Duration::from_secs(2));
    client
        .send_mail("ssl subject", "ssl body")
        .expect("implicit tls send");
    let captured = server.join();
    assert!(captured.used_tls);
    assert!(!captured.starttls_used);
    assert!(captured.saw_quit);
    let raw = String::from_utf8(captured.data.expect("data")).expect("utf8");
    assert!(raw.contains("\r\nSubject: [3GPP Hub] ssl subject\r\n"));
    assert!(raw.ends_with("\r\n\r\nssl body\r\n"));
}

#[test]
fn starttls_wrong_trust_root_fails_typed_without_plaintext_fallback() {
    let options = ServerOptions {
        tls: ServerTls::StartTls,
        advertise_starttls: true,
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let mut notify = base_notify(server.port());
    notify.starttls = true;
    let client = SmtpClient::from_config_with_password(&notify, None)
        .expect("starttls client")
        .with_timeout(Duration::from_secs(2));
    let error = client
        .send_mail("subject", "body")
        .expect_err("untrusted CA must fail");
    assert!(matches!(error, NotifyError::Tls { .. }), "got {error:?}");
    let captured = server.join();
    assert!(captured.mail_from.is_none());
    assert!(captured.data.is_none());
    assert!(!captured
        .commands
        .iter()
        .any(|command| command.to_ascii_uppercase().starts_with("MAIL")));
}

#[test]
fn implicit_tls_wrong_trust_root_fails_typed_without_fallback() {
    let options = ServerOptions {
        tls: ServerTls::Implicit,
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let mut notify = base_notify(server.port());
    notify.ssl = true;
    let client = SmtpClient::from_config_with_password(&notify, None)
        .expect("ssl client")
        .with_timeout(Duration::from_secs(2));
    let error = client
        .send_mail("subject", "body")
        .expect_err("untrusted CA must fail");
    assert!(matches!(error, NotifyError::Tls { .. }), "got {error:?}");
    let captured = server.join();
    assert!(captured.mail_from.is_none());
    assert!(captured.data.is_none());
    assert!(!captured
        .commands
        .iter()
        .any(|command| command.to_ascii_uppercase().starts_with("MAIL")));
}

#[test]
fn implicit_tls_against_plaintext_server_fails_typed() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let port = listener.local_addr().expect("addr").port();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            let _ = stream.shutdown(Shutdown::Both);
        }
    });
    let mut notify = base_notify(port);
    notify.ssl = true;
    let client = SmtpClient::from_config_with_password(&notify, None)
        .expect("ssl client")
        .with_timeout(Duration::from_millis(500));
    let error = client
        .send_mail("subject", "body")
        .expect_err("plaintext rejection must fail TLS");
    assert!(matches!(error, NotifyError::Tls { .. }), "got {error:?}");
    handle.join().expect("plaintext reject server");
}

// ---------------------------------------------------------------------------
// SMTP negative replies, sanitization, timeouts
// ---------------------------------------------------------------------------

#[test]
fn negative_replies_are_typed_status_errors() {
    let cases = [
        (
            ServerOptions {
                greeting: Some((554, "Service unavailable")),
                ..ServerOptions::default()
            },
            "greeting",
            554,
            "Service unavailable",
        ),
        (
            ServerOptions {
                mail_reject: Some((550, "sender rejected")),
                ..ServerOptions::default()
            },
            "MAIL FROM",
            550,
            "sender rejected",
        ),
        (
            ServerOptions {
                rcpt_reject: Some((550, "recipient rejected")),
                ..ServerOptions::default()
            },
            "RCPT TO",
            550,
            "recipient rejected",
        ),
        (
            ServerOptions {
                data_reject: Some((554, "data refused")),
                ..ServerOptions::default()
            },
            "DATA",
            554,
            "data refused",
        ),
        (
            ServerOptions {
                data_final_reject: Some((552, "message too big")),
                ..ServerOptions::default()
            },
            "DATA body",
            552,
            "message too big",
        ),
    ];
    for (options, expected_stage, expected_code, expected_reply) in cases {
        let server = FakeSmtpServer::start(options);
        let client = plain_client(server.port());
        let error = client
            .send_mail("subject", "SECRET BODY NOT IN ERROR")
            .expect_err("negative reply must fail");
        match &error {
            NotifyError::Status { stage, code, reply } => {
                assert_eq!(*stage, expected_stage);
                assert_eq!(*code, expected_code);
                assert_eq!(reply, expected_reply);
            }
            other => panic!("expected Status, got {other:?}"),
        }
        assert!(!error.to_string().contains("SECRET BODY NOT IN ERROR"));
        let captured = server.join();
        if expected_stage == "greeting" {
            assert!(captured.mail_from.is_none());
        }
        if expected_stage == "DATA" || expected_stage == "DATA body" {
            assert_eq!(
                captured
                    .commands
                    .iter()
                    .filter(|command| command == &"RCPT TO:<ops@example.test>")
                    .count(),
                1
            );
        }
    }
}

const LONG_GREETING_REPLY: &str = concat!(
    "Service\x07unavailable ",
    "aaaaaaaaaa bbbbbbbbbb cccccccccc dddddddddd eeeeeeeeee ",
    "ffffffffff gggggggggg hhhhhhhhhh iiiiiiiiii jjjjjjjjjj ",
    "kkkkkkkkkk llllllllll mmmmmmmmmm nnnnnnnnnn oooooooooo ",
    "pppppppppp qqqqqqqqqq rrrrrrrrrr ssssssssss tttttttttt ",
    "TAILMARKER"
);

#[test]
fn long_control_character_replies_are_sanitized_and_bounded() {
    let options = ServerOptions {
        greeting: Some((554, LONG_GREETING_REPLY)),
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let client = plain_client(server.port());
    let error = client
        .send_mail("subject", "body")
        .expect_err("greeting rejection");
    let NotifyError::Status { reply, .. } = &error else {
        panic!("expected Status, got {error:?}");
    };
    assert!(reply.chars().count() <= 200);
    assert_eq!(reply.chars().count(), 200);
    assert!(reply.starts_with("Service unavailable aaaa"));
    assert!(reply.ends_with("..."));
    assert!(!reply.contains('\x07'));
    assert!(!reply.contains("TAILMARKER"));
    let rendered = error.to_string();
    assert!(!rendered.contains('\x07'));
    assert!(!rendered.contains("TAILMARKER"));
    let _ = server.join();
}

#[test]
fn status_replies_redact_configured_password() {
    let options = ServerOptions {
        auth_mechanisms: vec!["PLAIN"],
        expected_username: Some("alice"),
        expected_password: Some("right-secret-pass"),
        mail_reject: Some((550, "sender rejected")),
        reject_includes_password: true,
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let mut notify = base_notify(server.port());
    notify.username = "alice".to_owned();
    let client =
        SmtpClient::from_config_with_password(&notify, Some("right-secret-pass".to_owned()))
            .expect("client");
    let error = client
        .send_mail("subject", "body")
        .expect_err("MAIL rejection");
    let NotifyError::Status { reply, .. } = &error else {
        panic!("expected Status, got {error:?}");
    };
    assert!(reply.contains("sender rejected"));
    assert!(reply.contains("[redacted]"));
    assert!(!reply.contains("right-secret-pass"));
    assert!(!error.to_string().contains("right-secret-pass"));
    let _ = server.join();
}

#[test]
fn greeting_timeout_is_bounded_and_typed() {
    let options = ServerOptions {
        hang_before_greeting: Some(Duration::from_millis(200)),
        ..ServerOptions::default()
    };
    let server = FakeSmtpServer::start(options);
    let client = plain_client(server.port()).with_timeout(Duration::from_millis(50));
    let started = Instant::now();
    let error = client
        .send_mail("subject", "body")
        .expect_err("greeting timeout");
    let elapsed = started.elapsed();
    assert!(
        matches!(
            error,
            NotifyError::Timeout {
                stage: "greeting",
                timeout_ms: 50
            }
        ),
        "got {error:?}"
    );
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    let _ = server.join();
}

#[test]
fn connection_refused_is_typed_and_bounded() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let client = plain_client(port).with_timeout(Duration::from_millis(250));
    let started = Instant::now();
    let error = client
        .send_mail("subject", "body")
        .expect_err("connection refused");
    assert!(
        matches!(error, NotifyError::Connect { .. }),
        "got {error:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

// ---------------------------------------------------------------------------
// Header injection and config validation
// ---------------------------------------------------------------------------

#[test]
fn header_injection_and_invalid_config_are_rejected_before_connect() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("addr").port();

    let mut sender_injection = base_notify(port);
    sender_injection.sender = "hub@example.test\r\nBcc: evil@example.test".to_owned();
    let error = SmtpClient::from_config_with_password(&sender_injection, None)
        .expect_err("sender injection");
    assert!(matches!(
        error,
        NotifyError::InvalidHeader { field: "From", .. }
    ));
    assert_no_connection(&listener);

    let mut recipient_injection = base_notify(port);
    recipient_injection.recipients = vec!["ops@example.test\nX-Evil: 1".to_owned()];
    let error = SmtpClient::from_config_with_password(&recipient_injection, None)
        .expect_err("recipient injection");
    assert!(matches!(
        error,
        NotifyError::InvalidHeader { field: "To", .. }
    ));
    assert_no_connection(&listener);

    let mut prefix_injection = base_notify(port);
    prefix_injection.subject_prefix = "[Hub]\r\nX-Evil: 1".to_owned();
    let error = SmtpClient::from_config_with_password(&prefix_injection, None)
        .expect_err("prefix injection");
    assert!(matches!(
        error,
        NotifyError::InvalidHeader {
            field: "Subject",
            ..
        }
    ));
    assert_no_connection(&listener);

    let client = plain_client(port);
    for subject in [
        "ok\r\nBcc: evil@example.test",
        "ok\nBcc: x",
        "ok\0bad",
        "ok\x1b",
    ] {
        let error = client
            .send_mail(subject, "body")
            .expect_err("subject injection");
        assert!(matches!(
            error,
            NotifyError::InvalidHeader {
                field: "Subject",
                ..
            }
        ));
        assert_no_connection(&listener);
    }

    let mut empty_host = base_notify(port);
    empty_host.host.clear();
    assert!(matches!(
        SmtpClient::from_config_with_password(&empty_host, None),
        Err(NotifyError::Config(_))
    ));
    assert_no_connection(&listener);

    let mut zero_port = base_notify(port);
    zero_port.port = 0;
    assert!(matches!(
        SmtpClient::from_config_with_password(&zero_port, None),
        Err(NotifyError::Config(_))
    ));
    assert_no_connection(&listener);

    let mut both_tls = base_notify(port);
    both_tls.starttls = true;
    both_tls.ssl = true;
    assert!(matches!(
        SmtpClient::from_config_with_password(&both_tls, None),
        Err(NotifyError::Config(_))
    ));
    assert_no_connection(&listener);

    let no_recipients = {
        let mut config = base_notify(port);
        config.recipients.clear();
        SmtpClient::from_config_with_password(&config, None).expect("construct allows empty")
    };
    assert!(matches!(
        no_recipients.send_mail("subject", "body"),
        Err(NotifyError::Config(_))
    ));
    assert_no_connection(&listener);
}

// ---------------------------------------------------------------------------
// Spec normalization, payload subject extraction, watchlist matching
// ---------------------------------------------------------------------------

#[test]
fn normalize_spec_matches_legacy_cases_and_paths() {
    assert_eq!(normalize_spec("33.128"), "33.128");
    assert_eq!(normalize_spec("33128"), "33.128");
    assert_eq!(normalize_spec("33511"), "33.511");
    assert_eq!(normalize_spec("33511-k00"), "33.511");
    assert_eq!(normalize_spec("33128-g30.pdf"), "33.128");
    assert_eq!(normalize_spec("TS 33.128"), "33.128");
    assert_eq!(normalize_spec(""), "");

    assert_eq!(normalize_spec(" /archive/33128-g30.PDF "), "33.128");
    assert_eq!(normalize_spec("C:\\specs\\33511-k00.DocX"), "33.511");
    assert_eq!(normalize_spec("33128-g30.doc"), "33.128");
    assert_eq!(normalize_spec("abc.pdf"), "abc");
    assert_eq!(normalize_spec("33128g30"), "33128g30");
    assert_eq!(normalize_spec("  "), "");
}

#[test]
fn event_subject_from_payload_uses_legacy_priority() {
    assert_eq!(
        event_subject_from_payload(&json!({
            "subject": "33511-k00",
            "document": "33128"
        })),
        Some("33.511".to_owned())
    );
    assert_eq!(
        event_subject_from_payload(&json!({
            "subject": " ",
            "document": "33128"
        })),
        Some("33.128".to_owned())
    );
    assert_eq!(
        event_subject_from_payload(&json!({"doc_id": "33511"})),
        Some("33.511".to_owned())
    );
    assert_eq!(
        event_subject_from_payload(&json!({"doc_number": "TS 33.128"})),
        Some("33.128".to_owned())
    );
    assert_eq!(
        event_subject_from_payload(&json!({"filename": "/x/33128-g30.pdf"})),
        Some("33.128".to_owned())
    );
    assert_eq!(
        event_subject_from_payload(&json!({"path": "C:\\x\\33511-k00.docx"})),
        Some("33.511".to_owned())
    );
    assert_eq!(
        event_subject_from_payload(&json!({
            "subject": 123,
            "filename": "33511"
        })),
        Some("33.511".to_owned())
    );
    assert_eq!(event_subject_from_payload(&json!({})), None);
    assert_eq!(event_subject_from_payload(&json!({"subject": " "})), None);
    assert_eq!(event_subject_from_payload(&json!([])), None);
    assert_eq!(
        event_subject_from_payload(&json!({"unrelated": "33.128"})),
        None
    );
}

fn watch_event(kind: &str, severity: Severity, subject: &str) -> WatchEvent {
    let event = WatchEvent::new(kind, severity);
    if subject.is_empty() {
        event
    } else {
        event.with_subject(subject)
    }
}

#[test]
fn watchlist_matching_matches_legacy_semantics() {
    let empty = HubWatchlist::default();
    assert!(matches_watchlist(
        &empty,
        &watch_event("scas.new_document", Severity::Info, "33.511")
    ));
    assert!(matches_watchlist(
        &empty,
        &watch_event("job.failed", Severity::Error, "")
    ));
    assert!(matches_watchlist(
        &empty,
        &watch_event("spec.new_pdf", Severity::Info, "33.128")
    ));

    let kinds_only = HubWatchlist {
        kinds: vec!["job.failed".to_owned()],
        ..HubWatchlist::default()
    };
    assert!(matches_watchlist(
        &kinds_only,
        &watch_event("job.failed", Severity::Error, "")
    ));
    assert!(!matches_watchlist(
        &kinds_only,
        &watch_event("scas.new_document", Severity::Info, "33.511")
    ));
    assert!(!matches_watchlist(
        &kinds_only,
        &watch_event("job.recovered", Severity::Info, "")
    ));
    // Kinds are checked before the error bypass.
    assert!(!matches_watchlist(
        &kinds_only,
        &watch_event("job.recovered", Severity::Error, "")
    ));

    let scas_only = HubWatchlist {
        scas: vec!["33511".to_owned()],
        ..HubWatchlist::default()
    };
    assert!(matches_watchlist(
        &scas_only,
        &watch_event("scas.new_document", Severity::Info, "33.511")
    ));
    assert!(!matches_watchlist(
        &scas_only,
        &watch_event("scas.new_document", Severity::Info, "33.128")
    ));
    assert!(!matches_watchlist(
        &scas_only,
        &watch_event("spec.new_pdf", Severity::Info, "33.128")
    ));
    assert!(!matches_watchlist(
        &scas_only,
        &watch_event("spec.new_pdf", Severity::Info, "33.511")
    ));

    let specs_only = HubWatchlist {
        specs: vec!["33128".to_owned()],
        ..HubWatchlist::default()
    };
    assert!(matches_watchlist(
        &specs_only,
        &watch_event("spec.new_pdf", Severity::Info, "33.128")
    ));
    assert!(matches_watchlist(
        &specs_only,
        &watch_event("spec.removed_pdf", Severity::Warning, "33.128")
    ));
    assert!(!matches_watchlist(
        &specs_only,
        &watch_event("spec.new_pdf", Severity::Info, "33.129")
    ));
    assert!(!matches_watchlist(
        &specs_only,
        &watch_event("scas.new_document", Severity::Info, "33.128")
    ));

    let both = HubWatchlist {
        specs: vec!["33.128".to_owned()],
        scas: vec!["33.511".to_owned()],
        ..HubWatchlist::default()
    };
    assert!(matches_watchlist(
        &both,
        &watch_event("job.failed", Severity::Error, "33.999")
    ));
    assert!(matches_watchlist(
        &both,
        &watch_event("job.failed", Severity::Error, "")
    ));
    assert!(!matches_watchlist(
        &both,
        &watch_event("job.recovered", Severity::Info, "33.999")
    ));
    assert!(matches_watchlist(
        &both,
        &watch_event("job.recovered", Severity::Info, "")
    ));
    assert!(matches_watchlist(
        &both,
        &watch_event("spec.catalog_updated", Severity::Info, "")
    ));
    assert!(matches_watchlist(
        &both,
        &watch_event("custom.event", Severity::Info, "33.128")
    ));
    assert!(matches_watchlist(
        &both,
        &watch_event("custom.event", Severity::Info, "33.511")
    ));
    assert!(!matches_watchlist(
        &both,
        &watch_event("custom.event", Severity::Info, "33.129")
    ));

    let both_with_kinds = HubWatchlist {
        specs: vec!["33.128".to_owned()],
        scas: vec!["33.511".to_owned()],
        kinds: vec!["job.failed".to_owned()],
    };
    assert!(!matches_watchlist(
        &both_with_kinds,
        &watch_event("job.recovered", Severity::Info, "")
    ));
    assert!(SCAS_KINDS.contains(&"scas.new_document"));
    assert!(SCAS_KINDS.contains(&"scas.divergence"));
    assert!(SCAS_KINDS.contains(&"scas.divergence_cleared"));
    assert!(SPEC_KINDS.contains(&"spec.new_pdf"));
    assert!(SPEC_KINDS.contains(&"spec.removed_pdf"));
    assert!(SPEC_KINDS.contains(&"spec.docx_fallback"));
    assert!(SPEC_KINDS.contains(&"spec.docx_fallback_cleared"));
    assert!(SPEC_KINDS.contains(&"spec.catalog_updated"));
}

// ---------------------------------------------------------------------------
// Digest formatting, subjects and events
// ---------------------------------------------------------------------------

#[test]
fn digest_formatting_and_error_summary_match_legacy() {
    let body = format_digest(&[DigestResult {
        name: "scas_update".to_owned(),
        status: "failed".to_owned(),
        duration_s: Some(12.3),
        error: Some(
            "etsi_ingest.py exited with 1:\n\
             Traceback (most recent call last):\n\
             \x20\x20File \"etsi_ingest.py\", line 92, in fetch_bytes\n\
             TimeoutError: The read operation timed out"
                .to_owned(),
        ),
        new_documents: Vec::new(),
        divergence: None,
    }]);
    assert!(body.contains("scas_update: failed (12.3s)"));
    assert!(body.contains(
        "error: etsi_ingest.py exited with 1: TimeoutError: The read operation timed out"
    ));
    assert!(!body.contains("Traceback"));

    let single = format_digest(&[DigestResult {
        name: "boom".to_owned(),
        status: "failed".to_owned(),
        duration_s: None,
        error: Some("python3 exited with 4:".to_owned()),
        new_documents: Vec::new(),
        divergence: None,
    }]);
    assert_eq!(single, "boom: failed\n  error: python3 exited with 4:");

    assert_eq!(format_digest(&[]), "No scheduled jobs ran.");

    let rich = format_digest(&[DigestResult {
        name: "sync".to_owned(),
        status: "ok".to_owned(),
        duration_s: Some(12.0),
        error: None,
        new_documents: vec!["33511-k00".to_owned(), "33128-g30".to_owned()],
        divergence: Some(DigestDivergence {
            canonical: json!({"version": "a"}),
            viewer: json!(2),
            differ: true,
        }),
    }]);
    assert_eq!(
        rich,
        "sync: ok (12s)\n\
         \x20\x20new document versions: 33511-k00, 33128-g30\n\
         \x20\x20divergence: canonical {\"version\":\"a\"} vs viewer 2"
    );

    let not_differing = format_digest(&[DigestResult {
        name: "sync".to_owned(),
        status: "ok".to_owned(),
        divergence: Some(DigestDivergence {
            canonical: json!(1),
            viewer: json!(1),
            differ: false,
        }),
        ..DigestResult::new("ignored", "ignored")
    }]);
    assert_eq!(not_differing, "sync: ok");

    assert_eq!(error_summary(""), "");
    assert_eq!(error_summary("  \n \n "), "");
    assert_eq!(error_summary("first\n\n last \n"), "first last");
    assert_eq!(error_summary("same\nsame"), "same");
    let long = format!("{}\n{}", "a".repeat(200), "b".repeat(200));
    let summarized = error_summary(&long);
    assert_eq!(summarized.chars().count(), 300);
    assert!(summarized.starts_with(&"a".repeat(200)));
    assert!(summarized.ends_with("..."));
}

#[test]
fn digest_error_summary_truncates_at_300_chars() {
    let single = "x".repeat(301);
    let summary = error_summary(&single);
    assert_eq!(summary.chars().count(), 300);
    assert_eq!(summary, format!("{}...", "x".repeat(297)));
}

#[test]
fn digest_result_serialization_skips_none_and_defaults_collections() {
    let mut result = DigestResult::new("job", "ok");
    let value = serde_json::to_value(&result).expect("serialize");
    assert_eq!(
        value,
        json!({"name": "job", "status": "ok", "new_documents": []})
    );
    result.duration_s = Some(1.5);
    let roundtrip: DigestResult =
        serde_json::from_value(serde_json::to_value(&result).expect("serialize"))
            .expect("deserialize");
    assert_eq!(roundtrip, result);
    let minimal: DigestResult =
        serde_json::from_value(json!({"name": "j", "status": "ok"})).expect("minimal");
    assert_eq!(minimal.new_documents, Vec::<String>::new());
    assert_eq!(minimal.duration_s, None);
}

#[test]
fn digest_subject_matches_legacy_ordering_and_watchlist() {
    let empty = HubWatchlist::default();
    let no_events: Vec<WatchEvent> = Vec::new();
    assert_eq!(digest_subject(&empty, &no_events, false, false), None);
    assert_eq!(
        digest_subject(&empty, &no_events, true, false).as_deref(),
        Some("new documents")
    );
    assert_eq!(
        digest_subject(&empty, &no_events, false, true).as_deref(),
        Some("daily run failed")
    );
    assert_eq!(
        digest_subject(&empty, &no_events, true, true).as_deref(),
        Some("new documents")
    );

    let filtered = HubWatchlist {
        specs: vec!["33.128".to_owned()],
        ..HubWatchlist::default()
    };
    let unwatched = vec![watch_event("spec.new_pdf", Severity::Info, "33.129")];
    assert_eq!(digest_subject(&filtered, &unwatched, true, true), None);

    let watched_new = vec![watch_event("spec.new_pdf", Severity::Info, "33.128")];
    assert_eq!(
        digest_subject(&filtered, &watched_new, false, false).as_deref(),
        Some("new documents")
    );

    let failure_only = vec![watch_event("job.failed", Severity::Error, "")];
    assert_eq!(
        digest_subject(&filtered, &failure_only, false, false).as_deref(),
        Some("daily run failed")
    );
    // Non-watchlist failures still notify when `changed` is false.
    assert_eq!(
        digest_subject(&empty, &failure_only, false, true).as_deref(),
        Some("daily run failed")
    );

    let watched_other = vec![
        watch_event("spec.new_pdf", Severity::Info, "33.128"),
        watch_event("spec.removed_pdf", Severity::Warning, "33.128"),
    ];
    assert_eq!(
        digest_subject(&filtered, &watched_other, false, false).as_deref(),
        Some("new documents")
    );
    let other_only = vec![watch_event("spec.removed_pdf", Severity::Warning, "33.128")];
    assert_eq!(
        digest_subject(&filtered, &other_only, false, false).as_deref(),
        Some("changes")
    );

    // Watched new documents beat failure subject per legacy order.
    let new_and_failed = vec![
        watch_event("job.failed", Severity::Error, ""),
        watch_event("spec.new_pdf", Severity::Info, "33.128"),
    ];
    assert_eq!(
        digest_subject(&filtered, &new_and_failed, false, true).as_deref(),
        Some("new documents")
    );

    let kinds_only = HubWatchlist {
        kinds: vec!["spec.catalog_updated".to_owned()],
        ..HubWatchlist::default()
    };
    let catalog = vec![watch_event("spec.catalog_updated", Severity::Info, "")];
    assert_eq!(
        digest_subject(&kinds_only, &catalog, false, false).as_deref(),
        Some("changes")
    );
    let excluded_failure = vec![watch_event("job.failed", Severity::Error, "")];
    assert_eq!(
        digest_subject(&kinds_only, &excluded_failure, false, true),
        None
    );
    assert_eq!(digest_subject(&filtered, &no_events, true, true), None);
    assert!(NEW_DOCUMENT_KINDS.contains(&"scas.new_document"));
    assert!(NEW_DOCUMENT_KINDS.contains(&"spec.new_pdf"));
}

#[test]
fn format_events_matches_legacy_rendering() {
    let events = vec![
        DigestEvent {
            created_at: "2026-12-23T10:00:00Z".to_owned(),
            severity: Severity::Info,
            title: "New SCAS document 33511-k00".to_owned(),
            detail: "  detail line  ".to_owned(),
            ..DigestEvent::default()
        },
        DigestEvent {
            created_at: "2026-12-23T10:01:00Z".to_owned(),
            severity: Severity::Warning,
            kind: "spec.catalog_updated".to_owned(),
            ..DigestEvent::default()
        },
    ];
    let rendered = format_events(&events);
    assert_eq!(
        rendered,
        "- 2026-12-23T10:00:00Z [info] New SCAS document 33511-k00\n\
         \x20\x20detail line\n\
         - 2026-12-23T10:01:00Z [warning] spec.catalog_updated"
    );
    assert!(rendered.contains("[info]"));
    assert!(rendered.contains("New SCAS document 33511-k00"));
    assert_eq!(format_events(&[]), "No changes.");
    let fallback = format_events(&[DigestEvent::default()]);
    assert_eq!(fallback, "-  [info] event");
}
