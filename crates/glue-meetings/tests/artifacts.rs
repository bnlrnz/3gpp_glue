//! Offline tests for the Mirko artifact service (S6-28): metadata/list,
//! bounded blob streaming/reads, safe materialization, allow-listed open and
//! safe upload/import handling.
//!
//! Every test creates a temporary portable meeting folder with the real
//! embedded migrations and synthetic blobs; no network, real meeting data,
//! external process or OS opener is used.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use glue_meetings::artifacts::{
    ensure_cached_file, get_artifact, import_uploaded_file, infer_media_type, list_artifacts,
    materialize_artifact, open_artifact, open_artifact_stream, read_artifact_bytes,
    read_artifact_range, sanitize_upload_filename, save_upload, sha256_hex, ArtifactAvailability,
    ArtifactError, ArtifactListQuery, ArtifactMetadata, ArtifactOpenMode, ArtifactOpenOutcome,
    ArtifactOpenRequest, ArtifactOpenService, ArtifactReadOptions, ArtifactService,
    MaterializeMode, MaterializeRequest, MaterializeRoot, UploadOptions, UploadedArtifact,
    ALLOWED_OPEN_EXTENSIONS, ALLOWED_OPEN_KINDS, ALLOWED_OPEN_ROOTS, DEFAULT_ARTIFACT_CHUNK_SIZE,
    DEFAULT_MAX_ARTIFACT_READ_BYTES, DEFAULT_MAX_UPLOAD_BYTES, MAX_ARTIFACT_CHUNK_SIZE,
    OPEN_UNAVAILABLE_HEADLESS, OPEN_UNAVAILABLE_MISSING_BLOB,
};
use glue_meetings::blobs::{materialize_relative_symlink, write_contained_file_private, BlobStore};
use glue_meetings::folder::MeetingFolder;
use rusqlite::params;
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

const DOCX_BYTES: &[u8] = b"synthetic docx bytes for S6-28 artifact tests";
const PDF_BYTES: &[u8] = b"%PDF-1.4\nsynthetic pdf for S6-28\n";
const HTML_BYTES: &[u8] = b"<html><body>synthetic agenda S6-28</body></html>";
const TXT_BYTES: &[u8] = b"synthetic text for unsafe symlink blob";

fn minimal_config() -> Value {
    json!({
        "schema_version": 1,
        "meeting": {
            "id": "SA3#900",
            "title": "SA3#900 Synthetic Fictional Meeting",
            "timezone": "UTC",
            "days": ["2026-10-16"],
            "tdoc_series_prefix": "S3-26"
        },
        "source": {
            "kind": "local",
            "protocol": "ftp",
            "host": "ftp.example.invalid",
            "port": 21,
            "base_path": "/Meetings_3GPP_SYNC/SA3",
            "username": "anonymous"
        }
    })
}

struct Fixture {
    temp: TempDir,
    folder: MeetingFolder,
}

impl Fixture {
    fn root(&self) -> &Path {
        self.folder.root()
    }

    fn service(&self) -> ArtifactService<'_> {
        ArtifactService::new(&self.folder)
    }
}

fn add_blob(folder: &MeetingFolder, bytes: &[u8]) -> String {
    let blobs = BlobStore::new(folder.blobs_dir());
    let info = blobs.add_bytes(bytes).expect("add synthetic blob");
    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("connect db");
    conn.execute(
        "INSERT INTO blob(hash, size) VALUES (?1, ?2)",
        params![info.hash, info.size as i64],
    )
    .expect("insert blob row");
    info.hash
}

#[allow(clippy::too_many_arguments)]
fn insert_artifact(
    folder: &MeetingFolder,
    id: i64,
    kind: &str,
    logical_path: &str,
    filename: &str,
    tdoc_number: Option<&str>,
    blob_hash: Option<&str>,
    remote_size: Option<i64>,
    is_ephemeral: bool,
    status: &str,
    raw_meta: Option<&str>,
) {
    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("connect db");
    conn.execute(
        "INSERT INTO artifact(\
            id, kind, logical_path, filename, tdoc_number, blob_hash, remote_size, \
            remote_mtime, first_seen_at, last_seen_at, source_kind, endpoint_id, \
            is_ephemeral, status, raw_meta\
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '2026-10-16T10:00:00.000Z', \
            '2026-10-16T12:00:00.000Z', '2026-10-16T12:00:00.000Z', 'ftp', \
            'ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3', ?8, ?9, ?10)",
        params![
            id,
            kind,
            logical_path,
            filename,
            tdoc_number,
            blob_hash,
            remote_size,
            if is_ephemeral { 1_i64 } else { 0_i64 },
            status,
            raw_meta,
        ],
    )
    .expect("insert artifact row");
}

fn fixture() -> Fixture {
    let temp = tempdir().expect("tempdir");
    let folder = MeetingFolder::create(temp.path().join("SA3-900"), minimal_config())
        .expect("create portable meeting folder");
    let db = folder.open_db().expect("open db");
    let conn = db.connect().expect("connect db");
    conn.execute(
        "INSERT INTO tdoc(tdoc_number, title, first_seen_at, last_seen_at) \
         VALUES ('S3-269001', 'Synthetic CR', '2026-10-16T12:00:00.000Z', \
         '2026-10-16T12:00:00.000Z')",
        [],
    )
    .expect("insert tdoc");

    let docx_hash = add_blob(&folder, DOCX_BYTES);
    let pdf_hash = add_blob(&folder, PDF_BYTES);
    let _html_hash = add_blob(&folder, HTML_BYTES);

    let missing_hash = sha256_hex(b"missing blob content");
    conn.execute(
        "INSERT INTO blob(hash, size) VALUES (?1, 20)",
        params![missing_hash],
    )
    .expect("insert missing blob row");

    let corrupt_hash = sha256_hex(b"expected corrupt content");
    conn.execute(
        "INSERT INTO blob(hash, size) VALUES (?1, 16)",
        params![corrupt_hash],
    )
    .expect("insert corrupt blob row");
    fs::write(folder.blobs_dir().join(&corrupt_hash), b"corrupted bytes")
        .expect("write corrupt blob file");

    let unsafe_hash = sha256_hex(TXT_BYTES);
    conn.execute(
        "INSERT INTO blob(hash, size) VALUES (?1, ?2)",
        params![unsafe_hash, TXT_BYTES.len() as i64],
    )
    .expect("insert symlink blob row");
    let outside = temp.path().join("outside-secret.txt");
    fs::write(&outside, b"outside secret").expect("write outside file");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, folder.blobs_dir().join(&unsafe_hash))
        .expect("create symlink blob");

    insert_artifact(
        &folder,
        1,
        "inbox_document",
        "Inbox/S3-269001.docx",
        "S3-269001.docx",
        Some("S3-269001"),
        Some(&docx_hash),
        Some(999),
        false,
        "present",
        Some("{\"remote_path\":\"Inbox/S3-269001.docx\",\"raw\":\"S3-269001.docx\"}"),
    );
    insert_artifact(
        &folder,
        2,
        "working_draft",
        "Inbox/Drafts/draft_S3-269001-r1.pdf",
        "draft_S3-269001-r1.pdf",
        Some("S3-269001"),
        Some(&pdf_hash),
        Some(777),
        true,
        "present",
        Some("not-json"),
    );
    insert_artifact(
        &folder,
        3,
        "allocation_excel",
        "S3-26_meeting_allocation.xlsx",
        "S3-26_meeting_allocation.xlsx",
        None,
        None,
        Some(456),
        false,
        "remote",
        None,
    );
    insert_artifact(
        &folder,
        4,
        "agenda_html",
        "AgendaWithTdocAllocation_2026-10-16_14h37.htm",
        "AgendaWithTdocAllocation_2026-10-16_14h37.htm",
        None,
        None,
        Some(789),
        false,
        "failed",
        None,
    );
    insert_artifact(
        &folder,
        5,
        "inbox_document",
        "Inbox/missing.pdf",
        "missing.pdf",
        Some("S3-269001"),
        Some(&missing_hash),
        Some(123),
        false,
        "present",
        None,
    );
    insert_artifact(
        &folder,
        6,
        "inbox_document",
        "Inbox/corrupt.pdf",
        "corrupt.pdf",
        Some("S3-269001"),
        Some(&corrupt_hash),
        Some(456),
        false,
        "present",
        None,
    );
    insert_artifact(
        &folder,
        7,
        "remote_file",
        "Inbox/unsafe.txt",
        "unsafe.txt",
        None,
        Some(&unsafe_hash),
        Some(789),
        false,
        "present",
        None,
    );
    insert_artifact(
        &folder,
        8,
        "remote_file",
        "../escape.txt",
        "escape.txt",
        None,
        Some(&docx_hash),
        Some(999),
        false,
        "present",
        None,
    );
    insert_artifact(
        &folder,
        9,
        "custom_kind",
        "Inbox/custom.txt",
        "custom.txt",
        None,
        None,
        None,
        false,
        "missing",
        None,
    );
    insert_artifact(
        &folder,
        10,
        "remote_file",
        "Inbox/script.sh",
        "script.sh",
        None,
        None,
        None,
        false,
        "remote",
        None,
    );

    Fixture { temp, folder }
}

