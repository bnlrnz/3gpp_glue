//! Offline tests for the Mirko meeting transport adapter (S6-07).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use glue_meetings::config::SourceSettings;
use glue_meetings::manifest::{
    diff_manifest, is_precise_mtime, is_safe_remote_name, RemoteListingEntry,
};
use glue_meetings::transport::{
    format_remote_mtime, remote_entry_to_listing, remote_entry_to_manifest_listing,
    DownloadOptions, DownloadOutcome, DownloadStatus, LocalMeetingTransport, MeetingEndpoint,
    MeetingListingEntry, MeetingTransport, MeetingTransportConfig, MeetingTransportError,
    NativeMeetingTransport, RemoteEntry, RemoteMetadata, RetryPolicy, SkipReason, TransportError,
};
use tempfile::tempdir;

const HELLO_SHA: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
const SECRET: &str = "super-secret-password-do-not-log";
const ENV_SECRET: &str = "env-secret-password-do-not-log";

fn source(kind: &str, protocol: &str, host: &str, base_path: &str) -> SourceSettings {
    SourceSettings {
        kind: kind.to_owned(),
        protocol: protocol.to_owned(),
        host: host.to_owned(),
        port: None,
        base_path: base_path.to_owned(),
        username: None,
        password: None,
        password_env: None,
        tls: "none".to_owned(),
    }
}

fn utc(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("valid RFC3339 timestamp")
        .with_timezone(&Utc)
}

fn set_mtime(path: &Path, moment: DateTime<Utc>) {
    let seconds = u64::try_from(moment.timestamp()).expect("positive test timestamp");
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open file to set mtime");
    file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .expect("set file mtime");
}

fn has_local_temp(dir: &Path) -> bool {
    fs::read_dir(dir)
        .expect("read dir")
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".glue-meetings-local-part")
        })
}

// ---------------------------------------------------------------------------
// Config mapping
// ---------------------------------------------------------------------------

#[test]
fn config_maps_ftp_ftps_endpoints_without_network() {
    let ftp = source(
        "remote",
        "ftp",
        "archive.example.test",
        "/Meetings_3GPP_SYNC/SA3",
    );
    let config = MeetingTransportConfig::from_source(&ftp, None).unwrap();
    assert_eq!(config.source_kind, "remote");
    assert_eq!(
        config.endpoint_id,
        "ftp://archive.example.test:21/Meetings_3GPP_SYNC/SA3"
    );
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Ftp {
            host: "archive.example.test".to_owned(),
            port: 21,
            tls: false,
        }
    );
    assert_eq!(config.timeout, glue_3gpp::transport::DEFAULT_TIMEOUT);
    assert_eq!(
        config.max_download_bytes,
        glue_3gpp::transport::DEFAULT_MAX_DOWNLOAD_BYTES
    );
    assert_eq!(
        config.max_listing_entries,
        glue_3gpp::transport::DEFAULT_MAX_LISTING_ENTRIES
    );
    assert_eq!(config.retry, RetryPolicy::default());
    assert!(config.cache_ttl.is_none());

    let mut explicit = ftp.clone();
    explicit.tls = "explicit".to_owned();
    explicit.port = Some(2121);
    let config = MeetingTransportConfig::from_source(&explicit, None).unwrap();
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Ftp {
            host: "archive.example.test".to_owned(),
            port: 2121,
            tls: true,
        }
    );
    assert_eq!(
        config.endpoint_id,
        "ftp://archive.example.test:2121/Meetings_3GPP_SYNC/SA3"
    );

    // FTPS implies explicit TLS even when the legacy `tls` field says `none`.
    let ftps = source("remote", "ftps", "archive.example.test", "/SA3");
    let config = MeetingTransportConfig::from_source(&ftps, None).unwrap();
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Ftp {
            host: "archive.example.test".to_owned(),
            port: 21,
            tls: true,
        }
    );
    let mut ftps_explicit = ftps.clone();
    ftps_explicit.tls = "explicit".to_owned();
    let config = MeetingTransportConfig::from_source(&ftps_explicit, None).unwrap();
    assert!(matches!(
        config.endpoint,
        MeetingEndpoint::Ftp { tls: true, .. }
    ));

    // The native transport has no implicit-FTPS mode; never downgrade silently.
    for protocol in ["ftp", "ftps"] {
        let mut implicit = source("remote", protocol, "archive.example.test", "/SA3");
        implicit.tls = "implicit".to_owned();
        let error = MeetingTransportConfig::from_source(&implicit, None).unwrap_err();
        assert!(
            matches!(error, MeetingTransportError::UnsupportedSource(_)),
            "unexpected error: {error:?}"
        );
        assert!(error.to_string().contains("implicit FTPS"));
    }

    let mut bad_tls = ftp.clone();
    bad_tls.tls = "sneaky".to_owned();
    assert!(matches!(
        MeetingTransportConfig::from_source(&bad_tls, None),
        Err(MeetingTransportError::InvalidSource(_))
    ));

    let bad_protocol = source("remote", "sftp", "archive.example.test", "/SA3");
    assert!(matches!(
        MeetingTransportConfig::from_source(&bad_protocol, None),
        Err(MeetingTransportError::InvalidSource(_))
    ));
}

