use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;

use glue_meetings::blobs::{
    contained_path, is_valid_digest, materialize_relative_symlink, resolve_contained,
    resolve_contained_read, resolve_contained_write, validate_digest, validate_relative_path,
    write_contained_file, write_contained_file_private, BlobError, BlobInfo, BlobStore,
    ContainmentError, FileMode, PathValidationError, ResolveMode, SafeRelativePath,
    BLOB_CHUNK_SIZE, MAX_RELATIVE_PATH_LEN,
};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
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
            if name.starts_with(".blob.") || name.starts_with(".link.") || name.ends_with(".tmp") {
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

#[test]
fn add_bytes_hashes_deduplicates_and_is_serde_friendly() {
    let temp = tempdir().expect("tempdir");
    let root = temp.path().join("meeting/cache/blobs");
    let store = BlobStore::new(&root);
    assert_eq!(store.root(), root.as_path());
    assert_eq!(
        store.list_hashes().expect("list empty"),
        Vec::<String>::new()
    );
    assert!(!root.exists(), "listing must not create the root");

    let data = b"hello mirko";
    let expected = sha256_hex(data);
    let first = store.add_bytes(data).expect("add bytes");
    assert_eq!(
        first,
        BlobInfo {
            hash: expected.clone(),
            size: data.len() as u64,
            created: true,
        }
    );
    assert!(root.is_dir());
    let blob_path = store.path_for(&expected).expect("blob path");
    assert_eq!(fs::read(&blob_path).expect("read blob"), data);
    assert_eq!(
        store.size(&expected).expect("size"),
        Some(data.len() as u64)
    );
    assert!(store.has(&expected).expect("has"));
    assert_eq!(store.read_bytes(&expected).expect("read"), data);
    assert_eq!(
        store
            .read_bytes_limited(&expected, data.len() as u64)
            .expect("limited"),
        data
    );
    assert_eq!(store.list_hashes().expect("list"), vec![expected.clone()]);
    assert!(temporary_entries(&root).is_empty());
    #[cfg(unix)]
    assert_mode_0600(&blob_path);

    let encoded = serde_json::to_string(&first).expect("serialize blob info");
    let decoded: BlobInfo = serde_json::from_str(&encoded).expect("deserialize blob info");
    assert_eq!(decoded, first);
    let value: serde_json::Value = serde_json::from_str(&encoded).expect("json value");
    assert_eq!(value["hash"], expected);
    assert_eq!(value["size"], data.len());
    assert_eq!(value["created"], true);

    let second = store.add_bytes(data).expect("dedup add bytes");
    assert_eq!(
        second,
        BlobInfo {
            hash: expected.clone(),
            size: data.len() as u64,
            created: false,
        }
    );
    assert_eq!(store.list_hashes().expect("list still one"), vec![expected]);
    assert!(temporary_entries(&root).is_empty());
}

#[test]
fn add_bytes_accepts_empty_known_and_large_payloads() {
    let temp = tempdir().expect("tempdir");
    let store = BlobStore::new(temp.path().join("blobs"));

    let empty = store.add_bytes(b"").expect("add empty");
    assert_eq!(
        empty.hash,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(empty.size, 0);
    assert!(empty.created);
    assert!(store.has(&empty.hash).expect("has empty"));
    assert_eq!(store.read_bytes(&empty.hash).expect("read empty"), b"");

    let abc = store.add_bytes(b"abc").expect("add abc");
    assert_eq!(
        abc.hash,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(abc.size, 3);
    assert!(abc.created);

    let large: Vec<u8> = (0..(BLOB_CHUNK_SIZE * 2 + 123))
        .map(|index| (index % 251) as u8)
        .collect();
    let large_info = store.add_bytes(&large).expect("add large bytes");
    assert_eq!(large_info.size, large.len() as u64);
    assert_eq!(large_info.hash, sha256_hex(&large));
    assert!(large_info.created);
    assert_eq!(
        store.read_bytes(&large_info.hash).expect("read large"),
        large
    );

    let mut listed = store.list_hashes().expect("list");
    listed.sort();
    let expected = vec![empty.hash, abc.hash, large_info.hash];
    let mut expected_sorted = expected;
    expected_sorted.sort();
    assert_eq!(listed, expected_sorted);
    assert!(temporary_entries(store.root()).is_empty());
}

#[test]
fn add_file_streams_deduplicates_and_preserves_source() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("sources");
    fs::create_dir_all(&source_dir).expect("create source dir");
    let source = source_dir.join("draft.docx");
    let data = b"hello mirko file";
    fs::write(&source, data).expect("write source");

    let root = temp.path().join("blobs");
    let store = BlobStore::new(&root);
    let info = store.add_file(&source).expect("add file");
    assert_eq!(info.hash, sha256_hex(data));
    assert_eq!(info.size, data.len() as u64);
    assert!(info.created);
    assert_eq!(fs::read(&source).expect("read source"), data);
    assert_eq!(store.read_bytes(&info.hash).expect("read blob"), data);
    let blob_path = store.path_for(&info.hash).expect("path");
    #[cfg(unix)]
    assert_mode_0600(&blob_path);
    assert!(temporary_entries(&root).is_empty());

    let renamed = source_dir.join("renamed.docx");
    fs::write(&renamed, data).expect("write renamed source");
    let duplicate = store.add_file(&renamed).expect("add duplicate file");
    assert_eq!(
        duplicate,
        BlobInfo {
            hash: info.hash.clone(),
            size: info.size,
            created: false,
        }
    );
    assert_eq!(fs::read(&renamed).expect("read renamed"), data);
    assert_eq!(store.list_hashes().expect("list"), vec![info.hash]);
    assert!(temporary_entries(&root).is_empty());
}

#[test]
fn add_file_streams_large_files_and_reports_source_errors() {
    let temp = tempdir().expect("tempdir");
    let large: Vec<u8> = (0..(BLOB_CHUNK_SIZE * 2 + 77))
        .map(|index| ((index * 7 + 3) % 251) as u8)
        .collect();
    let source = temp.path().join("large.bin");
    fs::write(&source, &large).expect("write large source");
    let store = BlobStore::new(temp.path().join("blobs"));

    let info = store.add_file(&source).expect("add large file");
    assert_eq!(info.size, large.len() as u64);
    assert_eq!(info.hash, sha256_hex(&large));
    assert!(info.created);
    assert_eq!(
        store.read_bytes(&info.hash).expect("read large blob"),
        large
    );
    assert_eq!(fs::read(&source).expect("source untouched"), large);
    let dedup = store.add_bytes(&large).expect("dedup large bytes");
    assert_eq!(dedup.hash, info.hash);
    assert_eq!(dedup.size, info.size);
    assert!(!dedup.created);

    let too_large = store
        .read_bytes_limited(&info.hash, large.len() as u64 - 1)
        .expect_err("limited read must reject oversized blob");
    assert!(matches!(too_large, BlobError::TooLarge { .. }));

    let missing = store
        .add_file(temp.path().join("missing.bin"))
        .expect_err("missing source");
    assert!(matches!(missing, BlobError::Source { .. }));
    let directory = store.add_file(temp.path()).expect_err("directory source");
    assert!(matches!(directory, BlobError::SourceNotRegularFile { .. }));
    assert_eq!(store.list_hashes().expect("list"), vec![info.hash]);
    assert!(temporary_entries(store.root()).is_empty());
}

#[test]
fn invalid_digests_and_empty_root_are_rejected() {
    let temp = tempdir().expect("tempdir");
    let store = BlobStore::new(temp.path().join("blobs"));
    let invalid = [
        String::new(),
        "../escape".to_owned(),
        "ABC".to_owned(),
        "A".repeat(64),
        "a".repeat(63),
        "g".repeat(64),
        "a".repeat(65),
        format!("{}/..", "a".repeat(62)),
        format!("sha256:{}", "a".repeat(64)),
        "a".repeat(64).to_uppercase(),
    ];
    for digest in invalid {
        assert!(
            !is_valid_digest(&digest),
            "unexpected valid digest {digest:?}"
        );
        assert!(matches!(
            validate_digest(&digest),
            Err(BlobError::InvalidHash { .. })
        ));
        assert!(matches!(
            store.path_for(&digest),
            Err(BlobError::InvalidHash { .. })
        ));
        assert!(matches!(
            store.has(&digest),
            Err(BlobError::InvalidHash { .. })
        ));
        assert!(matches!(
            store.size(&digest),
            Err(BlobError::InvalidHash { .. })
        ));
        assert!(matches!(
            store.read_bytes(&digest),
            Err(BlobError::InvalidHash { .. })
        ));
        assert!(matches!(
            store.read_bytes_limited(&digest, 10),
            Err(BlobError::InvalidHash { .. })
        ));
    }
    let valid = "a".repeat(64);
    assert!(is_valid_digest(&valid));
    assert!(validate_digest(&valid).is_ok());
    assert_eq!(
        store.path_for(&valid).expect("path"),
        temp.path().join("blobs").join(&valid)
    );

    let empty_root = BlobStore::new("");
    assert!(matches!(
        empty_root.path_for(&valid),
        Err(BlobError::EmptyRoot)
    ));
    assert!(matches!(
        empty_root.add_bytes(b"x"),
        Err(BlobError::EmptyRoot)
    ));
    assert!(matches!(
        empty_root.list_hashes(),
        Err(BlobError::EmptyRoot)
    ));
}

#[test]
fn missing_and_corrupt_blobs_return_typed_errors() {
    let temp = tempdir().expect("tempdir");
    let root = temp.path().join("blobs");
    let store = BlobStore::new(&root);
    let data = b"expected content";
    let digest = sha256_hex(data);

    assert!(!store.has(&digest).expect("has missing"));
    assert_eq!(store.size(&digest).expect("size missing"), None);
    assert!(matches!(
        store.read_bytes(&digest),
        Err(BlobError::MissingBlob { .. })
    ));
    assert!(matches!(
        store.read_bytes_limited(&digest, 1024),
        Err(BlobError::MissingBlob { .. })
    ));

    fs::create_dir_all(&root).expect("create root");
    let target = store.path_for(&digest).expect("target");
    fs::write(&target, b"corrupted bytes").expect("write corrupt blob");
    assert!(store.has(&digest).expect("corrupt is still a file"));
    assert_eq!(store.size(&digest).expect("size"), Some(15));
    assert!(matches!(
        store.read_bytes(&digest),
        Err(BlobError::CorruptBlob { .. })
    ));
    assert!(matches!(
        store.add_bytes(data),
        Err(BlobError::CorruptBlob { .. })
    ));
    assert_eq!(
        fs::read(&target).expect("corrupt left intact"),
        b"corrupted bytes"
    );
    assert!(temporary_entries(&root).is_empty());

    fs::write(&target, data).expect("repair blob");
    assert_eq!(store.read_bytes(&digest).expect("read repaired"), data);
    let dedup = store.add_bytes(data).expect("dedup repaired");
    assert!(!dedup.created);
}

#[test]
fn concurrent_adds_of_same_content_are_safe_and_deduplicated() {
    let temp = tempdir().expect("tempdir");
    let root = temp.path().join("blobs");
    let store = Arc::new(BlobStore::new(&root));
    let source = temp.path().join("source.bin");
    let data = Arc::new(b"concurrent identical blob content".repeat(1024));
    fs::write(&source, data.as_slice()).expect("write source");
    let source = Arc::new(source);
    let barrier = Arc::new(Barrier::new(10));
    let expected_hash = sha256_hex(&data);

    let mut handles = Vec::new();
    for index in 0..10 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let source = Arc::clone(&source);
        let data = Arc::clone(&data);
        handles.push(thread::spawn(move || {
            barrier.wait();
            if index % 2 == 0 {
                store.add_bytes(data.as_slice())
            } else {
                store.add_file(source.as_path())
            }
        }));
    }
    let mut infos = Vec::new();
    for handle in handles {
        infos.push(handle.join().expect("join").expect("concurrent add"));
    }
    for info in &infos {
        assert_eq!(info.hash, expected_hash);
        assert_eq!(info.size, data.len() as u64);
    }
    assert_eq!(infos.iter().filter(|info| info.created).count(), 1);
    assert_eq!(
        store.list_hashes().expect("list"),
        vec![expected_hash.clone()]
    );
    assert_eq!(
        store.read_bytes(&expected_hash).expect("read"),
        data.as_slice()
    );
    assert!(temporary_entries(&root).is_empty());
}

#[cfg(unix)]
#[test]
fn symlink_root_and_blob_paths_are_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&outside).expect("outside dir");
    let outside_file = outside.join("secret.txt");
    fs::write(&outside_file, b"outside secret").expect("write outside");

    let link_root = temp.path().join("link-root");
    symlink(&outside, &link_root).expect("symlink root");
    let linked_store = BlobStore::new(&link_root);
    let digest = sha256_hex(b"anything");
    assert!(matches!(
        linked_store.has(&digest),
        Err(BlobError::SymlinkRoot { .. })
    ));
    assert!(matches!(
        linked_store.list_hashes(),
        Err(BlobError::SymlinkRoot { .. })
    ));
    assert!(matches!(
        linked_store.add_bytes(b"anything"),
        Err(BlobError::SymlinkRoot { .. })
    ));
    assert!(matches!(
        linked_store.read_bytes(&digest),
        Err(BlobError::SymlinkRoot { .. })
    ));

    let root = temp.path().join("blobs");
    let store = BlobStore::new(&root);
    let data = b"blob content";
    let digest = sha256_hex(data);
    store.add_bytes(data).expect("seed blob");
    let blob_path = store.path_for(&digest).expect("blob path");
    fs::remove_file(&blob_path).expect("remove seed blob");
    symlink(&outside_file, &blob_path).expect("symlink blob");

    assert!(matches!(
        store.has(&digest),
        Err(BlobError::SymlinkBlob { .. })
    ));
    assert!(matches!(
        store.size(&digest),
        Err(BlobError::SymlinkBlob { .. })
    ));
    assert!(matches!(
        store.read_bytes(&digest),
        Err(BlobError::SymlinkBlob { .. })
    ));
    assert!(matches!(
        store.add_bytes(data),
        Err(BlobError::SymlinkBlob { .. })
    ));
    assert!(matches!(
        store.list_hashes(),
        Err(BlobError::SymlinkBlob { .. })
    ));
    assert_eq!(
        fs::read(&outside_file).expect("outside intact"),
        b"outside secret"
    );
    assert!(!outside.join("anything").exists());

    let file_root = temp.path().join("not-a-directory");
    fs::write(&file_root, b"file").expect("write file root");
    let file_store = BlobStore::new(&file_root);
    assert!(matches!(
        file_store.add_bytes(b"x"),
        Err(BlobError::RootNotDirectory { .. })
    ));
}