fn temporary_entries(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".artifact.")
                || name.starts_with(".link.")
                || name.starts_with(".blob.")
                || name.ends_with(".tmp")
            {
                found.push(path.clone());
            }
            if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                stack.push(path);
            }
        }
    }
    found
}

#[cfg(unix)]
fn assert_mode_0600(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "expected 0600 for {}", path.display());
}

fn assert_unsafe(result: Result<impl std::fmt::Debug, ArtifactError>, label: &str) {
    match result {
        Err(ArtifactError::UnsafePath { .. }) => {}
        other => panic!("{label}: expected UnsafePath, got {other:?}"),
    }
}

#[test]
fn metadata_list_filters_order_media_types_and_availability() {
    let fixture = fixture();
    let service = fixture.service();
    let docx_hash = sha256_hex(DOCX_BYTES);
    let pdf_hash = sha256_hex(PDF_BYTES);

    let all = service
        .list(&ArtifactListQuery::default())
        .expect("list artifacts");
    let paths: Vec<&str> = all.iter().map(|item| item.logical_path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "../escape.txt",
            "AgendaWithTdocAllocation_2026-10-16_14h37.htm",
            "Inbox/Drafts/draft_S3-269001-r1.pdf",
            "Inbox/S3-269001.docx",
            "Inbox/corrupt.pdf",
            "Inbox/custom.txt",
            "Inbox/missing.pdf",
            "Inbox/script.sh",
            "Inbox/unsafe.txt",
            "S3-26_meeting_allocation.xlsx",
        ]
    );
    let ids: Vec<i64> = all.iter().map(|item| item.id).collect();
    assert_eq!(ids, vec![8, 4, 2, 1, 6, 9, 5, 10, 7, 3]);

    let docx = all.iter().find(|item| item.id == 1).expect("docx artifact");
    assert_eq!(docx.kind, "inbox_document");
    assert_eq!(docx.filename, "S3-269001.docx");
    assert_eq!(docx.tdoc_number.as_deref(), Some("S3-269001"));
    assert_eq!(docx.blob_hash.as_deref(), Some(docx_hash.as_str()));
    assert_eq!(docx.remote_size, Some(999));
    assert_eq!(
        docx.remote_mtime.as_deref(),
        Some("2026-10-16T10:00:00.000Z")
    );
    assert_eq!(docx.source_kind, "ftp");
    assert_eq!(
        docx.endpoint_id.as_deref(),
        Some("ftp://ftp.example.invalid:21/Meetings_3GPP_SYNC/SA3")
    );
    assert!(!docx.is_ephemeral);
    assert_eq!(docx.status, "present");
    assert_eq!(
        docx.raw_meta,
        Some(json!({"remote_path": "Inbox/S3-269001.docx", "raw": "S3-269001.docx"}))
    );
    assert_eq!(docx.availability, ArtifactAvailability::Available);
    assert!(docx.blob_verified);
    assert_eq!(docx.blob_size, Some(DOCX_BYTES.len() as u64));
    assert_eq!(docx.size, Some(DOCX_BYTES.len() as u64));
    assert_eq!(
        docx.media_type,
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    );
    assert_eq!(docx.content_type, docx.media_type);

    let draft = all
        .iter()
        .find(|item| item.id == 2)
        .expect("draft artifact");
    assert_eq!(draft.availability, ArtifactAvailability::Available);
    assert!(draft.is_ephemeral);
    assert_eq!(draft.raw_meta, Some(Value::String("not-json".to_owned())));
    assert_eq!(draft.blob_hash.as_deref(), Some(pdf_hash.as_str()));
    assert_eq!(draft.media_type, "application/pdf");
    assert_eq!(draft.size, Some(PDF_BYTES.len() as u64));

    let remote = all
        .iter()
        .find(|item| item.id == 3)
        .expect("remote artifact");
    assert_eq!(remote.availability, ArtifactAvailability::Remote);
    assert_eq!(remote.blob_hash, None);
    assert_eq!(remote.blob_size, None);
    assert!(!remote.blob_verified);
    assert_eq!(remote.size, Some(456));
    assert_eq!(
        remote.media_type,
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
    );

    let failed = all
        .iter()
        .find(|item| item.id == 4)
        .expect("failed artifact");
    assert_eq!(failed.availability, ArtifactAvailability::Failed);
    assert_eq!(failed.size, Some(789));
    assert_eq!(failed.media_type, "text/html");

    let missing = all
        .iter()
        .find(|item| item.id == 5)
        .expect("missing artifact");
    assert_eq!(missing.availability, ArtifactAvailability::MissingBlob);
    assert_eq!(missing.blob_size, None);
    assert!(!missing.blob_verified);
    assert_eq!(missing.size, Some(123));

    let corrupt = all
        .iter()
        .find(|item| item.id == 6)
        .expect("corrupt artifact");
    assert_eq!(corrupt.availability, ArtifactAvailability::CorruptBlob);
    assert_eq!(corrupt.blob_size, Some(b"corrupted bytes".len() as u64));
    assert!(!corrupt.blob_verified);

    let unsafe_blob = all
        .iter()
        .find(|item| item.id == 7)
        .expect("unsafe artifact");
    assert_eq!(unsafe_blob.availability, ArtifactAvailability::Unsafe);
    assert_eq!(unsafe_blob.blob_size, None);
    assert!(!unsafe_blob.blob_verified);

    let custom = all
        .iter()
        .find(|item| item.id == 9)
        .expect("custom artifact");
    assert_eq!(custom.availability, ArtifactAvailability::Unavailable);

    let script = all
        .iter()
        .find(|item| item.id == 10)
        .expect("script artifact");
    assert_eq!(script.availability, ArtifactAvailability::Remote);

    // Typed get by id.
    assert_eq!(service.get(1).expect("get 1"), docx.clone());
    match service.get(9999).expect_err("missing artifact") {
        ArtifactError::NotFound { kind, id } => {
            assert_eq!(kind, "artifact");
            assert_eq!(id, "9999");
        }
        other => panic!("expected NotFound, got {other:?}"),
    }

    // Filters and deterministic order.
    let by_tdoc = service
        .list(&ArtifactListQuery {
            tdoc_number: Some("S3-269001".to_owned()),
            ..ArtifactListQuery::default()
        })
        .expect("list by tdoc");
    assert_eq!(
        by_tdoc.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![2, 1, 6, 5]
    );

    let drafts = service
        .list(&ArtifactListQuery {
            draft: Some(true),
            ..ArtifactListQuery::default()
        })
        .expect("list drafts");
    assert_eq!(
        drafts.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![2]
    );

    let non_drafts = service
        .list(&ArtifactListQuery {
            draft: Some(false),
            ..ArtifactListQuery::default()
        })
        .expect("list non-drafts");
    assert_eq!(non_drafts.len(), 9);
    assert!(non_drafts.iter().all(|item| item.kind != "working_draft"));

    let kind = service
        .list(&ArtifactListQuery {
            kind: Some("inbox_document".to_owned()),
            ..ArtifactListQuery::default()
        })
        .expect("list by kind");
    assert_eq!(
        kind.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![1, 6, 5]
    );

    let status = service
        .list(&ArtifactListQuery {
            status: Some("remote".to_owned()),
            ..ArtifactListQuery::default()
        })
        .expect("list by status");
    assert_eq!(
        status.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![10, 3]
    );

    let exact = service
        .list(&ArtifactListQuery {
            logical_path: Some("Inbox/S3-269001.docx".to_owned()),
            ..ArtifactListQuery::default()
        })
        .expect("list by logical path");
    assert_eq!(
        exact.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![1]
    );

    let prefix = service
        .list(&ArtifactListQuery {
            logical_path_prefix: Some("Inbox/Drafts/".to_owned()),
            ..ArtifactListQuery::default()
        })
        .expect("list by prefix");
    assert_eq!(
        prefix.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![2]
    );

    let ephemeral = service
        .list(&ArtifactListQuery {
            is_ephemeral: Some(true),
            ..ArtifactListQuery::default()
        })
        .expect("list ephemeral");
    assert_eq!(
        ephemeral.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![2]
    );

    // Free-function wrapper.
    assert_eq!(
        list_artifacts(&fixture.folder, &ArtifactListQuery::default())
            .expect("list")
            .len(),
        10
    );
    assert_eq!(get_artifact(&fixture.folder, 2).expect("get 2").id, 2);

    // Deterministic serde round-trip.
    let encoded = serde_json::to_string(docx).expect("serialize metadata");
    assert_eq!(
        encoded,
        serde_json::to_string(docx).expect("serialize again")
    );
    let value: Value = serde_json::from_str(&encoded).expect("metadata json");
    assert_eq!(value["availability"], "available");
    assert!(value["blob_verified"].as_bool().unwrap());
    assert_eq!(value["content_type"], value["media_type"]);
    let decoded: ArtifactMetadata = serde_json::from_str(&encoded).expect("decode metadata");
    assert_eq!(&decoded, docx);

    // Sanity on public allow-list constants and media type inference.
    assert_eq!(ALLOWED_OPEN_ROOTS.len(), 4);
    assert_eq!(ALLOWED_OPEN_KINDS.len(), 5);
    assert!(ALLOWED_OPEN_EXTENSIONS.contains(&"docx"));
    assert_eq!(infer_media_type("a.pdf", None), "application/pdf");
    assert_eq!(
        infer_media_type("a.docx", None),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    );
    assert_eq!(
        infer_media_type("a.xlsx", None),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
    );
    assert_eq!(infer_media_type("a.htm", None), "text/html");
    assert_eq!(infer_media_type("a.html", None), "text/html");
    assert_eq!(infer_media_type("a.png", None), "image/png");
    assert_eq!(infer_media_type("a.gif", None), "image/gif");
    assert_eq!(infer_media_type("a.txt", None), "text/plain");
    assert_eq!(infer_media_type("a.md", None), "text/markdown");
    assert_eq!(infer_media_type("a.json", None), "application/json");
    assert_eq!(infer_media_type("a.bin", None), "application/octet-stream");
    assert_eq!(infer_media_type("noext", Some("agenda_html")), "text/html");
    assert_eq!(
        infer_media_type("noext", Some("allocation_excel")),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
    );
}

