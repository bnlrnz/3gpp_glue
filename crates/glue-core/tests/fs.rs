use std::fs;

use glue_core::fs::{
    atomic_write, atomic_write_create_parents, atomic_write_private, read_to_string_limited,
    FsError,
};
use tempfile::tempdir;

#[test]
fn atomic_write_replaces_existing_content_without_temp_leftovers() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("data.txt");

    atomic_write(&path, b"first").expect("initial write");
    assert_eq!(fs::read(&path).expect("read"), b"first");

    atomic_write(&path, b"second version").expect("replace");
    assert_eq!(fs::read(&path).expect("read"), b"second version");

    let entries: Vec<_> = fs::read_dir(dir.path())
        .expect("read dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("data.txt")]);
}

#[cfg(unix)]
#[test]
fn atomic_write_preserves_existing_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("data.txt");
    fs::write(&path, b"old").expect("seed file");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("chmod");

    atomic_write(&path, b"new").expect("replace");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o640);
}

#[test]
fn atomic_write_requires_parent_but_explicit_helper_creates_it() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("nested").join("deep").join("data.txt");

    let error = atomic_write(&path, b"content").expect_err("missing parent fails");
    assert!(matches!(error, FsError::Io { .. }));
    assert!(!path.exists());
    assert!(!dir.path().join("nested").exists());

    atomic_write_create_parents(&path, b"content").expect("create parents and write");
    assert_eq!(fs::read_to_string(&path).expect("read"), "content");
}

#[cfg(unix)]
#[test]
fn atomic_write_private_sets_mode_0600() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("secret.txt");
    atomic_write_private(&path, b"token").expect("private write");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // Replacing a wider-mode file with a private write tightens it back to 0600.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
    atomic_write_private(&path, b"new token").expect("private replace");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(fs::read_to_string(&path).expect("read"), "new token");
}

#[test]
fn atomic_write_rejects_directory_destination() {
    let dir = tempdir().expect("tempdir");
    let destination = dir.path().join("a-directory");
    fs::create_dir(&destination).expect("create dir");

    let error = atomic_write(&destination, b"nope").expect_err("directory rejected");
    assert!(matches!(error, FsError::DestinationIsDirectory { .. }));
    assert!(destination.is_dir());

    let entries: Vec<_> = fs::read_dir(dir.path())
        .expect("read dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("a-directory")]);
}

#[test]
fn read_to_string_limited_enforces_bound() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("limited.txt");
    fs::write(&path, "héllo").expect("seed file");
    let bytes_len = "héllo".len();

    assert_eq!(
        read_to_string_limited(&path, bytes_len).expect("exact limit allowed"),
        "héllo"
    );
    let error = read_to_string_limited(&path, bytes_len - 1).expect_err("over limit rejected");
    assert!(matches!(error, FsError::TooLarge { limit, .. } if limit == bytes_len - 1));

    let invalid = dir.path().join("invalid.bin");
    fs::write(&invalid, [0xff, 0xfe]).expect("seed invalid utf8");
    let error = read_to_string_limited(&invalid, 10).expect_err("invalid utf8 rejected");
    assert!(matches!(error, FsError::InvalidUtf8 { .. }));
}