#[test]
fn relative_path_validation_enforces_strict_posix_rules() {
    let valid = [
        "file.txt",
        "exports/2026-10/note.md",
        "a/b/c",
        "exports/naïve-文献.txt",
        "name with spaces.pdf",
    ];
    for path in valid {
        assert_eq!(validate_relative_path(path).expect("valid path"), path);
        let safe = SafeRelativePath::new(path).expect("safe path");
        assert_eq!(safe.as_str(), path);
        assert_eq!(safe.as_path(), Path::new(path));
        assert_eq!(safe.to_string(), path);
        assert_eq!(path.parse::<SafeRelativePath>().expect("from str"), safe);
        assert_eq!(
            SafeRelativePath::try_from(path.to_owned()).expect("try from string"),
            safe
        );
    }

    assert_eq!(
        validate_relative_path("").unwrap_err(),
        PathValidationError::Empty
    );
    let long = "a".repeat(MAX_RELATIVE_PATH_LEN + 1);
    assert!(matches!(
        validate_relative_path(&long),
        Err(PathValidationError::TooLong { .. })
    ));
    assert!(matches!(
        validate_relative_path("/etc/passwd"),
        Err(PathValidationError::Absolute { .. })
    ));
    assert!(matches!(
        validate_relative_path("/"),
        Err(PathValidationError::Absolute { .. })
    ));
    assert!(matches!(
        validate_relative_path("dir/"),
        Err(PathValidationError::TrailingSlash { .. })
    ));
    assert!(matches!(
        validate_relative_path("a//b"),
        Err(PathValidationError::EmptyComponent { .. })
    ));
    assert!(matches!(
        validate_relative_path("./a"),
        Err(PathValidationError::CurrentDirectory { .. })
    ));
    assert!(matches!(
        validate_relative_path("a/./b"),
        Err(PathValidationError::CurrentDirectory { .. })
    ));
    assert!(matches!(
        validate_relative_path("."),
        Err(PathValidationError::CurrentDirectory { .. })
    ));
    assert!(matches!(
        validate_relative_path(".."),
        Err(PathValidationError::ParentTraversal { .. })
    ));
    assert!(matches!(
        validate_relative_path("a/../b"),
        Err(PathValidationError::ParentTraversal { .. })
    ));
    assert!(matches!(
        validate_relative_path("../escape"),
        Err(PathValidationError::ParentTraversal { .. })
    ));
    let long_component = "a".repeat(256);
    assert!(matches!(
        validate_relative_path(&long_component),
        Err(PathValidationError::ComponentTooLong { .. })
    ));
    assert!(matches!(
        validate_relative_path("a\\b"),
        Err(PathValidationError::Backslash { .. })
    ));
    assert!(matches!(
        validate_relative_path("a/b\\c"),
        Err(PathValidationError::Backslash { .. })
    ));
    assert!(matches!(
        validate_relative_path("a\0b"),
        Err(PathValidationError::Nul)
    ));
    assert!(matches!(
        validate_relative_path("a\nb"),
        Err(PathValidationError::ControlCharacter { .. })
    ));
    assert!(matches!(
        validate_relative_path("a\x07b"),
        Err(PathValidationError::ControlCharacter { .. })
    ));
    assert!(matches!(
        validate_relative_path("a\x7fb"),
        Err(PathValidationError::ControlCharacter { .. })
    ));
    for tilde in ["~", "~/x", "a/~/b", "~user/file"] {
        assert!(matches!(
            validate_relative_path(tilde),
            Err(PathValidationError::Tilde { .. })
        ));
    }
}