#[test]
fn blob_streaming_read_range_verification_and_errors() {
    let fixture = fixture();
    let service = fixture.service();
    let docx_hash = sha256_hex(DOCX_BYTES);

    let bytes = service
        .read_bytes(1, &ArtifactReadOptions::default())
        .expect("read artifact bytes");
    assert_eq!(bytes.bytes, DOCX_BYTES);
    assert_eq!(bytes.size, DOCX_BYTES.len() as u64);
    assert_eq!(bytes.blob_hash, docx_hash);
    assert_eq!(bytes.filename, "S3-269001.docx");
    assert_eq!(
        bytes.content_type,
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    );
    assert_eq!(bytes.content_type, bytes.media_type);
    assert!(bytes.verified);

    // Full read size bound.
    let too_small = ArtifactReadOptions {
        max_bytes: DOCX_BYTES.len() as u64 - 1,
        ..ArtifactReadOptions::default()
    };
    match service.read_bytes(1, &too_small) {
        Err(ArtifactError::TooLarge {
            artifact_id,
            hash,
            limit,
            actual,
        }) => {
            assert_eq!(artifact_id, Some(1));
            assert_eq!(hash.as_deref(), Some(docx_hash.as_str()));
            assert_eq!(limit, DOCX_BYTES.len() as u64 - 1);
            assert_eq!(actual, DOCX_BYTES.len() as u64);
        }
        other => panic!("expected TooLarge, got {other:?}"),
    }

    // Bounded chunk streaming.
    let options = ArtifactReadOptions {
        max_bytes: DEFAULT_MAX_ARTIFACT_READ_BYTES,
        chunk_size: 5,
    };
    let mut stream = service.open_stream(1, &options).expect("open stream");
    assert_eq!(stream.artifact_id(), 1);
    assert_eq!(stream.blob_hash(), docx_hash);
    assert_eq!(stream.size(), DOCX_BYTES.len() as u64);
    assert!(stream.verified());
    assert_eq!(stream.filename(), "S3-269001.docx");
    assert!(stream.content_type().contains("wordprocessingml"));
    let mut collected = Vec::new();
    let mut offsets = Vec::new();
    let mut chunk_count = 0;
    while let Some(chunk) = stream.read_chunk().expect("read chunk") {
        assert!(!chunk.data.is_empty());
        assert!(chunk.data.len() <= 5);
        offsets.push(chunk.offset);
        collected.extend_from_slice(&chunk.data);
        chunk_count += 1;
        if chunk.eof {
            assert_eq!(
                chunk.offset + chunk.data.len() as u64,
                DOCX_BYTES.len() as u64
            );
        }
    }
    assert_eq!(collected, DOCX_BYTES);
    assert_eq!(chunk_count, DOCX_BYTES.len().div_ceil(5));
    assert_eq!(offsets.first().copied(), Some(0));
    assert!(stream.read_chunk().expect("eof chunk").is_none());
    assert!(temporary_entries(fixture.root()).is_empty());

    // Range read after digest verification.
    let range = service
        .read_range(1, 3, 7, &ArtifactReadOptions::default())
        .expect("read range");
    assert_eq!(range.bytes, &DOCX_BYTES[3..10]);
    assert_eq!(range.offset, 3);
    assert_eq!(range.length, 7);
    assert_eq!(range.total_size, DOCX_BYTES.len() as u64);
    assert_eq!(range.blob_hash, docx_hash);
    assert!(range.verified);

    let zero = service
        .read_range(
            1,
            DOCX_BYTES.len() as u64,
            0,
            &ArtifactReadOptions::default(),
        )
        .expect("empty range at end");
    assert!(zero.bytes.is_empty());

    let range_limit = ArtifactReadOptions {
        max_bytes: 2,
        ..ArtifactReadOptions::default()
    };
    assert!(matches!(
        service.read_range(1, 0, 3, &range_limit),
        Err(ArtifactError::TooLarge { .. })
    ));
    assert!(matches!(
        service.read_range(1, 0, 10_000, &ArtifactReadOptions::default()),
        Err(ArtifactError::InvalidRequest(_))
    ));

    // Invalid chunk sizes.
    assert!(matches!(
        service.open_stream(
            1,
            &ArtifactReadOptions {
                chunk_size: 0,
                ..ArtifactReadOptions::default()
            }
        ),
        Err(ArtifactError::InvalidRequest(_))
    ));
    assert!(matches!(
        service.open_stream(
            1,
            &ArtifactReadOptions {
                chunk_size: MAX_ARTIFACT_CHUNK_SIZE + 1,
                ..ArtifactReadOptions::default()
            }
        ),
        Err(ArtifactError::InvalidRequest(_))
    ));

    // Missing/corrupt/unsafe/remote/unknown errors.
    assert!(matches!(
        service.read_bytes(5, &ArtifactReadOptions::default()),
        Err(ArtifactError::MissingBlob {
            artifact_id: Some(5),
            ..
        })
    ));
    assert!(matches!(
        service.open_stream(6, &ArtifactReadOptions::default()),
        Err(ArtifactError::CorruptBlob {
            artifact_id: Some(6),
            ..
        })
    ));
    assert!(matches!(
        service.read_bytes(6, &ArtifactReadOptions::default()),
        Err(ArtifactError::CorruptBlob {
            artifact_id: Some(6),
            ..
        })
    ));
    assert!(matches!(
        service.read_range(6, 0, 1, &ArtifactReadOptions::default()),
        Err(ArtifactError::CorruptBlob {
            artifact_id: Some(6),
            ..
        })
    ));
    assert!(matches!(
        service.read_bytes(7, &ArtifactReadOptions::default()),
        Err(ArtifactError::UnsafePath { .. })
    ));
    assert!(matches!(
        service.read_bytes(3, &ArtifactReadOptions::default()),
        Err(ArtifactError::MissingBlob {
            artifact_id: Some(3),
            ..
        })
    ));
    assert!(matches!(
        service.read_bytes(9999, &ArtifactReadOptions::default()),
        Err(ArtifactError::NotFound { .. })
    ));

    // Free-function wrappers.
    assert_eq!(
        read_artifact_bytes(&fixture.folder, 1, &ArtifactReadOptions::default())
            .expect("read wrapper")
            .bytes,
        DOCX_BYTES
    );
    assert_eq!(
        read_artifact_range(&fixture.folder, 1, 0, 4, &ArtifactReadOptions::default())
            .expect("range wrapper")
            .bytes,
        &DOCX_BYTES[..4]
    );
    let wrapper_stream = open_artifact_stream(&fixture.folder, 1, &ArtifactReadOptions::default())
        .expect("stream wrapper");
    drop(wrapper_stream);

    // Serde deterministic for read/stream types.
    let encoded = serde_json::to_string(&bytes).expect("serialize bytes meta");
    assert_eq!(
        encoded,
        serde_json::to_string(&bytes).expect("serialize again")
    );
    assert!(temporary_entries(fixture.root()).is_empty());

    // No leftover file descriptors pointing at the blob after stream drop.
    if fs::read_dir("/proc/self/fd").is_ok() {
        let target =
            fs::canonicalize(fixture.folder.blobs_dir().join(&docx_hash)).expect("canonical blob");
        let count_open = || {
            fds_entries()
                .into_iter()
                .filter(|entry| {
                    fs::read_link(entry)
                        .ok()
                        .and_then(|link| fs::canonicalize(link).ok())
                        .as_deref()
                        == Some(target.as_path())
                })
                .count()
        };
        let baseline = count_open();
        let held = service
            .open_stream(1, &ArtifactReadOptions::default())
            .expect("hold stream");
        assert_eq!(count_open(), baseline + 1);
        drop(held);
        assert_eq!(count_open(), baseline);
    }
}