#[test]
fn config_maps_https_endpoint_and_normalizes_base_path() {
    let https = source(
        "remote",
        "https",
        "archive.example.test",
        "/Meetings_3GPP_SYNC/SA3/",
    );
    let config = MeetingTransportConfig::from_source(&https, None).unwrap();
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Http {
            base_url: "https://archive.example.test/Meetings_3GPP_SYNC/SA3".to_owned(),
        }
    );
    assert_eq!(config.base_path, "/Meetings_3GPP_SYNC/SA3");
    // endpoint_id stays legacy-compatible (raw source values).
    assert_eq!(
        config.endpoint_id,
        "https://archive.example.test:443/Meetings_3GPP_SYNC/SA3/"
    );
    assert_eq!(
        config.endpoint.transport_endpoint().unwrap(),
        glue_3gpp::transport::TransportEndpoint::Http {
            base_url: "https://archive.example.test/Meetings_3GPP_SYNC/SA3".to_owned(),
        }
    );

    let mut custom = source(
        "remote",
        "https",
        "archive.example.test",
        "/Meetings//./SA3/",
    );
    custom.port = Some(8443);
    custom.tls = "explicit".to_owned();
    let config = MeetingTransportConfig::from_source(&custom, None).unwrap();
    assert_eq!(config.base_path, "/Meetings/SA3");
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Http {
            base_url: "https://archive.example.test:8443/Meetings/SA3".to_owned(),
        }
    );
    assert_eq!(
        config.endpoint_id,
        "https://archive.example.test:8443/Meetings//./SA3/"
    );

    // A direct/fixture source missing the leading slash still normalizes the
    // endpoint and base path (legacy config validation rejects this earlier).
    let relative_base = source("remote", "https", "archive.example.test", "Meetings/SA3");
    let config = MeetingTransportConfig::from_source(&relative_base, None).unwrap();
    assert_eq!(config.base_path, "/Meetings/SA3");
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Http {
            base_url: "https://archive.example.test/Meetings/SA3".to_owned(),
        }
    );

    let root = source("remote", "https", "archive.example.test", "/");
    let config = MeetingTransportConfig::from_source(&root, None).unwrap();
    assert_eq!(config.base_path, "/");
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Http {
            base_url: "https://archive.example.test/".to_owned(),
        }
    );

    for bad in ["/SA3/../Other", "/SA3?x=1", "/SA3#frag", "/SA3\n"] {
        let mut invalid = source("remote", "https", "archive.example.test", bad);
        invalid.password = None;
        assert!(
            matches!(
                MeetingTransportConfig::from_source(&invalid, None),
                Err(MeetingTransportError::InvalidSource(_))
            ),
            "expected invalid base path {bad:?}"
        );
    }
    for host in ["", "bad host", "https://evil.test", "user@host"] {
        let invalid = source("remote", "https", host, "/SA3");
        assert!(
            matches!(
                MeetingTransportConfig::from_source(&invalid, None),
                Err(MeetingTransportError::InvalidSource(_))
            ),
            "expected invalid host {host:?}"
        );
    }
    let mut relative_local = source("local", "ftp", "ignored", "relative/root");
    relative_local.password = None;
    assert!(matches!(
        MeetingTransportConfig::from_source(&relative_local, None),
        Err(MeetingTransportError::InvalidSource(_))
    ));
}

#[test]
fn config_maps_local_and_public_sources() {
    let local = source("local", "ftp", "10.10.10.10", "/Meetings_3GPP_SYNC/SA3");
    let config = MeetingTransportConfig::from_source(&local, None).unwrap();
    assert_eq!(config.source_kind, "local");
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Local {
            root: Path::new("/Meetings_3GPP_SYNC/SA3").to_path_buf(),
        }
    );
    assert_eq!(
        config.endpoint_id,
        "ftp://10.10.10.10:21/Meetings_3GPP_SYNC/SA3"
    );
    assert!(config.username.is_none());

    let public = source("public", "ftp", "ftp.3gpp.org", "/Meetings_3GPP_SYNC/SA3");
    let config = MeetingTransportConfig::from_source(&public, None).unwrap();
    assert_eq!(config.source_kind, "public");
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Ftp {
            host: "ftp.3gpp.org".to_owned(),
            port: 21,
            tls: false,
        }
    );

    let bad_kind = source("sneakernet", "ftp", "host", "/SA3");
    assert!(matches!(
        MeetingTransportConfig::from_source(&bad_kind, None),
        Err(MeetingTransportError::InvalidSource(_))
    ));
    let empty_host = source("remote", "ftp", "   ", "/SA3");
    assert!(matches!(
        MeetingTransportConfig::from_source(&empty_host, None),
        Err(MeetingTransportError::InvalidSource(_))
    ));
}

