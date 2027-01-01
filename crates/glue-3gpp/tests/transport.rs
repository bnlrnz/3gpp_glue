mod support;

use std::fs::{self, OpenOptions};
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use glue_3gpp::{
    sha256_hex_bytes, sha256_hex_file, DownloadOptions, DownloadStatus, NativeTransport,
    RemoteMetadata, RemoteTransport, RetryPolicy, SkipReason, TransportConfig, TransportEndpoint,
    TransportError,
};
use tempfile::tempdir;

use support::fake_ftp::{FakeFtpConfig, FakeFtpServer};
use support::fake_http::{FakeHttpResponse, FakeHttpServer};

const HELLO_SHA: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
const ARCHIVE_FILE: &str = "/Specs/archive/33_series/33117-k20.zip";

fn test_retry(max_attempts: u32) -> RetryPolicy {
    RetryPolicy {
        max_attempts,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
        multiplier: 2.0,
    }
}

fn ftp_config(port: u16) -> TransportConfig {
    let mut config = TransportConfig::new(TransportEndpoint::Ftp {
        host: "127.0.0.1".to_string(),
        port,
        tls: false,
    });
    config.timeout = Duration::from_secs(2);
    config.retry = test_retry(3);
    config
}

fn http_config(base_url: &str) -> TransportConfig {
    let mut config = TransportConfig::new(TransportEndpoint::Http {
        base_url: base_url.to_string(),
    });
    config.timeout = Duration::from_secs(2);
    config.retry = test_retry(3);
    config
}

fn mtime_dt(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&Utc)
}

fn mdtm(dt: DateTime<Utc>) -> String {
    dt.format("%Y%m%d%H%M%S").to_string()
}