fn fds_entries() -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir("/proc/self/fd") else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect()
}

#[test]
fn materialize_copy_symlink_containment_replace_and_errors() {
    let fixture = fixture();
    let service = fixture.service();
    let docx_hash = sha256_hex(DOCX_BYTES);
    let pdf_hash = sha256_hex(PDF_BYTES);

    // Mirror symlink with relative target.
    let linked = service
        .materialize(&MaterializeRequest::mirror_symlink(1))
        .expect("materialize mirror symlink");
    assert_eq!(linked.artifact_id, 1);
    assert_eq!(linked.root, MaterializeRoot::Mirror);
    assert_eq!(linked.mode, MaterializeMode::Symlink);
    assert_eq!(linked.relative_path, "cache/mirror/Inbox/S3-269001.docx");
    assert_eq!(linked.blob_hash, docx_hash);
    assert_eq!(linked.size, DOCX_BYTES.len() as u64);
    assert_eq!(linked.filename, "S3-269001.docx");
    assert!(!linked.reused);
    let link_path = fixture.root().join(&linked.relative_path);
    let metadata = fs::symlink_metadata(&link_path).expect("symlink metadata");
    assert!(metadata.file_type().is_symlink());
    let target = fs::read_link(&link_path).expect("read link");
    assert_eq!(
        target,
        PathBuf::from(format!("../../blobs/{docx_hash}")),
        "mirror link must be relative to the blob store"
    );
    assert_eq!(fs::read(&link_path).expect("read linked blob"), DOCX_BYTES);
    let again = service
        .materialize(&MaterializeRequest::mirror_symlink(1))
        .expect("repeat mirror symlink");
    assert!(again.reused);

    // Existing wrong symlink is atomically replaced when replace = true.
    fs::remove_file(&link_path).expect("remove link");
    #[cfg(unix)]
    std::os::unix::fs::symlink("wrong-target", &link_path).expect("write wrong symlink");
    let replaced = service
        .materialize(&MaterializeRequest::mirror_symlink(1))
        .expect("replace mirror symlink");
    assert!(!replaced.reused);
    assert_eq!(
        fs::read_link(&link_path).expect("read replaced link"),
        PathBuf::from(format!("../../blobs/{docx_hash}"))
    );

    // replace = false refuses existing links/files.
    let no_replace = MaterializeRequest {
        artifact_id: 1,
        root: MaterializeRoot::Mirror,
        relative_path: None,
        mode: MaterializeMode::Symlink,
        replace: false,
    };
    assert!(matches!(
        service.materialize(&no_replace),
        Err(ArtifactError::AlreadyExists { .. })
    ));

    // Symlink mode is only allowed under cache/mirror.
    let bad_root_symlink = MaterializeRequest {
        artifact_id: 1,
        root: MaterializeRoot::Imports,
        relative_path: Some("linked.docx".to_owned()),
        mode: MaterializeMode::Symlink,
        replace: true,
    };
    assert!(matches!(
        service.materialize(&bad_root_symlink),
        Err(ArtifactError::InvalidRequest(_))
    ));
    assert!(!fixture.root().join("imports/linked.docx").exists());

    // Copy into exports with nested relative path, mode 0600 and reuse.
    let copied = service
        .materialize(&MaterializeRequest::copy(
            1,
            MaterializeRoot::Exports,
            "reports/S3-269001.docx",
        ))
        .expect("materialize copy");
    assert_eq!(copied.root, MaterializeRoot::Exports);
    assert_eq!(copied.mode, MaterializeMode::Copy);
    assert_eq!(copied.relative_path, "exports/reports/S3-269001.docx");
    assert_eq!(copied.blob_hash, docx_hash);
    assert_eq!(copied.size, DOCX_BYTES.len() as u64);
    assert!(!copied.reused);
    let copy_path = fixture.root().join(&copied.relative_path);
    assert_eq!(fs::read(&copy_path).expect("read copy"), DOCX_BYTES);
    #[cfg(unix)]
    assert_mode_0600(&copy_path);
    let reused = service
        .materialize(&MaterializeRequest::copy(
            1,
            MaterializeRoot::Exports,
            "reports/S3-269001.docx",
        ))
        .expect("reuse copy");
    assert!(reused.reused);
    assert_eq!(fs::read(&copy_path).expect("read reused copy"), DOCX_BYTES);

    // Existing file replaced atomically when replace = true; unchanged when false.
    let overwritten = service
        .materialize(&MaterializeRequest::copy(
            2,
            MaterializeRoot::Exports,
            "reports/S3-269001.docx",
        ))
        .expect("overwrite copy");
    assert!(!overwritten.reused);
    assert_eq!(overwritten.blob_hash, pdf_hash);
    assert_eq!(
        fs::read(&copy_path).expect("read overwritten copy"),
        PDF_BYTES
    );
    #[cfg(unix)]
    assert_mode_0600(&copy_path);
    let refused = MaterializeRequest {
        artifact_id: 1,
        root: MaterializeRoot::Exports,
        relative_path: Some("reports/S3-269001.docx".to_owned()),
        mode: MaterializeMode::Copy,
        replace: false,
    };
    assert!(matches!(
        service.materialize(&refused),
        Err(ArtifactError::AlreadyExists { .. })
    ));
    assert_eq!(fs::read(&copy_path).expect("copy remains PDF"), PDF_BYTES);

    // Copy over an existing final symlink replaces the link itself, never its target.
    let outside_target = fixture.temp.path().join("outside-target.pdf");
    fs::write(&outside_target, b"outside target content").expect("write outside target");
    let final_link = fixture.root().join("exports/final-link.pdf");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_target, &final_link).expect("create final symlink");
    let replaced_link = service
        .materialize(&MaterializeRequest::copy(
            2,
            MaterializeRoot::Exports,
            "final-link.pdf",
        ))
        .expect("replace final symlink");
    assert!(!replaced_link.reused);
    let final_meta = fs::symlink_metadata(&final_link).expect("final metadata");
    assert!(final_meta.is_file() && !final_meta.file_type().is_symlink());
    assert_eq!(fs::read(&final_link).expect("final content"), PDF_BYTES);
    assert_eq!(
        fs::read(&outside_target).expect("outside untouched"),
        b"outside target content"
    );

    // Symlink parent escape is rejected and writes nothing outside the folder.
    let outside_dir = fixture.temp.path().join("outside-dir");
    fs::create_dir_all(&outside_dir).expect("create outside dir");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_dir, fixture.root().join("exports/escape"))
        .expect("create parent symlink");
    let escaped = service.materialize(&MaterializeRequest::copy(
        1,
        MaterializeRoot::Exports,
        "escape/a.docx",
    ));
    assert_unsafe(escaped, "symlink parent escape");
    assert!(!outside_dir.join("a.docx").exists());

    // Unsafe relative destinations and default unsafe logical path.
    for bad in [
        "../outside.docx",
        "/abs.docx",
        "a/../../b.docx",
        "a\\b.docx",
        "a\nb.docx",
        ".",
    ] {
        let result =
            service.materialize(&MaterializeRequest::copy(1, MaterializeRoot::Exports, bad));
        assert_unsafe(result, bad);
    }
    assert!(!fixture.temp.path().join("outside.docx").exists());
    let unsafe_logical = service.materialize(&MaterializeRequest::mirror_symlink(8));
    assert_unsafe(unsafe_logical, "unsafe logical path");
    assert!(!fixture.root().join("cache/escape.txt").exists());

    // Existing directory target is rejected.
    fs::create_dir_all(fixture.root().join("exports/directory-target")).expect("create dir target");
    let dir_target = service.materialize(&MaterializeRequest::copy(
        1,
        MaterializeRoot::Exports,
        "directory-target",
    ));
    assert_unsafe(dir_target, "directory destination");

    // Missing/corrupt blobs fail before writing anything.
    assert!(matches!(
        service.materialize(&MaterializeRequest::copy(
            5,
            MaterializeRoot::Exports,
            "missing.pdf"
        )),
        Err(ArtifactError::MissingBlob {
            artifact_id: Some(5),
            ..
        })
    ));
    assert!(!fixture.root().join("exports/missing.pdf").exists());
    assert!(matches!(
        service.materialize(&MaterializeRequest::copy(
            6,
            MaterializeRoot::Exports,
            "corrupt.pdf"
        )),
        Err(ArtifactError::CorruptBlob {
            artifact_id: Some(6),
            ..
        })
    ));
    assert!(!fixture.root().join("exports/corrupt.pdf").exists());
    assert!(matches!(
        service.materialize(&MaterializeRequest::copy(
            3,
            MaterializeRoot::Exports,
            "remote.xlsx"
        )),
        Err(ArtifactError::MissingBlob {
            artifact_id: Some(3),
            ..
        })
    ));
    assert!(!fixture.root().join("exports/remote.xlsx").exists());
    assert!(matches!(
        service.materialize(&MaterializeRequest::copy(
            9999,
            MaterializeRoot::Exports,
            "unknown.docx"
        )),
        Err(ArtifactError::NotFound { .. })
    ));

    // ensure_cached_file copies a regular file under cache/mirror and reuses it.
    let cached = service.ensure_cached_file(1).expect("ensure cached file");
    assert_eq!(cached.relative_path, "cache/mirror/Inbox/S3-269001.docx");
    assert_eq!(cached.mode, MaterializeMode::Copy);
    assert!(!cached.reused);
    let cached_path = fixture.root().join(&cached.relative_path);
    let cached_meta = fs::symlink_metadata(&cached_path).expect("cached metadata");
    assert!(cached_meta.is_file() && !cached_meta.file_type().is_symlink());
    assert_eq!(fs::read(&cached_path).expect("read cached"), DOCX_BYTES);
    let cached_again = ensure_cached_file(&fixture.folder, 1).expect("ensure cached again");
    assert!(cached_again.reused);
    assert!(temporary_entries(fixture.root()).is_empty());

    // Free-function wrapper and deterministic serde.
    let wrapped = materialize_artifact(
        &fixture.folder,
        &MaterializeRequest::copy(1, MaterializeRoot::Imports, "wrapped.docx"),
    )
    .expect("materialize wrapper");
    assert_eq!(wrapped.relative_path, "imports/wrapped.docx");
    let encoded = serde_json::to_string(&wrapped).expect("serialize materialized");
    assert_eq!(
        encoded,
        serde_json::to_string(&wrapped).expect("serialize again")
    );
    let decoded: glue_meetings::artifacts::MaterializedArtifact =
        serde_json::from_str(&encoded).expect("decode materialized");
    assert_eq!(decoded, wrapped);
    assert!(temporary_entries(fixture.root()).is_empty());
}