#[test]
fn password_resolution_and_redaction() {
    let mut with_password = source("remote", "ftp", "archive.example.test", "/SA3");
    with_password.username = Some("operator".to_owned());
    with_password.password = Some(SECRET.to_owned());
    let config = MeetingTransportConfig::from_source(&with_password, None).unwrap();
    let rendered = format!("{config:?}");
    assert!(!rendered.contains(SECRET));
    assert!(rendered.contains("<redacted>"));
    let transport = NativeMeetingTransport::new(config).unwrap();
    let rendered = format!("{transport:?}");
    assert!(!rendered.contains(SECRET));
    assert!(rendered.contains("<redacted>"));

    let mut with_env = source("remote", "ftp", "archive.example.test", "/SA3");
    with_env.password_env = Some("MIRKO_TRANSPORT_TEST_PASSWORD".to_owned());
    let mut requested = None;
    let config = MeetingTransportConfig::from_source_with_env(&with_env, |name| {
        requested = Some(name.to_owned());
        Some(ENV_SECRET.to_owned())
    })
    .unwrap();
    assert_eq!(requested.as_deref(), Some("MIRKO_TRANSPORT_TEST_PASSWORD"));
    let rendered = format!("{config:?}");
    assert!(!rendered.contains(ENV_SECRET));
    assert!(rendered.contains("<redacted>"));

    let error = MeetingTransportConfig::from_source_with_env(&with_env, |_| None).unwrap_err();
    assert!(matches!(error, MeetingTransportError::Config(_)));
    let text = error.to_string();
    assert!(text.contains("MIRKO_TRANSPORT_TEST_PASSWORD"));
    assert!(!text.contains(ENV_SECRET));

    // Explicit override wins and is also redacted.
    let config =
        MeetingTransportConfig::from_source(&with_env, Some("override-secret-value")).unwrap();
    let rendered = format!("{config:?}");
    assert!(!rendered.contains("override-secret-value"));
    assert!(rendered.contains("<redacted>"));

    // Literal password also beats an unresolved env fallback.
    let config = MeetingTransportConfig::from_source_with_env(&with_password, |_| None).unwrap();
    assert!(!format!("{config:?}").contains(SECRET));
}

#[test]
fn native_construction_does_not_connect() {
    let server = FakeHttp::start().unwrap();
    let mut server_source = source("remote", "https", "archive.example.test", "/Meetings/SA3");
    server_source.port = Some(server.port());
    let config = MeetingTransportConfig::from_source(&server_source, None).unwrap();
    let transport = NativeMeetingTransport::new(config).unwrap();
    let _: Box<dyn MeetingTransport> = Box::new(transport);

    // Unresolvable/offline hosts still construct successfully (no DNS/socket).
    let nonexistent = source("remote", "ftp", "not-a-real-archive.invalid", "/SA3");
    let transport = NativeMeetingTransport::from_source(&nonexistent).unwrap();
    assert_eq!(
        transport.endpoint_id(),
        "ftp://not-a-real-archive.invalid:21/SA3"
    );
    let https = source("remote", "https", "not-a-real-archive.invalid", "/SA3");
    assert!(NativeMeetingTransport::from_source(&https).is_ok());
    assert_eq!(server.requests().len(), 0);

    let dir = tempdir().unwrap();
    let local = source("local", "ftp", "ignored", dir.path().to_str().unwrap());
    let local_transport = NativeMeetingTransport::from_source(&local).unwrap();
    assert_eq!(local_transport.source_kind(), "local");
    assert_eq!(local_transport.list_dir("").unwrap(), Vec::new());
}

// ---------------------------------------------------------------------------
// Entry conversion and fake transport
// ---------------------------------------------------------------------------