#[test]
fn resolve_contained_handles_read_write_and_missing_components() {
    let temp = tempdir().expect("tempdir");
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("a/b")).expect("create root dirs");
    let existing = root.join("a/b/file.txt");
    fs::write(&existing, b"hello").expect("write nested file");
    fs::write(root.join("plain"), b"file").expect("write plain file");

    assert_eq!(
        resolve_contained_read(&root, "a/b/file.txt").expect("read path"),
        existing
    );
    assert_eq!(
        contained_path(&root, "a/b/file.txt", ResolveMode::Read).expect("alias"),
        existing
    );
    assert_eq!(
        resolve_contained_write(&root, "a/new.txt").expect("missing final write"),
        root.join("a/new.txt")
    );
    assert_eq!(
        resolve_contained(&root, "missing/deep/new.txt", ResolveMode::Write)
            .expect("missing chain"),
        root.join("missing/deep/new.txt")
    );
    assert_eq!(
        resolve_contained(&root, "plain", ResolveMode::Write).expect("existing final write"),
        root.join("plain")
    );

    assert!(matches!(
        resolve_contained_read(&root, "a/missing.txt"),
        Err(ContainmentError::NotFound(_))
    ));
    assert!(matches!(
        resolve_contained_read(&root, "missing/file.txt"),
        Err(ContainmentError::NotFound(_))
    ));
    assert!(matches!(
        resolve_contained_read(&root, "a"),
        Err(ContainmentError::TargetIsDirectory(_))
    ));
    assert!(matches!(
        resolve_contained_write(&root, "a"),
        Err(ContainmentError::TargetIsDirectory(_))
    ));
    assert!(matches!(
        resolve_contained_write(&root, "plain/child.txt"),
        Err(ContainmentError::NotDirectory(_))
    ));
    assert!(matches!(
        resolve_contained_read(&root, "../root/plain"),
        Err(ContainmentError::InvalidPath(
            PathValidationError::ParentTraversal { .. }
        ))
    ));
    assert!(matches!(
        resolve_contained_write(&root, "/etc/passwd"),
        Err(ContainmentError::InvalidPath(
            PathValidationError::Absolute { .. }
        ))
    ));

    let missing_root = temp.path().join("missing-root");
    assert!(matches!(
        resolve_contained_read(&missing_root, "file.txt"),
        Err(ContainmentError::MissingRoot(_))
    ));
    assert!(matches!(
        resolve_contained_write(&missing_root, "file.txt"),
        Err(ContainmentError::MissingRoot(_))
    ));
    assert!(matches!(
        resolve_contained_read(Path::new(""), "file.txt"),
        Err(ContainmentError::EmptyRoot)
    ));

    let file_root = temp.path().join("root-file");
    fs::write(&file_root, b"not a directory").expect("write root file");
    assert!(matches!(
        resolve_contained_read(&file_root, "file.txt"),
        Err(ContainmentError::RootNotDirectory(_))
    ));
}