#[test]
fn open_allow_list_headless_rejections_and_no_shell() {
    let fixture = fixture();
    let docx_hash = sha256_hex(DOCX_BYTES);
    let interactive =
        ArtifactOpenService::with_mode(&fixture.folder, ArtifactOpenMode::Interactive);
    let headless = ArtifactOpenService::new(&fixture.folder);
    assert_eq!(headless.mode(), ArtifactOpenMode::Headless);

    // Interactive open by artifact id returns the allow-listed blob path.
    let allowed = interactive
        .open(&ArtifactOpenRequest::by_id(1))
        .expect("open artifact by id");
    match &allowed {
        ArtifactOpenOutcome::Allowed {
            artifact_id,
            relative_path,
            content_type,
            filename,
            size,
            blob_hash,
        } => {
            assert_eq!(*artifact_id, Some(1));
            assert_eq!(relative_path, &format!("cache/blobs/{docx_hash}"));
            assert!(!relative_path.starts_with('/'));
            assert_eq!(
                content_type,
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            );
            assert_eq!(filename.as_deref(), Some("S3-269001.docx"));
            assert_eq!(*size, Some(DOCX_BYTES.len() as u64));
            assert_eq!(blob_hash.as_deref(), Some(docx_hash.as_str()));
        }
        other => panic!("expected Allowed, got {other:?}"),
    }
    let encoded = serde_json::to_string(&allowed).expect("serialize open outcome");
    assert_eq!(
        encoded,
        serde_json::to_string(&allowed).expect("serialize again")
    );
    assert!(encoded.contains("\"status\":\"allowed\""));
    let decoded: ArtifactOpenOutcome = serde_json::from_str(&encoded).expect("decode outcome");
    assert_eq!(decoded, allowed);

    // Headless/server mode returns Unavailable for valid requests.
    match headless
        .open(&ArtifactOpenRequest::by_id(1))
        .expect("headless open by id")
    {
        ArtifactOpenOutcome::Unavailable {
            artifact_id,
            relative_path,
            reason,
        } => {
            assert_eq!(artifact_id, Some(1));
            assert_eq!(relative_path, None);
            assert_eq!(reason, OPEN_UNAVAILABLE_HEADLESS);
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert!(matches!(
        open_artifact(
            &fixture.folder,
            &ArtifactOpenRequest::by_id(1),
            ArtifactOpenMode::Interactive
        )
        .expect("interactive free open"),
        ArtifactOpenOutcome::Allowed { .. }
    ));

    // Explicit relative paths: imports, exports, mirror symlink and blob path.
    let upload = save_upload(
        &fixture.folder,
        "report.pdf",
        b"synthetic upload pdf",
        &UploadOptions::default(),
    )
    .expect("upload pdf for open");
    let opened_import = interactive
        .open(&ArtifactOpenRequest::by_path(&upload.relative_path))
        .expect("open imports path");
    match opened_import {
        ArtifactOpenOutcome::Allowed {
            artifact_id,
            relative_path,
            content_type,
            filename,
            size,
            blob_hash,
        } => {
            assert_eq!(artifact_id, None);
            assert_eq!(relative_path, "imports/report.pdf");
            assert_eq!(content_type, "application/pdf");
            assert_eq!(filename.as_deref(), Some("report.pdf"));
            assert_eq!(size, Some(b"synthetic upload pdf".len() as u64));
            assert_eq!(blob_hash, None);
        }
        other => panic!("expected Allowed imports, got {other:?}"),
    }
    match headless
        .open(&ArtifactOpenRequest::by_path("imports/report.pdf"))
        .expect("headless open path")
    {
        ArtifactOpenOutcome::Unavailable {
            artifact_id,
            relative_path,
            reason,
        } => {
            assert_eq!(artifact_id, None);
            assert_eq!(relative_path.as_deref(), Some("imports/report.pdf"));
            assert_eq!(reason, OPEN_UNAVAILABLE_HEADLESS);
        }
        other => panic!("expected headless Unavailable, got {other:?}"),
    }

    write_contained_file_private(fixture.root(), "exports/notes.md", b"# notes")
        .expect("write export");
    match interactive
        .open(&ArtifactOpenRequest::by_path("exports/notes.md"))
        .expect("open exports")
    {
        ArtifactOpenOutcome::Allowed {
            content_type,
            relative_path,
            ..
        } => {
            assert_eq!(content_type, "text/markdown");
            assert_eq!(relative_path, "exports/notes.md");
        }
        other => panic!("expected Allowed exports, got {other:?}"),
    }

    materialize_artifact(&fixture.folder, &MaterializeRequest::mirror_symlink(1))
        .expect("mirror symlink for open");
    match interactive
        .open(&ArtifactOpenRequest::by_path(
            "cache/mirror/Inbox/S3-269001.docx",
        ))
        .expect("open mirror symlink")
    {
        ArtifactOpenOutcome::Allowed {
            relative_path,
            content_type,
            size,
            ..
        } => {
            assert_eq!(relative_path, "cache/mirror/Inbox/S3-269001.docx");
            assert!(content_type.contains("wordprocessingml"));
            assert_eq!(size, Some(DOCX_BYTES.len() as u64));
        }
        other => panic!("expected Allowed mirror, got {other:?}"),
    }

    // Explicit blob path inherits kind/extension from the referencing artifact.
    match interactive
        .open(&ArtifactOpenRequest::by_path(format!(
            "cache/blobs/{docx_hash}"
        )))
        .expect("open blob path")
    {
        ArtifactOpenOutcome::Allowed {
            artifact_id,
            relative_path,
            filename,
            content_type,
            blob_hash,
            ..
        } => {
            assert_eq!(artifact_id, Some(1));
            assert_eq!(relative_path, format!("cache/blobs/{docx_hash}"));
            assert_eq!(filename.as_deref(), Some("S3-269001.docx"));
            assert!(content_type.contains("wordprocessingml"));
            assert_eq!(blob_hash.as_deref(), Some(docx_hash.as_str()));
        }
        other => panic!("expected Allowed blob path, got {other:?}"),
    }

    // Unsafe paths are rejected with UnsafePath, including in headless mode.
    for bad in [
        "../meeting.json",
        "/etc/passwd",
        "meeting.json",
        "mirko.sqlite",
        "cache/mirror/../../etc/passwd",
        "imports/../meeting.json",
        "imports/bad\nname.pdf",
        "imports/a\\b.pdf",
        "cache/blobs/not-a-hash",
        "cache/other/file.pdf",
        "logs/run.log",
    ] {
        assert_unsafe(
            interactive.open(&ArtifactOpenRequest::by_path(bad)),
            &format!("interactive {bad:?}"),
        );
        assert_unsafe(
            headless.open(&ArtifactOpenRequest::by_path(bad)),
            &format!("headless {bad:?}"),
        );
    }

    // Disallowed extensions and kinds are OpenDenied.
    for name in [
        "imports/script.sh",
        "imports/link.lnk",
        "imports/program.exe",
    ] {
        let full = fixture.root().join(name);
        fs::write(&full, b"not openable").expect("write disallowed file");
        match interactive.open(&ArtifactOpenRequest::by_path(name)) {
            Err(ArtifactError::OpenDenied { .. }) => {}
            other => panic!("expected OpenDenied for {name}, got {other:?}"),
        }
    }
    match interactive.open(&ArtifactOpenRequest::by_id(9)) {
        Err(ArtifactError::OpenDenied { .. }) => {}
        other => panic!("expected OpenDenied for custom kind, got {other:?}"),
    }
    match interactive.open(&ArtifactOpenRequest::by_id(10)) {
        Err(ArtifactError::OpenDenied { .. }) => {}
        other => panic!("expected OpenDenied for .sh artifact, got {other:?}"),
    }

    // Symlink escapes in imports and mirror are rejected; mirror links to
    // non-owned files are rejected too.
    let outside = fixture.temp.path().join("outside-open.pdf");
    fs::write(&outside, b"outside secret pdf").expect("write outside pdf");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, fixture.root().join("imports/escape.pdf"))
            .expect("symlink imports escape");
        std::os::unix::fs::symlink(&outside, fixture.root().join("cache/mirror/escape.pdf"))
            .expect("symlink mirror escape");
        std::os::unix::fs::symlink(
            fixture.root().join("meeting.json"),
            fixture.root().join("cache/mirror/meeting-link.pdf"),
        )
        .expect("symlink mirror non-owned");
    }
    assert_unsafe(
        interactive.open(&ArtifactOpenRequest::by_path("imports/escape.pdf")),
        "imports symlink escape",
    );
    assert_unsafe(
        interactive.open(&ArtifactOpenRequest::by_path("cache/mirror/escape.pdf")),
        "mirror symlink escape",
    );
    assert_unsafe(
        interactive.open(&ArtifactOpenRequest::by_path(
            "cache/mirror/meeting-link.pdf",
        )),
        "mirror symlink to non-owned file",
    );

    // Missing path/artifact, missing/corrupt/unsafe blobs.
    match interactive.open(&ArtifactOpenRequest::by_path("imports/missing.pdf")) {
        Err(ArtifactError::NotFound { .. }) => {}
        other => panic!("expected NotFound for missing file, got {other:?}"),
    }
    assert!(matches!(
        interactive.open(&ArtifactOpenRequest::by_id(9999)),
        Err(ArtifactError::NotFound { .. })
    ));
    match interactive
        .open(&ArtifactOpenRequest::by_id(5))
        .expect("missing blob open outcome")
    {
        ArtifactOpenOutcome::Unavailable {
            artifact_id,
            reason,
            ..
        } => {
            assert_eq!(artifact_id, Some(5));
            assert_eq!(reason, OPEN_UNAVAILABLE_MISSING_BLOB);
        }
        other => panic!("expected missing blob Unavailable, got {other:?}"),
    }
    assert!(matches!(
        interactive.open(&ArtifactOpenRequest::by_id(6)),
        Err(ArtifactError::CorruptBlob {
            artifact_id: Some(6),
            ..
        })
    ));
    assert!(matches!(
        interactive.open(&ArtifactOpenRequest::by_id(7)),
        Err(ArtifactError::UnsafePath { .. })
    ));

    // Malformed open requests.
    let both = ArtifactOpenRequest {
        artifact_id: Some(1),
        relative_path: Some("imports/report.pdf".to_owned()),
    };
    assert!(matches!(
        interactive.open(&both),
        Err(ArtifactError::InvalidRequest(_))
    ));
    assert!(matches!(
        interactive.open(&ArtifactOpenRequest::default()),
        Err(ArtifactError::InvalidRequest(_))
    ));
    assert_eq!(interactive.mode(), ArtifactOpenMode::Interactive);
}