#[test]
fn remote_entry_conversion_formats_manifest_listing_entries() {
    let moment = utc("2026-10-16T14:37:42Z");
    let entry = RemoteEntry {
        name: "draft S3-264314-r1.docx".to_owned(),
        size: Some(1234),
        modified: Some(moment),
        is_dir: false,
    };
    let listing = remote_entry_to_listing(
        "https://archive.test:443/Sa3",
        "Inbox//./Drafts/",
        entry.clone(),
    )
    .unwrap();
    assert_eq!(listing.endpoint_id, "https://archive.test:443/Sa3");
    assert_eq!(listing.path, "Inbox/Drafts");
    assert_eq!(listing.name, "draft S3-264314-r1.docx");
    assert_eq!(listing.size, Some(1234));
    assert_eq!(listing.mtime.as_deref(), Some("2026-10-16T14:37:42"));
    assert!(!listing.is_dir);
    assert!(!listing.is_symlink);
    assert_eq!(format_remote_mtime(moment), "2026-10-16T14:37:42");
    assert!(is_precise_mtime(listing.mtime.as_deref().unwrap()));

    let manifest = remote_entry_to_manifest_listing("ep", "Inbox/Drafts", entry)
        .unwrap()
        .expect("file entry");
    assert_eq!(
        manifest,
        RemoteListingEntry::new(
            "draft S3-264314-r1.docx",
            Some(1234),
            Some("2026-10-16T14:37:42".to_owned()),
        )
    );

    // Minute-precision timestamp (zero seconds) round-trips as legacy LIST does.
    let minute_entry = RemoteEntry {
        name: "agenda.htm".to_owned(),
        size: Some(99),
        modified: Some(utc("2026-10-16T14:40:00Z")),
        is_dir: false,
    };
    let listing = remote_entry_to_listing("ep", "", minute_entry).unwrap();
    assert_eq!(listing.path, "");
    assert_eq!(listing.mtime.as_deref(), Some("2026-10-16T14:40:00"));
    assert!(!is_precise_mtime(listing.mtime.as_deref().unwrap()));

    // Missing size/mtime stay None.
    let bare = remote_entry_to_listing(
        "ep",
        "Inbox\\Nested",
        RemoteEntry {
            name: "unknown.bin".to_owned(),
            size: None,
            modified: None,
            is_dir: false,
        },
    )
    .unwrap();
    assert_eq!(bare.path, "Inbox/Nested");
    assert_eq!(bare.size, None);
    assert_eq!(bare.mtime, None);

    // Directories are preserved by list conversion and skipped for manifests.
    let dir = RemoteEntry {
        name: "Drafts".to_owned(),
        size: None,
        modified: Some(moment),
        is_dir: true,
    };
    let listing = remote_entry_to_listing("ep", "Inbox", dir.clone()).unwrap();
    assert!(listing.is_dir);
    assert!(remote_entry_to_manifest_listing("ep", "Inbox", dir)
        .unwrap()
        .is_none());

    // Unsafe names and invalid paths are rejected.
    for bad_name in ["", ".", "..", "-rf", "a/b", "a\\b", "bad\nname"] {
        assert!(!is_safe_remote_name(bad_name));
        let error = remote_entry_to_listing(
            "ep",
            "Inbox",
            RemoteEntry {
                name: bad_name.to_owned(),
                size: None,
                modified: None,
                is_dir: false,
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, MeetingTransportError::InvalidRemoteName { .. }),
            "{bad_name:?} gave {error:?}"
        );
    }
    for bad_path in ["/abs", "Inbox/../Drafts", "bad\u{1f}path"] {
        let error = remote_entry_to_listing(
            "ep",
            bad_path,
            RemoteEntry {
                name: "ok.docx".to_owned(),
                size: None,
                modified: None,
                is_dir: false,
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            MeetingTransportError::InvalidRemotePath { .. }
        ));
    }

    let overflow = remote_entry_to_listing(
        "ep",
        "Inbox",
        RemoteEntry {
            name: "huge.bin".to_owned(),
            size: Some(u64::MAX),
            modified: None,
            is_dir: false,
        },
    )
    .unwrap_err();
    assert!(matches!(
        overflow,
        MeetingTransportError::EntrySizeOverflow { .. }
    ));
}

struct InMemoryTransport {
    endpoint_id: String,
    files: HashMap<(String, String), Vec<u8>>,
    mtimes: HashMap<(String, String), String>,
}

impl MeetingTransport for InMemoryTransport {
    fn endpoint_id(&self) -> &str {
        &self.endpoint_id
    }

    fn source_kind(&self) -> &str {
        "remote"
    }