#[cfg(unix)]
#[test]
fn contained_read_write_and_mirror_reject_symlink_escapes() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let root = temp.path().join("root");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&root).expect("root dir");
    fs::create_dir_all(&outside).expect("outside dir");
    let secret = outside.join("secret.txt");
    fs::write(&secret, b"outside secret").expect("write secret");

    let linked_dir = root.join("linkdir");
    symlink(&outside, &linked_dir).expect("symlink dir");
    assert!(matches!(
        resolve_contained_read(&root, "linkdir/secret.txt"),
        Err(ContainmentError::SymlinkComponent(_))
    ));
    assert!(matches!(
        resolve_contained_write(&root, "linkdir/new.txt"),
        Err(ContainmentError::SymlinkComponent(_))
    ));
    assert!(matches!(
        write_contained_file_private(&root, "linkdir/new.txt", b"evil"),
        Err(ContainmentError::SymlinkComponent(_))
    ));
    assert!(!outside.join("new.txt").exists());

    let linked_file = root.join("file-link");
    symlink(&secret, &linked_file).expect("symlink file");
    assert!(matches!(
        resolve_contained_read(&root, "file-link"),
        Err(ContainmentError::SymlinkComponent(_))
    ));
    assert!(matches!(
        resolve_contained_write(&root, "file-link"),
        Err(ContainmentError::SymlinkComponent(_))
    ));
    assert!(matches!(
        write_contained_file(&root, "file-link", b"overwrite", FileMode::Default),
        Err(ContainmentError::SymlinkComponent(_))
    ));
    assert_eq!(fs::read(&secret).expect("secret intact"), b"outside secret");

    let dangling = root.join("dangling");
    symlink(outside.join("missing.txt"), &dangling).expect("dangling symlink");
    assert!(matches!(
        resolve_contained_write(&root, "dangling"),
        Err(ContainmentError::SymlinkComponent(_))
    ));
    assert!(matches!(
        write_contained_file_private(&root, "dangling", b"x"),
        Err(ContainmentError::SymlinkComponent(_))
    ));

    let symlink_root = temp.path().join("symlink-root");
    symlink(&outside, &symlink_root).expect("symlink root");
    assert!(matches!(
        resolve_contained_read(&symlink_root, "secret.txt"),
        Err(ContainmentError::SymlinkRoot(_))
    ));
    assert!(matches!(
        write_contained_file_private(&symlink_root, "new.txt", b"x"),
        Err(ContainmentError::SymlinkRoot(_))
    ));
    assert!(!outside.join("new.txt").exists());

    let mirror_root = temp.path().join("mirror-link-root");
    symlink(&outside, &mirror_root).expect("symlink mirror root");
    assert!(matches!(
        materialize_relative_symlink(&mirror_root, "Inbox/link.docx", "../../blobs/x"),
        Err(ContainmentError::SymlinkRoot(_))
    ));
    assert!(!outside.join("Inbox").exists());
}