fn http_date(dt: DateTime<Utc>) -> String {
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn set_mtime(path: &Path, dt: DateTime<Utc>) {
    let seconds = u64::try_from(dt.timestamp()).expect("positive test timestamp");
    let system_time = UNIX_EPOCH + Duration::from_secs(seconds);
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open file to set mtime");
    file.set_modified(system_time).expect("set file mtime");
}

fn has_glue_temp(dir: &Path) -> bool {
    fs::read_dir(dir).expect("read dir").any(|entry| {
        entry
            .expect("dir entry")
            .file_name()
            .to_string_lossy()
            .starts_with(".glue-part-")
    })
}

fn basic_ftp_config(mtime: &str) -> FakeFtpConfig {
    let mut config = FakeFtpConfig::default();
    config
        .files
        .insert(ARCHIVE_FILE.to_string(), b"hello".to_vec());
    config.dirs.insert(
        "/Specs/archive/33_series".to_string(),
        vec!["33117-k20.zip".to_string(), "README.txt".to_string()],
    );
    config
        .mtimes
        .insert(ARCHIVE_FILE.to_string(), mtime.to_string());
    config
}

#[test]
fn transport_types_are_send_sync_and_object_safe() {
    fn assert_send_sync<T: Send + Sync + ?Sized>() {}
    assert_send_sync::<NativeTransport>();
    assert_send_sync::<Box<dyn RemoteTransport>>();
    let _constructor: fn(TransportEndpoint) -> Result<NativeTransport, TransportError> =
        NativeTransport::for_endpoint;
}

#[test]
fn config_validation_and_invalid_arguments_do_not_touch_network() {
    assert!(matches!(
        NativeTransport::new(TransportConfig::new(TransportEndpoint::Http {
            base_url: "ftp://example.test".to_string()
        })),
        Err(TransportError::Config(_))
    ));
    assert!(matches!(
        NativeTransport::new(TransportConfig::new(TransportEndpoint::Ftp {
            host: String::new(),
            port: 21,
            tls: false
        })),
        Err(TransportError::Config(_))
    ));
    assert!(matches!(
        NativeTransport::new(TransportConfig::new(TransportEndpoint::Ftp {
            host: "127.0.0.1".to_string(),
            port: 0,
            tls: false
        })),
        Err(TransportError::Config(_))
    ));

    let mut zero_timeout = ftp_config(21);
    zero_timeout.timeout = Duration::ZERO;
    assert!(matches!(
        NativeTransport::new(zero_timeout),
        Err(TransportError::Config(_))
    ));

    let mut zero_retries = ftp_config(21);
    zero_retries.retry.max_attempts = 0;
    assert!(matches!(
        NativeTransport::new(zero_retries),
        Err(TransportError::Config(_))
    ));

    let mut bad_username = ftp_config(21);
    bad_username.username = Some("bad\nuser".to_string());
    assert!(matches!(
        NativeTransport::new(bad_username),
        Err(TransportError::Config(_))
    ));

    let mut secret_config = ftp_config(21);
    secret_config.username = Some("operator".to_string());
    secret_config.password = Some("super-secret-password".to_string());
    let rendered = format!("{secret_config:?}");
    assert!(!rendered.contains("super-secret-password"));
    assert!(rendered.contains("<redacted>"));

    // TLS/HTTPS client construction succeeds offline without opening sockets.
    assert!(
        NativeTransport::new(TransportConfig::new(TransportEndpoint::Ftp {
            host: "ftp.example.test".to_string(),
            port: 21,
            tls: true,
        }))
        .is_ok()
    );
    assert!(
        NativeTransport::new(TransportConfig::new(TransportEndpoint::Http {
            base_url: "https://example.test".to_string(),
        }))
        .is_ok()
    );

    let server = FakeHttpServer::start().unwrap();
    let transport =
        NativeTransport::new(http_config(&format!("{}/base", server.base_url()))).unwrap();
    let temp = tempdir().unwrap();
    let dest = temp.path().join("file.zip");

    let error = transport
        .download(
            "/Specs/file.zip",
            &dest,
            &DownloadOptions {
                expected_sha256: Some("not-a-sha256".to_string()),
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(error, TransportError::InvalidOptions(_)));
    assert!(!dest.exists());

    let error = transport
        .download("/Specs/file.zip", temp.path(), &DownloadOptions::default())
        .unwrap_err();
    assert!(matches!(error, TransportError::InvalidDestination(_)));

    let error = transport.list_dir("relative/path").unwrap_err();
    assert!(matches!(error, TransportError::InvalidPath(_)));
    let error = transport.metadata("/Specs/../secret").unwrap_err();
    assert!(matches!(error, TransportError::InvalidPath(_)));
    assert_eq!(server.total_requests(), 0);
}

#[test]
fn ftp_list_metadata_download_and_atomic_replace() {
    let mtime = mtime_dt("2026-01-02T03:04:05Z");
    let server = FakeFtpServer::start(basic_ftp_config(&mdtm(mtime))).unwrap();
    let transport = NativeTransport::new(ftp_config(server.port())).unwrap();

    let entries = transport.list_dir("/Specs/archive/33_series/").unwrap();
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, vec!["33117-k20.zip", "README.txt"]);
    assert!(entries.iter().all(|entry| !entry.is_dir));
    assert!(entries.iter().all(|entry| entry.size.is_none()));

    let metadata = transport.metadata(ARCHIVE_FILE).unwrap();
    assert_eq!(
        metadata,
        RemoteMetadata {
            size: Some(5),
            modified: Some(mtime),
        }
    );

    let temp = tempdir().unwrap();
    let dest = temp.path().join("nested/archive/33117-k20.zip");
    let outcome = transport
        .download(ARCHIVE_FILE, &dest, &DownloadOptions::default())
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(outcome.path, dest);
    assert_eq!(outcome.size, 5);
    assert_eq!(outcome.sha256, HELLO_SHA);
    assert_eq!(fs::read(&dest).unwrap(), b"hello");
    assert_eq!(sha256_hex_file(&dest).unwrap(), HELLO_SHA);
    assert!(!has_glue_temp(dest.parent().unwrap()));
    let retr_count = server.stats().retr;
    assert_eq!(retr_count, 1);

    fs::write(&dest, b"old").unwrap();
    let outcome = transport
        .download(
            ARCHIVE_FILE,
            &dest,
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(fs::read(&dest).unwrap(), b"hello");
    assert_eq!(server.stats().retr, retr_count + 1);
    assert!(!has_glue_temp(dest.parent().unwrap()));
}

#[test]
fn ftp_credentials_defaults_explicit_config_and_multiline_greeting() {
    let mtime = "20260102030405";
    let mut default_config = basic_ftp_config(mtime);
    default_config.expected_username = Some("anonymous".to_string());
    default_config.expected_password = Some("anonymous@".to_string());
    default_config.multiline_greeting = true;
    let default_server = FakeFtpServer::start(default_config).unwrap();
    let default_transport = NativeTransport::new(ftp_config(default_server.port())).unwrap();
    assert_eq!(
        default_transport
            .list_dir("/Specs/archive/33_series")
            .unwrap()
            .len(),
        2
    );

    // Wrong explicit credentials yield 530 and are not retried; the password
    // never appears in the error or in Debug output.
    let mut wrong_config = ftp_config(default_server.port());
    wrong_config.password = Some("wrong-secret".to_string());
    let wrong_transport = NativeTransport::new(wrong_config).unwrap();
    let connections_before = default_server.stats().connections;
    let error = wrong_transport
        .list_dir("/Specs/archive/33_series")
        .unwrap_err();
    match &error {
        TransportError::PermanentStatus { status, .. } => assert_eq!(*status, Some(530)),
        other => panic!("expected permanent 530, got {other:?}"),
    }
    assert!(!error.to_string().contains("wrong-secret"));
    assert_eq!(default_server.stats().connections, connections_before + 1);

    let mut explicit_config = basic_ftp_config(mtime);
    explicit_config.expected_username = Some("archive-user".to_string());
    explicit_config.expected_password = Some("archive-pass".to_string());
    let explicit_server = FakeFtpServer::start(explicit_config).unwrap();
    let mut config = ftp_config(explicit_server.port());
    config.username = Some("archive-user".to_string());
    config.password = Some("archive-pass".to_string());
    let transport = NativeTransport::new(config).unwrap();
    assert_eq!(
        transport
            .list_dir("/Specs/archive/33_series")
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn ftp_list_marks_directories_from_list_output() {
    let mut config = basic_ftp_config("20260102030405");
    config
        .dirs
        .get_mut("/Specs/archive/33_series")
        .unwrap()
        .push("Archive".to_string());
    config.dirs.insert(
        "/Specs/archive/33_series/Archive".to_string(),
        vec!["old.zip".to_string()],
    );
    let server = FakeFtpServer::start(config).unwrap();
    let transport = NativeTransport::new(ftp_config(server.port())).unwrap();
    let entries = transport.list_dir("/Specs/archive/33_series").unwrap();
    let archive = entries
        .iter()
        .find(|entry| entry.name == "Archive")
        .expect("Archive directory in listing");
    assert!(archive.is_dir);
    assert!(entries
        .iter()
        .filter(|entry| entry.name != "Archive")
        .all(|entry| !entry.is_dir));
    assert_eq!(server.stats().list, 1);
    assert_eq!(server.stats().nlst, 0);
}

#[test]
fn ftp_list_falls_back_to_nlst_when_list_is_unsupported() {
    let mut config = basic_ftp_config("20260102030405");
    config.list_unsupported = true;
    let server = FakeFtpServer::start(config).unwrap();
    let transport = NativeTransport::new(ftp_config(server.port())).unwrap();
    let entries = transport.list_dir("/Specs/archive/33_series").unwrap();
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, vec!["33117-k20.zip", "README.txt"]);
    assert_eq!(server.stats().list, 1);
    assert_eq!(server.stats().nlst, 1);
}

#[test]
fn ftp_pasv_fallback_and_unsupported_metadata() {
    let mtime = "20260102030405";
    let mut config = basic_ftp_config(mtime);
    config.epsv_supported = false;
    config.size_unsupported = true;
    config.mdtm_unsupported = true;
    let server = FakeFtpServer::start(config).unwrap();
    let transport = NativeTransport::new(ftp_config(server.port())).unwrap();

    let entries = transport.list_dir("/Specs/archive/33_series").unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(server.stats().list, 1);
    assert_eq!(server.stats().command_count("PASV"), 1);

    let metadata = transport.metadata(ARCHIVE_FILE).unwrap();
    assert_eq!(
        metadata,
        RemoteMetadata {
            size: None,
            modified: None,
        }
    );
    assert_eq!(server.stats().size, 1);
    assert_eq!(server.stats().mdtm, 1);
}

#[test]
fn ftp_conditional_skip_force_changes_and_expected_hash() {
    let mtime = mtime_dt("2026-01-02T03:04:05Z");
    let server = FakeFtpServer::start(basic_ftp_config(&mdtm(mtime))).unwrap();
    let transport = NativeTransport::new(ftp_config(server.port())).unwrap();
    let temp = tempdir().unwrap();
    let dest = temp.path().join("33117-k20.zip");

    fs::write(&dest, b"hello").unwrap();
    set_mtime(&dest, mtime);
    let connections_before = server.stats().connections;
    let retr_before = server.stats().retr;

    let outcome = transport
        .download(ARCHIVE_FILE, &dest, &DownloadOptions::default())
        .unwrap();
    assert_eq!(
        outcome.status,
        DownloadStatus::Skipped {
            reason: SkipReason::Unchanged
        }
    );
    assert_eq!(outcome.size, 5);
    assert_eq!(outcome.sha256, HELLO_SHA);
    assert_eq!(server.stats().retr, retr_before);
    assert_eq!(server.stats().connections, connections_before + 1);

    // Force overrides the unchanged skip (and still verifies expected hash).
    let outcome = transport
        .download(
            ARCHIVE_FILE,
            &dest,
            &DownloadOptions {
                force: true,
                expected_sha256: Some(HELLO_SHA.to_string()),
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(server.stats().retr, retr_before + 1);

    // Changed local mtime with same size triggers a download.
    fs::write(&dest, b"hello").unwrap();
    set_mtime(
        &dest,
        mtime
            .checked_sub_signed(chrono::Duration::seconds(10))
            .unwrap(),
    );
    let outcome = transport
        .download(ARCHIVE_FILE, &dest, &DownloadOptions::default())
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(server.stats().retr, retr_before + 2);

    // Changed local size triggers a download.
    fs::write(&dest, b"hi").unwrap();
    set_mtime(&dest, mtime);
    let outcome = transport
        .download(ARCHIVE_FILE, &dest, &DownloadOptions::default())
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(server.stats().retr, retr_before + 3);

    // Expected hash matching an existing (even different-from-remote) file
    // skips without any network request.
    let existing_content = b"different-local-archive";
    fs::write(&dest, existing_content).unwrap();
    let local_sha = sha256_hex_bytes(existing_content);
    let connections_before = server.stats().connections;
    let retr_before = server.stats().retr;
    let outcome = transport
        .download(
            ARCHIVE_FILE,
            &dest,
            &DownloadOptions {
                expected_sha256: Some(local_sha.clone()),
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        outcome.status,
        DownloadStatus::Skipped {
            reason: SkipReason::HashMatch
        }
    );
    assert_eq!(outcome.size, existing_content.len() as u64);
    assert_eq!(outcome.sha256, local_sha);
    assert_eq!(server.stats().connections, connections_before);
    assert_eq!(server.stats().retr, retr_before);
    assert_eq!(fs::read(&dest).unwrap(), existing_content);

    // Expected hash mismatch after download preserves old destination and
    // removes the temporary file and does not retry.
    fs::write(&dest, b"old").unwrap();
    let expected_other = sha256_hex_bytes(b"other");
    let retr_before = server.stats().retr;
    let error = transport
        .download(
            ARCHIVE_FILE,
            &dest,
            &DownloadOptions {
                expected_sha256: Some(expected_other.clone()),
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    match error {
        TransportError::HashMismatch {
            expected, actual, ..
        } => {
            assert_eq!(expected, expected_other);
            assert_eq!(actual, HELLO_SHA);
        }
        other => panic!("expected HashMismatch, got {other:?}"),
    }
    assert_eq!(fs::read(&dest).unwrap(), b"old");
    assert_eq!(server.stats().retr, retr_before + 1);
    assert!(!has_glue_temp(temp.path()));
}

#[test]
fn ftp_retries_dropped_connections_and_mid_transfer_failure() {
    let mtime = "20260102030405";

    let mut drop_config = basic_ftp_config(mtime);
    drop_config.drop_next_connections = 2;
    let server = FakeFtpServer::start(drop_config).unwrap();
    let transport = NativeTransport::new(ftp_config(server.port())).unwrap();
    let entries = transport.list_dir("/Specs/archive/33_series").unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(server.stats().connections, 3);

    let mut retr_config = basic_ftp_config(mtime);
    retr_config.fail_first_retr = 1;
    let server = FakeFtpServer::start(retr_config).unwrap();
    let transport = NativeTransport::new(ftp_config(server.port())).unwrap();
    let temp = tempdir().unwrap();
    let dest = temp.path().join("archive.zip");
    let outcome = transport
        .download(ARCHIVE_FILE, &dest, &DownloadOptions::default())
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(fs::read(&dest).unwrap(), b"hello");
    assert_eq!(outcome.sha256, HELLO_SHA);
    assert_eq!(server.stats().retr, 2);
    assert!(!has_glue_temp(temp.path()));

    // With retries exhausted, the existing destination survives and the temp
    // file is removed.
    let mut fail_config = basic_ftp_config(mtime);
    fail_config.fail_first_retr = 1;
    let server = FakeFtpServer::start(fail_config).unwrap();
    let mut config = ftp_config(server.port());
    config.retry = test_retry(1);
    let transport = NativeTransport::new(config).unwrap();
    let temp = tempdir().unwrap();
    let dest = temp.path().join("archive.zip");
    fs::write(&dest, b"old").unwrap();
    let error = transport
        .download(
            ARCHIVE_FILE,
            &dest,
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    assert!(error.is_retryable());
    assert_eq!(fs::read(&dest).unwrap(), b"old");
    assert_eq!(server.stats().retr, 1);
    assert!(!has_glue_temp(temp.path()));
}

#[test]
fn ftp_permanent_550_and_retry_exhaustion() {
    let mtime = "20260102030405";
    let server = FakeFtpServer::start(basic_ftp_config(mtime)).unwrap();
    let transport = NativeTransport::new(ftp_config(server.port())).unwrap();

    let connections_before = server.stats().connections;
    let error = transport.list_dir("/Specs/missing_dir").unwrap_err();
    match error {
        TransportError::PermanentStatus { status, .. } => assert_eq!(status, Some(550)),
        other => panic!("expected permanent 550, got {other:?}"),
    }
    assert_eq!(server.stats().connections, connections_before + 1);
    assert_eq!(server.stats().cwd, 1);

    let missing_file = "/Specs/missing.zip";
    let connections_before = server.stats().connections;
    let retr_before = server.stats().retr;
    let temp = tempdir().unwrap();
    let error = transport
        .download(
            missing_file,
            &temp.path().join("missing.zip"),
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    match error {
        TransportError::PermanentStatus { status, .. } => assert_eq!(status, Some(550)),
        other => panic!("expected permanent 550, got {other:?}"),
    }
    assert_eq!(server.stats().connections, connections_before + 1);
    assert_eq!(server.stats().retr, retr_before + 1);

    let exhaust_config = FakeFtpConfig {
        drop_next_connections: 10,
        ..FakeFtpConfig::default()
    };
    let server = FakeFtpServer::start(exhaust_config).unwrap();
    let transport = NativeTransport::new(ftp_config(server.port())).unwrap();
    let started = Instant::now();
    let error = transport.list_dir("/Specs/archive").unwrap_err();
    assert!(error.is_retryable());
    assert_eq!(server.stats().connections, 3);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn http_listing_metadata_download_and_conditional_skip() {
    let server = FakeHttpServer::start().unwrap();
    let mtime = mtime_dt("2026-01-02T03:04:05Z");
    let html = r#"<html><body><h1>Index of /Specs/archive</h1>
        <a href="../">Parent</a>
        <a href="33117-k20.zip">33117-k20.zip</a>
        <a href="33117%20k20.zip">33117 k20.zip</a>
        <a href="33117%20k20.zip">duplicate</a>
        <a href="dir/">dir/</a>
        <a href="https://example.test/abs.zip">absolute</a>
        <a href="/rooted.zip">rooted</a>
        <a href="?C=N;O=D">query</a>
        <a href="sub/file.zip">nested</a>
        <a href="frag.zip#part">fragment</a>
        <a href="%2e%2e/">encoded traversal</a>
    </body></html>"#;
    server.add_route(
        "GET",
        "/base/Specs/archive/",
        FakeHttpResponse::ok(html.as_bytes()).header("Content-Type", "text/html"),
    );
    let spaced_path = "/base/Specs/archive/33117 k20.zip";
    let last_modified = http_date(mtime);
    server.add_route(
        "HEAD",
        spaced_path,
        FakeHttpResponse::ok(b"hello").header("Last-Modified", &last_modified),
    );
    server.add_route(
        "GET",
        spaced_path,
        FakeHttpResponse::ok(b"hello").header("Last-Modified", &last_modified),
    );
    let plus_path = "/base/Specs/archive/a+b.zip";
    server.add_route("GET", plus_path, FakeHttpResponse::ok(b"plus"));

    let config = http_config(&format!("{}/base/", server.base_url()));
    let transport: Box<dyn RemoteTransport> = Box::new(NativeTransport::new(config).unwrap());

    let entries = transport.list_dir("/Specs/archive").unwrap();
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, vec!["33117-k20.zip", "33117 k20.zip", "dir"]);
    assert!(!entries[0].is_dir);
    assert!(!entries[1].is_dir);
    assert!(entries[2].is_dir);
    let requests = server.requests();
    assert_eq!(requests[0].target, "/base/Specs/archive/");

    let metadata = transport.metadata("/Specs/archive/33117 k20.zip").unwrap();
    assert_eq!(
        metadata,
        RemoteMetadata {
            size: Some(5),
            modified: Some(mtime),
        }
    );
    assert_eq!(server.request_count("HEAD", spaced_path), 1);

    let temp = tempdir().unwrap();
    let dest = temp.path().join("archive/33117 k20.zip");
    let outcome = transport
        .download(
            "/Specs/archive/33117 k20.zip",
            &dest,
            &DownloadOptions::default(),
        )
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(outcome.size, 5);
    assert_eq!(outcome.sha256, HELLO_SHA);
    assert_eq!(fs::read(&dest).unwrap(), b"hello");
    assert!(!has_glue_temp(dest.parent().unwrap()));
    let raw_targets: Vec<String> = server
        .requests()
        .into_iter()
        .map(|request| request.target)
        .collect();
    assert!(raw_targets.contains(&"/base/Specs/archive/33117%20k20.zip".to_string()));

    let plus_dest = temp.path().join("archive/a+b.zip");
    let outcome = transport
        .download(
            "/Specs/archive/a+b.zip",
            &plus_dest,
            &DownloadOptions::default(),
        )
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(fs::read(&plus_dest).unwrap(), b"plus");
    let raw_targets: Vec<String> = server
        .requests()
        .into_iter()
        .map(|request| request.target)
        .collect();
    assert!(raw_targets.contains(&"/base/Specs/archive/a%2Bb.zip".to_string()));

    // Conditional skip by size/mtime: no new GET.
    set_mtime(&dest, mtime);
    let get_before = server.request_count("GET", spaced_path);
    let outcome = transport
        .download(
            "/Specs/archive/33117 k20.zip",
            &dest,
            &DownloadOptions::default(),
        )
        .unwrap();
    assert_eq!(
        outcome.status,
        DownloadStatus::Skipped {
            reason: SkipReason::Unchanged
        }
    );
    assert_eq!(outcome.sha256, HELLO_SHA);
    assert_eq!(server.request_count("GET", spaced_path), get_before);

    // Expected hash matching existing local file skips with no HTTP request.
    fs::write(&dest, b"local-only-content").unwrap();
    let local_sha = sha256_hex_bytes(b"local-only-content");
    let total_before = server.total_requests();
    let outcome = transport
        .download(
            "/Specs/archive/33117 k20.zip",
            &dest,
            &DownloadOptions {
                expected_sha256: Some(local_sha.clone()),
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        outcome.status,
        DownloadStatus::Skipped {
            reason: SkipReason::HashMatch
        }
    );
    assert_eq!(outcome.sha256, local_sha);
    assert_eq!(server.total_requests(), total_before);
    assert_eq!(fs::read(&dest).unwrap(), b"local-only-content");

    // Force downloads and replaces.
    let get_before = server.request_count("GET", spaced_path);
    let outcome = transport
        .download(
            "/Specs/archive/33117 k20.zip",
            &dest,
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(server.request_count("GET", spaced_path), get_before + 1);
    assert_eq!(fs::read(&dest).unwrap(), b"hello");
}

#[test]
fn http_head_fallback_to_get_for_metadata() {
    let server = FakeHttpServer::start().unwrap();
    let mtime = mtime_dt("2026-01-02T03:04:05Z");
    server.add_route("HEAD", "/base/file.zip", FakeHttpResponse::status(405));
    server.add_route(
        "GET",
        "/base/file.zip",
        FakeHttpResponse::ok(b"hello").header("Last-Modified", &http_date(mtime)),
    );
    let transport =
        NativeTransport::new(http_config(&format!("{}/base", server.base_url()))).unwrap();
    let metadata = transport.metadata("/file.zip").unwrap();
    assert_eq!(
        metadata,
        RemoteMetadata {
            size: Some(5),
            modified: Some(mtime),
        }
    );
    assert_eq!(server.request_count("HEAD", "/base/file.zip"), 1);
    assert_eq!(server.request_count("GET", "/base/file.zip"), 1);
}

#[test]
fn http_retries_status_sequences_and_404_is_permanent() {
    let server = FakeHttpServer::start().unwrap();
    let transport =
        NativeTransport::new(http_config(&format!("{}/base", server.base_url()))).unwrap();

    server.add_route("HEAD", "/base/missing.zip", FakeHttpResponse::status(404));
    server.add_route("GET", "/base/missing.zip", FakeHttpResponse::status(404));
    let error = transport.metadata("/missing.zip").unwrap_err();
    match error {
        TransportError::PermanentStatus { status, .. } => assert_eq!(status, Some(404)),
        other => panic!("expected permanent 404, got {other:?}"),
    }
    assert_eq!(server.request_count("HEAD", "/base/missing.zip"), 1);
    let temp = tempdir().unwrap();
    let error = transport
        .download(
            "/missing.zip",
            &temp.path().join("missing.zip"),
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    match error {
        TransportError::PermanentStatus { status, .. } => assert_eq!(status, Some(404)),
        other => panic!("expected permanent 404, got {other:?}"),
    }
    assert_eq!(server.request_count("GET", "/base/missing.zip"), 1);

    server.set_sequence(
        "HEAD",
        "/base/retry.bin",
        vec![
            FakeHttpResponse::status(500),
            FakeHttpResponse::status(503),
            FakeHttpResponse::ok(b"hello"),
        ],
    );
    server.set_sequence(
        "GET",
        "/base/retry.bin",
        vec![
            FakeHttpResponse::status(500),
            FakeHttpResponse::status(503),
            FakeHttpResponse::ok(b"hello"),
        ],
    );
    let metadata = transport.metadata("/retry.bin").unwrap();
    assert_eq!(metadata.size, Some(5));
    assert_eq!(server.request_count("HEAD", "/base/retry.bin"), 3);

    let dest = temp.path().join("retry.bin");
    let outcome = transport
        .download(
            "/retry.bin",
            &dest,
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(fs::read(&dest).unwrap(), b"hello");
    assert_eq!(server.request_count("GET", "/base/retry.bin"), 3);

    server.add_route("GET", "/base/always500.bin", FakeHttpResponse::status(500));
    let error = transport
        .download(
            "/always500.bin",
            &temp.path().join("always500.bin"),
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    match error {
        TransportError::TransientStatus { status, .. } => assert_eq!(status, Some(500)),
        other => panic!("expected transient 500, got {other:?}"),
    }
    assert_eq!(server.request_count("GET", "/base/always500.bin"), 3);
}

#[test]
fn http_truncated_body_preserves_destination_and_cleans_temp() {
    let server = FakeHttpServer::start().unwrap();
    server.add_route(
        "GET",
        "/base/truncated.bin",
        FakeHttpResponse::ok(b"hello").truncate_after(2),
    );
    let mut config = http_config(&format!("{}/base", server.base_url()));
    config.retry = test_retry(1);
    let transport = NativeTransport::new(config).unwrap();
    let temp = tempdir().unwrap();
    let dest = temp.path().join("truncated.bin");
    fs::write(&dest, b"old").unwrap();

    let error = transport
        .download(
            "/truncated.bin",
            &dest,
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(
        error,
        TransportError::Protocol(_) | TransportError::Io { .. } | TransportError::Timeout { .. }
    ));
    assert_eq!(fs::read(&dest).unwrap(), b"old");
    assert!(!has_glue_temp(temp.path()));
    assert_eq!(server.request_count("GET", "/base/truncated.bin"), 1);
}

#[test]
fn http_content_length_and_streaming_limits() {
    let server = FakeHttpServer::start().unwrap();
    let transport =
        NativeTransport::new(http_config(&format!("{}/base", server.base_url()))).unwrap();
    let temp = tempdir().unwrap();

    // Declared Content-Length exceeds the limit: reject early before reading
    // the body, preserving the existing destination.
    server.add_route(
        "GET",
        "/base/declared-huge.bin",
        FakeHttpResponse::ok(b"tiny").declared_length(100_000),
    );
    let dest = temp.path().join("declared-huge.bin");
    fs::write(&dest, b"old").unwrap();
    let error = transport
        .download(
            "/declared-huge.bin",
            &dest,
            &DownloadOptions {
                force: true,
                max_bytes: Some(10),
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    match error {
        TransportError::TooLarge { limit, .. } => assert_eq!(limit, 10),
        other => panic!("expected TooLarge, got {other:?}"),
    }
    assert_eq!(fs::read(&dest).unwrap(), b"old");
    assert!(!has_glue_temp(temp.path()));
    assert_eq!(server.request_count("GET", "/base/declared-huge.bin"), 1);

    // Chunked/unknown-length body exceeds the limit while streaming.
    server.add_route(
        "GET",
        "/base/chunked-huge.bin",
        FakeHttpResponse::ok(vec![b'a'; 100]).chunked(),
    );
    let dest = temp.path().join("chunked-huge.bin");
    fs::write(&dest, b"old").unwrap();
    let error = transport
        .download(
            "/chunked-huge.bin",
            &dest,
            &DownloadOptions {
                force: true,
                max_bytes: Some(20),
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    match error {
        TransportError::TooLarge { limit, .. } => assert_eq!(limit, 20),
        other => panic!("expected TooLarge, got {other:?}"),
    }
    assert_eq!(fs::read(&dest).unwrap(), b"old");
    assert!(!has_glue_temp(temp.path()));
    assert_eq!(server.request_count("GET", "/base/chunked-huge.bin"), 1);

    // Config-level max_download_bytes also bounds the stream.
    server.add_route(
        "GET",
        "/base/config-limited.bin",
        FakeHttpResponse::ok(vec![b'b'; 64]).chunked(),
    );
    let mut config = http_config(&format!("{}/base", server.base_url()));
    config.max_download_bytes = 8;
    let limited_transport = NativeTransport::new(config).unwrap();
    let error = limited_transport
        .download(
            "/config-limited.bin",
            &temp.path().join("config-limited.bin"),
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(error, TransportError::TooLarge { limit: 8, .. }));
}

#[test]
fn http_listing_entry_limit_and_stalled_timeout() {
    let server = FakeHttpServer::start().unwrap();
    let mut html = String::from("<html><body>");
    for index in 0..5 {
        html.push_str(&format!("<a href=\"file{index}.zip\">file</a>"));
    }
    html.push_str("</body></html>");
    server.add_route(
        "GET",
        "/base/many/",
        FakeHttpResponse::ok(html.into_bytes()),
    );
    let mut config = http_config(&format!("{}/base", server.base_url()));
    config.max_listing_entries = 3;
    let transport = NativeTransport::new(config).unwrap();
    let error = transport.list_dir("/many").unwrap_err();
    assert!(matches!(
        error,
        TransportError::ListingTooLarge { limit: 3 }
    ));
    assert_eq!(server.request_count("GET", "/base/many/"), 1);

    server.add_route(
        "HEAD",
        "/base/slow.bin",
        FakeHttpResponse::ok(b"hello").stall_ms(500),
    );
    let mut config = http_config(&format!("{}/base", server.base_url()));
    config.timeout = Duration::from_millis(80);
    config.retry = test_retry(1);
    let transport = NativeTransport::new(config).unwrap();
    let started = Instant::now();
    let error = transport.metadata("/slow.bin").unwrap_err();
    let elapsed = started.elapsed();
    assert!(matches!(
        error,
        TransportError::Timeout { .. } | TransportError::Io { .. }
    ));
    assert!(elapsed < Duration::from_secs(2), "elapsed {elapsed:?}");
}

#[test]
fn metadata_cache_ttl_expiry_and_download_invalidation() {
    let server = FakeHttpServer::start().unwrap();
    let mtime = mtime_dt("2026-01-02T03:04:05Z");
    let last_modified = http_date(mtime);
    server.add_route(
        "HEAD",
        "/base/cached.bin",
        FakeHttpResponse::ok(b"hello").header("Last-Modified", &last_modified),
    );
    server.add_route(
        "GET",
        "/base/cached.bin",
        FakeHttpResponse::ok(b"hello").header("Last-Modified", &last_modified),
    );
    let mut config = http_config(&format!("{}/base", server.base_url()));
    config.cache_ttl = Some(Duration::from_millis(200));
    config.retry = test_retry(1);
    let transport = NativeTransport::new(config).unwrap();

    let first = transport.metadata("/cached.bin").unwrap();
    let second = transport.metadata("/cached.bin").unwrap();
    assert_eq!(first, second);
    assert_eq!(first.size, Some(5));
    assert_eq!(server.request_count("HEAD", "/base/cached.bin"), 1);

    std::thread::sleep(Duration::from_millis(250));
    let third = transport.metadata("/cached.bin").unwrap();
    assert_eq!(third.size, Some(5));
    assert_eq!(server.request_count("HEAD", "/base/cached.bin"), 2);

    let temp = tempdir().unwrap();
    let dest = temp.path().join("cached.bin");
    let outcome = transport
        .download(
            "/cached.bin",
            &dest,
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(fs::read(&dest).unwrap(), b"hello");

    // A successful download invalidates the cached metadata.
    let fourth = transport.metadata("/cached.bin").unwrap();
    assert_eq!(fourth.size, Some(5));
    assert_eq!(server.request_count("HEAD", "/base/cached.bin"), 3);
}

#[test]
fn http_follows_redirects_with_limit() {
    let server = FakeHttpServer::start().unwrap();
    server.add_route(
        "GET",
        "/base/old.bin",
        FakeHttpResponse::status(302).header("Location", "/base/new.bin"),
    );
    server.add_route("GET", "/base/new.bin", FakeHttpResponse::ok(b"hello"));
    let transport =
        NativeTransport::new(http_config(&format!("{}/base", server.base_url()))).unwrap();
    let temp = tempdir().unwrap();
    let dest = temp.path().join("redirected.bin");
    let outcome = transport
        .download(
            "/old.bin",
            &dest,
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(fs::read(&dest).unwrap(), b"hello");
    assert_eq!(server.request_count("GET", "/base/old.bin"), 1);
    assert_eq!(server.request_count("GET", "/base/new.bin"), 1);
}