#[test]
fn upload_save_and_import_safe_names_limits_atomic_mode_and_source_untouched() {
    let fixture = fixture();
    let service = fixture.service();

    // Sanitize trims surrounding whitespace and rejects invalid names.
    assert_eq!(
        sanitize_upload_filename("  report.pdf \n").expect("trimmed filename"),
        "report.pdf"
    );
    for bad in [
        "",
        "   ",
        ".",
        "..",
        "../evil.pdf",
        "a/b.pdf",
        "a\\b.pdf",
        ".hidden.pdf",
        "trailing.",
        "bad\nname.pdf",
        "bad\0name.pdf",
    ] {
        assert_unsafe(sanitize_upload_filename(bad), bad);
    }
    let long_name = format!("{}.pdf", "a".repeat(260));
    assert_unsafe(sanitize_upload_filename(&long_name), "overlong name");

    // Save upload bytes atomically under imports with mode 0600.
    let upload = service
        .save_upload(
            "  report.pdf ",
            b"synthetic pdf bytes",
            &UploadOptions::default(),
        )
        .expect("save upload");
    assert_eq!(
        upload,
        UploadedArtifact {
            filename: "report.pdf".to_owned(),
            relative_path: "imports/report.pdf".to_owned(),
            size: b"synthetic pdf bytes".len() as u64,
            sha256: sha256_hex(b"synthetic pdf bytes"),
            content_type: "application/pdf".to_owned(),
            media_type: "application/pdf".to_owned(),
            overwritten: false,
        }
    );
    let dest = fixture.root().join("imports/report.pdf");
    assert_eq!(
        fs::read(&dest).expect("read upload"),
        b"synthetic pdf bytes"
    );
    #[cfg(unix)]
    assert_mode_0600(&dest);
    assert!(temporary_entries(fixture.root()).is_empty());

    let encoded = serde_json::to_string(&upload).expect("serialize upload");
    assert_eq!(
        encoded,
        serde_json::to_string(&upload).expect("serialize again")
    );
    let decoded: UploadedArtifact = serde_json::from_str(&encoded).expect("decode upload");
    assert_eq!(decoded, upload);

    // Existing file is not overwritten by default; overwrite replaces atomically.
    match service.save_upload("report.pdf", b"second", &UploadOptions::default()) {
        Err(ArtifactError::AlreadyExists { .. }) => {}
        other => panic!("expected AlreadyExists, got {other:?}"),
    }
    assert_eq!(
        fs::read(&dest).expect("original unchanged"),
        b"synthetic pdf bytes"
    );
    let overwrite = UploadOptions {
        overwrite: true,
        ..UploadOptions::default()
    };
    let replaced = service
        .save_upload("report.pdf", b"replacement bytes", &overwrite)
        .expect("overwrite upload");
    assert!(replaced.overwritten);
    assert_eq!(replaced.size, b"replacement bytes".len() as u64);
    assert_eq!(replaced.sha256, sha256_hex(b"replacement bytes"));
    assert_eq!(
        fs::read(&dest).expect("replaced upload"),
        b"replacement bytes"
    );
    #[cfg(unix)]
    assert_mode_0600(&dest);
    assert!(temporary_entries(fixture.root()).is_empty());

    // Extension allow-list is case-insensitive and optional.
    let only_workbooks = UploadOptions {
        allowed_extensions: Some(vec![".xlsx".to_owned(), "PDF".to_owned()]),
        ..UploadOptions::default()
    };
    let upper = service
        .save_upload("upper.PDF", b"upper extension", &only_workbooks)
        .expect("case-insensitive extension allow-list");
    assert_eq!(upper.relative_path, "imports/upper.PDF");
    assert_eq!(upper.content_type, "application/pdf");
    match service.save_upload("notes.md", b"markdown", &only_workbooks) {
        Err(ArtifactError::InvalidRequest(_)) => {}
        other => panic!("expected InvalidRequest for disallowed extension, got {other:?}"),
    }
    assert!(!fixture.root().join("imports/notes.md").exists());
    let empty_allowed = UploadOptions {
        allowed_extensions: Some(vec![]),
        ..UploadOptions::default()
    };
    assert!(matches!(
        service.save_upload("empty.pdf", b"x", &empty_allowed),
        Err(ArtifactError::InvalidRequest(_))
    ));
    let bad_allowed = UploadOptions {
        allowed_extensions: Some(vec![".".to_owned()]),
        ..UploadOptions::default()
    };
    assert!(matches!(
        service.save_upload("bad.pdf", b"x", &bad_allowed),
        Err(ArtifactError::InvalidRequest(_))
    ));

    // Oversize upload is rejected with TooLarge and leaves nothing behind.
    let tiny_limit = UploadOptions {
        max_bytes: 4,
        ..UploadOptions::default()
    };
    match service.save_upload("big.pdf", b"12345", &tiny_limit) {
        Err(ArtifactError::TooLarge {
            artifact_id: None,
            hash: None,
            limit: 4,
            actual: 5,
        }) => {}
        other => panic!("expected TooLarge, got {other:?}"),
    }
    assert!(!fixture.root().join("imports/big.pdf").exists());

    // Traversal and invalid names are rejected without writing outside.
    for bad in [
        "../evil.pdf",
        "sub/report.pdf",
        "sub\\report.pdf",
        "..",
        ".hidden.pdf",
    ] {
        assert_unsafe(
            service.save_upload(bad, b"bad", &UploadOptions::default()),
            bad,
        );
    }
    assert!(!fixture.temp.path().join("evil.pdf").exists());

    // Optional safe subdirectory.
    let with_subdir = UploadOptions {
        subdir: Some("meeting/workbooks".to_owned()),
        allowed_extensions: Some(vec!["xlsx".to_owned()]),
        ..UploadOptions::default()
    };
    let nested = service
        .save_upload("book.xlsx", b"synthetic workbook", &with_subdir)
        .expect("save nested upload");
    assert_eq!(nested.relative_path, "imports/meeting/workbooks/book.xlsx");
    assert_eq!(
        fs::read(fixture.root().join(&nested.relative_path)).expect("read nested"),
        b"synthetic workbook"
    );
    let bad_subdir = UploadOptions {
        subdir: Some("../escape".to_owned()),
        ..UploadOptions::default()
    };
    assert_unsafe(
        service.save_upload("book.xlsx", b"x", &bad_subdir),
        "unsafe subdir",
    );
    assert!(!fixture.temp.path().join("escape/book.xlsx").exists());
    let outside_dir = fixture.temp.path().join("outside-imports");
    fs::create_dir_all(&outside_dir).expect("create outside imports dir");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_dir, fixture.root().join("imports/linked"))
        .expect("create imports symlink");
    let symlink_subdir = UploadOptions {
        subdir: Some("linked".to_owned()),
        ..UploadOptions::default()
    };
    assert_unsafe(
        service.save_upload("book.xlsx", b"x", &symlink_subdir),
        "symlink subdir",
    );
    assert!(!outside_dir.join("book.xlsx").exists());

    // Existing symlink target is never overwritten, even with overwrite = true.
    let outside_file = fixture.temp.path().join("outside-upload-target.pdf");
    fs::write(&outside_file, b"outside target").expect("write outside target");
    let link = fixture.root().join("imports/symlink-target.pdf");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_file, &link).expect("create upload target symlink");
    let overwrite_all = UploadOptions {
        overwrite: true,
        ..UploadOptions::default()
    };
    assert_unsafe(
        service.save_upload("symlink-target.pdf", b"new", &overwrite_all),
        "symlink target",
    );
    assert_eq!(
        fs::read(&outside_file).expect("outside untouched"),
        b"outside target"
    );

    // import_uploaded_file streams a source file, leaves it untouched and
    // derives/overrides the destination filename.
    let source = fixture.temp.path().join("source-workbook.xlsx");
    fs::write(&source, b"source workbook bytes").expect("write source");
    let source_meta_before = fs::metadata(&source).expect("source metadata");
    let imported = service
        .import_uploaded_file(
            &source,
            None,
            &UploadOptions {
                allowed_extensions: Some(vec![".xlsx".to_owned()]),
                ..UploadOptions::default()
            },
        )
        .expect("import source file");
    assert_eq!(imported.filename, "source-workbook.xlsx");
    assert_eq!(imported.relative_path, "imports/source-workbook.xlsx");
    assert_eq!(imported.size, b"source workbook bytes".len() as u64);
    assert_eq!(imported.sha256, sha256_hex(b"source workbook bytes"));
    assert!(!imported.overwritten);
    assert_eq!(
        fs::read(fixture.root().join("imports/source-workbook.xlsx")).expect("read imported"),
        b"source workbook bytes"
    );
    assert_eq!(
        fs::read(&source).expect("source bytes unchanged"),
        b"source workbook bytes"
    );
    let source_meta_after = fs::metadata(&source).expect("source metadata after");
    assert_eq!(source_meta_before.len(), source_meta_after.len());
    assert_eq!(
        source_meta_before.modified().ok(),
        source_meta_after.modified().ok()
    );
    #[cfg(unix)]
    assert_mode_0600(&fixture.root().join("imports/source-workbook.xlsx"));

    // Renamed import and overwrite=false rejection.
    let renamed = import_uploaded_file(
        &fixture.folder,
        &source,
        Some("renamed.xlsx"),
        &UploadOptions::default(),
    )
    .expect("renamed import");
    assert_eq!(renamed.relative_path, "imports/renamed.xlsx");
    match import_uploaded_file(
        &fixture.folder,
        &source,
        Some("renamed.xlsx"),
        &UploadOptions::default(),
    ) {
        Err(ArtifactError::AlreadyExists { .. }) => {}
        other => panic!("expected AlreadyExists for import, got {other:?}"),
    }
    assert_eq!(
        fs::read(&source).expect("source untouched"),
        b"source workbook bytes"
    );

    // Oversize source is rejected without creating a destination.
    let tiny_import = UploadOptions {
        max_bytes: 3,
        ..UploadOptions::default()
    };
    assert!(matches!(
        service.import_uploaded_file(&source, Some("oversize.xlsx"), &tiny_import),
        Err(ArtifactError::TooLarge { actual, limit: 3, .. }) if actual >= 4
    ));
    assert!(!fixture.root().join("imports/oversize.xlsx").exists());

    // Symlink and directory sources are rejected; extension mismatch rejected.
    let source_link = fixture.temp.path().join("source-link.xlsx");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&source, &source_link).expect("create source symlink");
    assert_unsafe(
        service.import_uploaded_file(&source_link, None, &UploadOptions::default()),
        "symlink source",
    );
    assert!(matches!(
        service.import_uploaded_file(
            fixture.temp.path(),
            Some("dir.xlsx"),
            &UploadOptions::default()
        ),
        Err(ArtifactError::InvalidRequest(_))
    ));
    assert!(matches!(
        service.import_uploaded_file(
            &source,
            Some("wrong.md"),
            &UploadOptions {
                allowed_extensions: Some(vec!["xlsx".to_owned()]),
                ..UploadOptions::default()
            }
        ),
        Err(ArtifactError::InvalidRequest(_))
    ));
    assert!(!fixture.root().join("imports/wrong.md").exists());

    // Free-function upload wrapper and public defaults.
    assert_eq!(DEFAULT_MAX_UPLOAD_BYTES, 64 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_ARTIFACT_READ_BYTES, 64 * 1024 * 1024);
    assert_eq!(DEFAULT_ARTIFACT_CHUNK_SIZE, 64 * 1024);
    let wrapped = save_upload(
        &fixture.folder,
        "wrapped.txt",
        b"wrapped",
        &UploadOptions::default(),
    )
    .expect("save upload wrapper");
    assert_eq!(wrapped.relative_path, "imports/wrapped.txt");
    assert_eq!(wrapped.content_type, "text/plain");
    assert!(temporary_entries(fixture.root()).is_empty());
}