#[test]
fn write_contained_file_creates_parents_and_is_atomic() {
    let temp = tempdir().expect("tempdir");
    let root = temp.path().join("new-root");
    let target = write_contained_file_private(&root, "exports/2026/note.md", b"first")
        .expect("write private contained file");
    assert_eq!(target, root.join("exports/2026/note.md"));
    assert_eq!(fs::read(&target).expect("read written"), b"first");
    assert!(root.join("exports/2026").is_dir());
    #[cfg(unix)]
    assert_mode_0600(&target);
    assert!(temporary_entries(&root).is_empty());

    write_contained_file_private(&root, "exports/2026/note.md", b"second")
        .expect("overwrite private contained file");
    assert_eq!(fs::read(&target).expect("read replaced"), b"second");
    #[cfg(unix)]
    assert_mode_0600(&target);
    assert!(temporary_entries(&root).is_empty());

    let default_target =
        write_contained_file(&root, "exports/default.txt", b"plain", FileMode::Default)
            .expect("write default contained file");
    assert_eq!(fs::read(&default_target).expect("read default"), b"plain");
    assert!(temporary_entries(&root).is_empty());

    let outside_file = temp.path().join("outside.txt");
    fs::write(&outside_file, b"keep").expect("write outside");
    assert!(matches!(
        write_contained_file_private(&root, "../outside.txt", b"escape"),
        Err(ContainmentError::InvalidPath(_))
    ));
    assert!(matches!(
        write_contained_file_private(&root, "/etc/passwd", b"escape"),
        Err(ContainmentError::InvalidPath(_))
    ));
    assert_eq!(fs::read(&outside_file).expect("outside untouched"), b"keep");

    let directory = root.join("directory");
    fs::create_dir_all(&directory).expect("create dir target");
    assert!(matches!(
        write_contained_file_private(&root, "directory", b"x"),
        Err(ContainmentError::TargetIsDirectory(_))
    ));
    fs::write(root.join("regular"), b"x").expect("write regular");
    assert!(matches!(
        write_contained_file_private(&root, "regular/child.txt", b"x"),
        Err(ContainmentError::NotDirectory(_))
    ));

    let file_root = temp.path().join("file-root");
    fs::write(&file_root, b"file").expect("write file root");
    assert!(matches!(
        write_contained_file_private(&file_root, "nested/file.txt", b"x"),
        Err(ContainmentError::RootNotDirectory(_))
    ));
    assert!(temporary_entries(&root).is_empty());
}