    fn list_dir(
        &self,
        remote_path: &str,
    ) -> Result<Vec<MeetingListingEntry>, MeetingTransportError> {
        // Exercise the shared conversion path from glue-shaped entries.
        let mut entries = Vec::new();
        for ((path, name), content) in &self.files {
            if path != remote_path {
                continue;
            }
            let remote = RemoteEntry {
                name: name.clone(),
                size: Some(content.len() as u64),
                modified: self
                    .mtimes
                    .get(&(path.clone(), name.clone()))
                    .map(|value| utc(value)),
                is_dir: false,
            };
            entries.push(MeetingListingEntry::from_remote_entry(
                &self.endpoint_id,
                path,
                remote,
            )?);
        }
        if remote_path == "Inbox" {
            entries.push(MeetingListingEntry::from_remote_entry(
                &self.endpoint_id,
                remote_path,
                RemoteEntry {
                    name: "Drafts".to_owned(),
                    size: None,
                    modified: None,
                    is_dir: true,
                },
            )?);
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(entries)
    }

    fn metadata(&self, remote_path: &str) -> Result<RemoteMetadata, MeetingTransportError> {
        let (path, name) = remote_path.rsplit_once('/').ok_or_else(|| {
            MeetingTransportError::InvalidRemotePath {
                path: remote_path.to_owned(),
            }
        })?;
        let content = self
            .files
            .get(&(path.to_owned(), name.to_owned()))
            .ok_or_else(|| MeetingTransportError::NotFound {
                path: remote_path.to_owned(),
            })?;
        Ok(RemoteMetadata {
            size: Some(content.len() as u64),
            modified: self
                .mtimes
                .get(&(path.to_owned(), name.to_owned()))
                .map(|value| utc(value)),
        })
    }

    fn download(
        &self,
        remote_path: &str,
        destination: &Path,
        options: &DownloadOptions,
    ) -> Result<DownloadOutcome, MeetingTransportError> {
        let _ = options;
        let (path, name) = remote_path.rsplit_once('/').ok_or_else(|| {
            MeetingTransportError::InvalidRemotePath {
                path: remote_path.to_owned(),
            }
        })?;
        let content = self
            .files
            .get(&(path.to_owned(), name.to_owned()))
            .ok_or_else(|| {
                MeetingTransportError::Transport(TransportError::Timeout {
                    context: format!("fake download {remote_path}"),
                })
            })?;
        fs::write(destination, content).unwrap();
        Ok(DownloadOutcome {
            path: destination.to_path_buf(),
            status: DownloadStatus::Downloaded,
            size: content.len() as u64,
            sha256: glue_3gpp::sha256_hex_bytes(content),
        })
    }
}

#[test]
fn trait_is_object_safe_and_fake_transport_feeds_manifest() {
    let mut files = HashMap::new();
    files.insert(
        ("Inbox/Drafts".to_owned(), "a.docx".to_owned()),
        b"a".to_vec(),
    );
    files.insert(
        ("Inbox/Drafts".to_owned(), "b.docx".to_owned()),
        b"bb".to_vec(),
    );
    let mut mtimes = HashMap::new();
    mtimes.insert(
        ("Inbox/Drafts".to_owned(), "a.docx".to_owned()),
        "2026-10-16T14:37:00Z".to_owned(),
    );
    let transport: Box<dyn MeetingTransport> = Box::new(InMemoryTransport {
        endpoint_id: "ftp://fake:21/SA3".to_owned(),
        files,
        mtimes,
    });

    let entries = transport.list_dir("Inbox/Drafts").unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries
        .iter()
        .all(|entry| entry.endpoint_id == "ftp://fake:21/SA3"));
    let manifest_entries = transport.list_manifest_entries("Inbox/Drafts").unwrap();
    assert_eq!(
        manifest_entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.size))
            .collect::<Vec<_>>(),
        vec![("a.docx", Some(1)), ("b.docx", Some(2))]
    );
    assert_eq!(
        manifest_entries[0].mtime.as_deref(),
        Some("2026-10-16T14:37:00")
    );

    // Directories from listings are filtered out of the manifest listing.
    let inbox_entries = transport.list_dir("Inbox").unwrap();
    assert_eq!(inbox_entries.len(), 1);
    assert!(inbox_entries[0].is_dir);
    assert!(transport.list_manifest_entries("Inbox").unwrap().is_empty());

    let diff = diff_manifest(&[], &manifest_entries);
    assert_eq!(diff.new.len(), 2);

    let temp = tempdir().unwrap();
    let dest = temp.path().join("a.docx");
    let outcome = transport
        .download("Inbox/Drafts/a.docx", &dest, &DownloadOptions::default())
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(outcome.sha256, glue_3gpp::sha256_hex_bytes(b"a"));
    assert_eq!(fs::read(&dest).unwrap(), b"a");

    // Error mapping: wrapped shared transient errors keep retryability.
    let error = transport
        .download(
            "Inbox/Drafts/missing.docx",
            &dest,
            &DownloadOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        MeetingTransportError::Transport(TransportError::Timeout { .. })
    ));
    assert!(error.is_retryable());
    assert!(!error.to_string().contains(SECRET));
}

// ---------------------------------------------------------------------------
// Local transport
// ---------------------------------------------------------------------------

fn local_tree() -> tempfile::TempDir {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("Inbox/Drafts")).unwrap();
    fs::write(root.join("Inbox/Drafts/a.docx"), b"abc").unwrap();
    fs::write(root.join("Inbox/Drafts/b.txt"), b"bbbb").unwrap();
    fs::write(root.join("Inbox/final.zip"), b"zip").unwrap();
    set_mtime(
        &root.join("Inbox/Drafts/a.docx"),
        utc("2026-10-16T14:37:00Z"),
    );
    dir
}