#[test]
fn upload_empty_bytes_and_materialize_serde_defaults() {
    let fixture = fixture();
    let service = fixture.service();

    // Empty upload is a valid zero-byte file.
    let empty = service
        .save_upload("empty.txt", b"", &UploadOptions::default())
        .expect("save empty upload");
    assert_eq!(empty.size, 0);
    assert_eq!(empty.sha256, sha256_hex(b""));
    assert_eq!(
        fs::read(fixture.root().join("imports/empty.txt")).expect("read empty"),
        b""
    );
    assert!(!empty.overwritten);

    // Materialize request defaults are deterministic and deserialize cleanly.
    let request: MaterializeRequest =
        serde_json::from_str(r#"{"artifact_id":1,"relative_path":"defaults.docx"}"#)
            .expect("deserialize materialize request");
    assert_eq!(request.root, MaterializeRoot::Mirror);
    assert_eq!(request.mode, MaterializeMode::Copy);
    assert!(request.replace);
    let result = service.materialize(&request).expect("materialize defaults");
    assert_eq!(result.relative_path, "cache/mirror/defaults.docx");
    assert_eq!(
        fs::read(fixture.root().join(&result.relative_path)).expect("read"),
        DOCX_BYTES
    );

    let read_options: ArtifactReadOptions =
        serde_json::from_str("{}").expect("deserialize read options");
    assert_eq!(read_options, ArtifactReadOptions::default());
    let query: ArtifactListQuery = serde_json::from_str("{}").expect("deserialize list query");
    assert_eq!(query, ArtifactListQuery::default());
    let upload_options: UploadOptions =
        serde_json::from_str("{}").expect("deserialize upload options");
    assert_eq!(upload_options, UploadOptions::default());

    // Source file can be read through a freshly constructed materialized path.
    let copy = materialize_artifact(
        &fixture.folder,
        &MaterializeRequest::copy(2, MaterializeRoot::Imports, "draft.pdf"),
    )
    .expect("copy draft to imports");
    let mut file = fs::File::open(fixture.root().join(&copy.relative_path)).expect("open copy");
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).expect("read copy");
    assert_eq!(bytes, PDF_BYTES);
    drop(file);
    assert!(temporary_entries(fixture.root()).is_empty());

    // Mirror helper interop: a manually created relative symlink below mirror
    // is accepted by the open allow-list.
    #[cfg(unix)]
    {
        let target = format!("../../blobs/{}", sha256_hex(DOCX_BYTES));
        materialize_relative_symlink(
            &fixture.folder.mirror_dir(),
            "Inbox/manual-link.docx",
            &target,
        )
        .expect("manual mirror symlink");
        let interactive =
            ArtifactOpenService::with_mode(&fixture.folder, ArtifactOpenMode::Interactive);
        assert!(matches!(
            interactive
                .open(&ArtifactOpenRequest::by_path(
                    "cache/mirror/Inbox/manual-link.docx"
                ))
                .expect("open manual mirror link"),
            ArtifactOpenOutcome::Allowed { .. }
        ));
    }
}