#[cfg(unix)]
#[test]
fn materialize_relative_symlink_creates_replaces_and_rejects_invalid_targets() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let cache = temp.path().join("cache");
    let blobs = cache.join("blobs");
    fs::create_dir_all(&blobs).expect("create blobs");
    let bundle = blobs.join("bundle");
    fs::write(&bundle, b"blob content").expect("write blob target");
    let mirror_root = cache.join("mirror");
    let relative_target = "../../../blobs/bundle";

    let link_path =
        materialize_relative_symlink(&mirror_root, "Inbox/Drafts/S3.docx", relative_target)
            .expect("materialize mirror symlink");
    assert_eq!(link_path, mirror_root.join("Inbox/Drafts/S3.docx"));
    let metadata = fs::symlink_metadata(&link_path).expect("link metadata");
    assert!(metadata.file_type().is_symlink());
    assert_eq!(
        fs::read_link(&link_path).expect("read link"),
        PathBuf::from(relative_target)
    );
    assert_eq!(fs::read(&link_path).expect("follow link"), b"blob content");
    assert!(temporary_entries(&mirror_root).is_empty());

    let replacement_target = "../../../blobs/other";
    fs::write(blobs.join("other"), b"replacement blob").expect("write replacement target");
    materialize_relative_symlink(&mirror_root, "Inbox/Drafts/S3.docx", replacement_target)
        .expect("replace mirror symlink");
    assert_eq!(
        fs::read_link(&link_path).expect("read replaced link"),
        PathBuf::from(replacement_target)
    );
    assert_eq!(
        fs::read(&link_path).expect("follow replaced link"),
        b"replacement blob"
    );

    let regular_path = mirror_root.join("plain.txt");
    fs::write(&regular_path, b"old regular file").expect("write regular mirror file");
    materialize_relative_symlink(&mirror_root, "plain.txt", "../blobs/bundle")
        .expect("replace regular file with symlink");
    assert!(fs::symlink_metadata(&regular_path)
        .expect("metadata")
        .file_type()
        .is_symlink());
    assert_eq!(
        fs::read_link(&regular_path).expect("read plain link"),
        PathBuf::from("../blobs/bundle")
    );
    assert_eq!(
        fs::read(&regular_path).expect("follow plain link"),
        b"blob content"
    );

    let directory = mirror_root.join("kept-directory");
    fs::create_dir_all(&directory).expect("create mirror dir");
    assert!(matches!(
        materialize_relative_symlink(&mirror_root, "kept-directory", "../../blobs/bundle"),
        Err(ContainmentError::TargetIsDirectory(_))
    ));
    assert!(directory.is_dir());

    assert!(matches!(
        materialize_relative_symlink(&mirror_root, "../escape", "../../blobs/bundle"),
        Err(ContainmentError::InvalidPath(
            PathValidationError::ParentTraversal { .. }
        ))
    ));
    assert!(matches!(
        materialize_relative_symlink(&mirror_root, "/abs/path", "../../blobs/bundle"),
        Err(ContainmentError::InvalidPath(
            PathValidationError::Absolute { .. }
        ))
    ));
    for target in ["/etc/passwd", "../", "..", "a/./b", "a//b", "a\\b", "a\0b"] {
        assert!(
            matches!(
                materialize_relative_symlink(&mirror_root, "Inbox/invalid-target", target),
                Err(ContainmentError::InvalidLinkTarget { .. })
            ),
            "target {target:?} should be rejected"
        );
    }

    let outside = temp.path().join("outside");
    fs::create_dir_all(&outside).expect("create outside");
    let escape_dir = mirror_root.join("escape-dir");
    symlink(&outside, &escape_dir).expect("symlink mirror parent");
    assert!(matches!(
        materialize_relative_symlink(&mirror_root, "escape-dir/evil.txt", "../../blobs/bundle"),
        Err(ContainmentError::SymlinkComponent(_))
    ));
    assert!(!outside.join("evil.txt").exists());
    assert!(temporary_entries(&mirror_root).is_empty());
}