#[test]
fn local_transport_lists_and_downloads_with_bounds_and_options() {
    let tree = local_tree();
    let root = tree.path();
    let local = source("local", "ftp", "ignored", root.to_str().unwrap());
    let transport = NativeMeetingTransport::from_source(&local).unwrap();
    assert_eq!(transport.source_kind(), "local");
    assert_eq!(
        transport.endpoint_id(),
        source("local", "ftp", "ignored", root.to_str().unwrap()).endpoint_id()
    );

    let root_entries = transport.list_dir("").unwrap();
    assert_eq!(root_entries.len(), 1);
    assert_eq!(root_entries[0].name, "Inbox");
    assert!(root_entries[0].is_dir);
    assert_eq!(root_entries[0].path, "");

    let entries = transport.list_dir("Inbox/Drafts/").unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["a.docx", "b.txt"]
    );
    assert!(entries.iter().all(|entry| !entry.is_dir));
    assert!(entries.iter().all(|entry| entry.path == "Inbox/Drafts"));
    assert_eq!(entries[0].size, Some(3));
    assert_eq!(entries[0].mtime.as_deref(), Some("2026-10-16T14:37:00"));
    assert_eq!(entries[1].size, Some(4));

    let manifest = transport.list_manifest_entries("Inbox/Drafts").unwrap();
    assert_eq!(manifest.len(), 2);
    assert_eq!(manifest[0].name, "a.docx");

    let metadata = transport.metadata("Inbox/Drafts/a.docx").unwrap();
    assert_eq!(metadata.size, Some(3));
    assert_eq!(metadata.modified, Some(utc("2026-10-16T14:37:00Z")));

    let out = tempdir().unwrap();
    let dest = out.path().join("nested/a.docx");
    let outcome = transport
        .download("Inbox/Drafts/a.docx", &dest, &DownloadOptions::default())
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(outcome.path, dest);
    assert_eq!(outcome.size, 3);
    assert_eq!(outcome.sha256, glue_3gpp::sha256_hex_bytes(b"abc"));
    assert_eq!(fs::read(&dest).unwrap(), b"abc");
    assert!(!has_local_temp(dest.parent().unwrap()));

    // Unchanged destination (matching size and mtime) is skipped, then force
    // re-downloads.
    set_mtime(&dest, utc("2026-10-16T14:37:00Z"));
    let skipped = transport
        .download("Inbox/Drafts/a.docx", &dest, &DownloadOptions::default())
        .unwrap();
    assert_eq!(
        skipped.status,
        DownloadStatus::Skipped {
            reason: SkipReason::Unchanged
        }
    );
    let forced = transport
        .download(
            "Inbox/Drafts/a.docx",
            &dest,
            &DownloadOptions {
                force: true,
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(forced.status, DownloadStatus::Downloaded);

    // Matching expected hash skips without touching content.
    let hash_skip = transport
        .download(
            "Inbox/Drafts/a.docx",
            &dest,
            &DownloadOptions {
                expected_sha256: Some(glue_3gpp::sha256_hex_bytes(b"abc")),
                ..DownloadOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        hash_skip.status,
        DownloadStatus::Skipped {
            reason: SkipReason::HashMatch
        }
    );

    // Invalid expected hash is rejected before touching the destination.
    let invalid = transport
        .download(
            "Inbox/Drafts/a.docx",
            &dest,
            &DownloadOptions {
                expected_sha256: Some("not-a-sha256".to_owned()),
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(
        invalid,
        MeetingTransportError::Transport(TransportError::InvalidOptions(_))
    ));

    // Missing/wrong expected hash fails with a mismatch and leaves dest intact.
    let mismatch_dest = out.path().join("mismatch.docx");
    let mismatch = transport
        .download(
            "Inbox/Drafts/a.docx",
            &mismatch_dest,
            &DownloadOptions {
                expected_sha256: Some("0".repeat(64)),
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(
        mismatch,
        MeetingTransportError::Transport(TransportError::HashMismatch { .. })
    ));
    assert!(!mismatch_dest.exists());
    assert!(!has_local_temp(out.path()));

    // Bounded per-call download.
    let bounded_dest = out.path().join("bounded/a.docx");
    let too_large = transport
        .download(
            "Inbox/Drafts/a.docx",
            &bounded_dest,
            &DownloadOptions {
                max_bytes: Some(2),
                ..DownloadOptions::default()
            },
        )
        .unwrap_err();
    assert!(matches!(
        too_large,
        MeetingTransportError::Transport(TransportError::TooLarge { limit: 2, .. })
    ));
    assert!(!bounded_dest.exists());

    // Bounded config download and bounded listing.
    let small = LocalMeetingTransport::with_limits(root, "ep", 2, 1).unwrap();
    let too_large = small
        .download(
            "Inbox/Drafts/a.docx",
            &bounded_dest,
            &DownloadOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(
        too_large,
        MeetingTransportError::Transport(TransportError::TooLarge { limit: 2, .. })
    ));
    let too_many = small.list_dir("Inbox/Drafts").unwrap_err();
    assert!(matches!(
        too_many,
        MeetingTransportError::Transport(TransportError::ListingTooLarge { limit: 1 })
    ));

    // Destination directory is rejected like the native transport.
    let dir_dest = transport
        .download(
            "Inbox/Drafts/a.docx",
            out.path(),
            &DownloadOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(
        dir_dest,
        MeetingTransportError::Transport(TransportError::InvalidDestination(_))
    ));

    // Empty/root download paths are rejected.
    assert!(matches!(
        transport.download("", &dest, &DownloadOptions::default()),
        Err(MeetingTransportError::InvalidRemotePath { .. })
    ));
}

#[test]
fn local_transport_rejects_traversal_symlinks_and_missing() {
    let tree = local_tree();
    let root = tree.path();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
    let out = tempdir().unwrap();
    let dest = out.path().join("secret.txt");

    let transport = LocalMeetingTransport::new(root, "local://root").unwrap();

    for bad in [
        "../outside",
        "Inbox/../../etc/passwd",
        "/etc/passwd",
        "Inbox/../Inbox",
    ] {
        let error = transport.list_dir(bad).unwrap_err();
        assert!(
            matches!(error, MeetingTransportError::InvalidRemotePath { .. }),
            "{bad:?} gave {error:?}"
        );
        let error = transport
            .download(bad, &dest, &DownloadOptions::default())
            .unwrap_err();
        assert!(matches!(
            error,
            MeetingTransportError::InvalidRemotePath { .. }
        ));
        assert!(!dest.exists());
    }

    let missing = transport
        .download(
            "Inbox/Drafts/missing.docx",
            &dest,
            &DownloadOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(missing, MeetingTransportError::NotFound { .. }));
    assert!(!dest.exists());
    assert!(matches!(
        transport.list_dir("Missing"),
        Err(MeetingTransportError::NotFound { .. })
    ));
    assert!(matches!(
        transport.metadata("Missing/file.txt"),
        Err(MeetingTransportError::NotFound { .. })
    ));
    assert!(matches!(
        transport.list_dir("Inbox/final.zip"),
        Err(MeetingTransportError::NotDirectory { .. })
    ));
    let dir_download = transport
        .download("Inbox", &dest, &DownloadOptions::default())
        .unwrap_err();
    assert!(matches!(
        dir_download,
        MeetingTransportError::NotRegularFile { .. }
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(outside.path(), root.join("escape_dir")).unwrap();
        symlink(root.join("Inbox/final.zip"), root.join("internal_link.zip")).unwrap();
        symlink(outside.path().join("secret.txt"), root.join("leak.txt")).unwrap();

        let escape = transport.list_dir("escape_dir").unwrap_err();
        assert!(matches!(escape, MeetingTransportError::PathEscape { .. }));
        let escape = transport
            .download("escape_dir/secret.txt", &dest, &DownloadOptions::default())
            .unwrap_err();
        assert!(matches!(escape, MeetingTransportError::PathEscape { .. }));
        let escape = transport.metadata("escape_dir/secret.txt").unwrap_err();
        assert!(matches!(escape, MeetingTransportError::PathEscape { .. }));

        let leak = transport
            .download("leak.txt", &dest, &DownloadOptions::default())
            .unwrap_err();
        assert!(matches!(leak, MeetingTransportError::PathEscape { .. }));
        let internal = transport
            .download("internal_link.zip", &dest, &DownloadOptions::default())
            .unwrap_err();
        assert!(matches!(
            internal,
            MeetingTransportError::NotRegularFile { .. }
        ));
        assert!(!dest.exists());

        // Listings skip symlinks entirely, even symlinks pointing inside root.
        let root_entries = transport.list_dir("").unwrap();
        assert_eq!(
            root_entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Inbox"]
        );
    }
}

// ---------------------------------------------------------------------------
// Loopback native HTTP integration
// ---------------------------------------------------------------------------

#[test]
fn native_http_transport_lists_metadata_downloads_and_maps_errors() {
    let server = FakeHttp::start().unwrap();
    let http_source = source("remote", "https", "archive.example.test", "/Meetings/SA3");
    let mut config = MeetingTransportConfig::from_source(&http_source, None).unwrap();
    assert_eq!(
        config.endpoint,
        MeetingEndpoint::Http {
            base_url: "https://archive.example.test/Meetings/SA3".to_owned(),
        }
    );
    config.endpoint = MeetingEndpoint::Http {
        base_url: format!("http://127.0.0.1:{}/Meetings/SA3", server.port()),
    };
    config.timeout = Duration::from_secs(2);
    config.retry = RetryPolicy {
        max_attempts: 1,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
        multiplier: 2.0,
    };
    let transport = NativeMeetingTransport::new(config).unwrap();
    assert_eq!(server.requests().len(), 0, "construction must not connect");

    let entries = transport.list_dir("Inbox").unwrap();
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, vec!["a.docx", "Sub"]);
    assert!(!entries[0].is_dir);
    assert!(entries[1].is_dir);
    assert!(entries.iter().all(|entry| entry.path == "Inbox"));
    assert!(entries
        .iter()
        .all(|entry| entry.endpoint_id == "https://archive.example.test:443/Meetings/SA3"));
    let manifest = transport.list_manifest_entries("Inbox").unwrap();
    assert_eq!(manifest.len(), 1);
    assert_eq!(manifest[0].name, "a.docx");

    let metadata = transport.metadata("Inbox/a.docx").unwrap();
    assert_eq!(metadata.size, Some(5));
    assert_eq!(metadata.modified, Some(utc("2026-01-02T03:04:05Z")));

    let out = tempdir().unwrap();
    let dest = out.path().join("a.docx");
    let outcome = transport
        .download("Inbox/a.docx", &dest, &DownloadOptions::default())
        .unwrap();
    assert_eq!(outcome.status, DownloadStatus::Downloaded);
    assert_eq!(outcome.size, 5);
    assert_eq!(outcome.sha256, HELLO_SHA);
    assert_eq!(fs::read(&dest).unwrap(), b"hello");
    assert_eq!(server.request_count("GET", "/Meetings/SA3/Inbox/"), 2);
    assert_eq!(server.request_count("GET", "/Meetings/SA3/Inbox/a.docx"), 1);
    assert_eq!(
        server.request_count("HEAD", "/Meetings/SA3/Inbox/a.docx"),
        1
    );

    let missing = transport
        .download(
            "Inbox/missing.docx",
            &out.path().join("missing.docx"),
            &DownloadOptions::default(),
        )
        .unwrap_err();
    match &missing {
        MeetingTransportError::Transport(TransportError::PermanentStatus { status, .. }) => {
            assert_eq!(*status, Some(404));
        }
        other => panic!("expected permanent 404, got {other:?}"),
    }
    assert!(!missing.is_retryable());

    let invalid = transport
        .download(
            "../escape.docx",
            &out.path().join("escape.docx"),
            &DownloadOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(
        invalid,
        MeetingTransportError::InvalidRemotePath { .. }
    ));
    assert!(transport.list_dir("/absolute").is_err());
}

// ---------------------------------------------------------------------------
// Minimal loopback HTTP server for deterministic offline tests
// ---------------------------------------------------------------------------

struct FakeHttp {
    addr: SocketAddr,
    inner: Arc<FakeHttpInner>,
    accept_thread: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

struct FakeHttpInner {
    stop: AtomicBool,
    requests: Mutex<Vec<(String, String)>>,
}

impl FakeHttp {
    fn start() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let inner = Arc::new(FakeHttpInner {
            stop: AtomicBool::new(false),
            requests: Mutex::new(Vec::new()),
        });
        let workers = Arc::new(Mutex::new(Vec::new()));
        let accept_inner = Arc::clone(&inner);
        let accept_workers = Arc::clone(&workers);
        let accept_thread = thread::spawn(move || {
            while !accept_inner.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let worker_inner = Arc::clone(&accept_inner);
                        if let Ok(handle) = thread::Builder::new()
                            .name("fake-http-worker".to_owned())
                            .spawn(move || serve_http(stream, worker_inner))
                        {
                            accept_workers.lock().unwrap().push(handle);
                        }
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
            workers,
        })
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.inner.requests.lock().unwrap().clone()
    }

    fn request_count(&self, method: &str, path: &str) -> usize {
        self.requests()
            .iter()
            .filter(|(request_method, target)| request_method == method && target.as_str() == path)
            .count()
    }
}

impl Drop for FakeHttp {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let workers: Vec<JoinHandle<()>> = {
            let mut guard = self.workers.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        for handle in workers {
            let _ = handle.join();
        }
    }
}

fn serve_http(mut stream: TcpStream, inner: Arc<FakeHttpInner>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let mut raw = Vec::new();
    let mut buffer = [0u8; 512];
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if inner.stop.load(Ordering::SeqCst) {
            return;
        }
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&buffer[..read]);
                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => return,
        }
    }
    let request = String::from_utf8_lossy(&raw);
    let mut lines = request.lines();
    let Some(first_line) = lines.next() else {
        return;
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("").to_owned();
    inner
        .requests
        .lock()
        .unwrap()
        .push((method.clone(), target.clone()));

    let (status, reason, body, last_modified): (u16, &str, Vec<u8>, Option<&str>) =
        match (method.as_str(), target.as_str()) {
            ("GET", "/Meetings/SA3/Inbox/") => (
                200,
                "OK",
                br#"<html><body><a href="a.docx">a.docx</a><a href="Sub/">Sub</a></body></html>"#
                    .to_vec(),
                None,
            ),
            ("GET" | "HEAD", "/Meetings/SA3/Inbox/a.docx") => (
                200,
                "OK",
                b"hello".to_vec(),
                Some("Fri, 02 Jan 2026 03:04:05 GMT"),
            ),
            _ => (404, "Not Found", b"not found".to_vec(), None),
        };
    let mut headers = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(last_modified) = last_modified {
        headers.push_str(&format!("Last-Modified: {last_modified}\r\n"));
    }
    headers.push_str("\r\n");
    let _ = stream.write_all(headers.as_bytes());
    if method != "HEAD" {
        let _ = stream.write_all(&body);
    }
    let _ = stream.flush();
}
