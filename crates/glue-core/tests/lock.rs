use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

use glue_core::lock::{lock_file_name, lock_path};
use glue_core::{LockError, ResourceLock};
use tempfile::tempdir;

#[test]
fn same_resource_conflicts_and_release_allows_reacquire() {
    let dir = tempdir().expect("tempdir");
    let lock_dir = dir.path().join("missing").join("locks");

    let guard = ResourceLock::try_acquire(&lock_dir, "scas/rebuild")
        .expect("try")
        .expect("acquired");
    assert_eq!(guard.resource(), "scas/rebuild");
    assert_eq!(guard.path(), lock_path(&lock_dir, "scas/rebuild"));
    assert!(guard.path().starts_with(&lock_dir));
    assert!(lock_dir.is_dir());

    // Separate open handle in the same process conflicts.
    assert!(ResourceLock::try_acquire(&lock_dir, "scas/rebuild")
        .expect("second try")
        .is_none());
    assert!(matches!(
        ResourceLock::acquire(&lock_dir, "scas/rebuild"),
        Err(LockError::Busy { resource }) if resource == "scas/rebuild"
    ));

    drop(guard);
    let reacquired = ResourceLock::acquire(&lock_dir, "scas/rebuild").expect("reacquired");
    assert_eq!(reacquired.resource(), "scas/rebuild");
    drop(reacquired);
    ResourceLock::try_acquire(&lock_dir, "scas/rebuild")
        .expect("try after drop")
        .expect("free again");
}

#[test]
fn different_resources_do_not_conflict() {
    let dir = tempdir().expect("tempdir");
    let lock_dir = dir.path().join("locks");

    let a = ResourceLock::acquire(&lock_dir, "specs:archive/refresh").expect("a");
    let b = ResourceLock::acquire(&lock_dir, "specs:archive/refresh-other").expect("b");
    let c = ResourceLock::acquire(&lock_dir, "stats/run").expect("c");
    assert_ne!(a.path(), b.path());
    assert_ne!(a.path(), c.path());
    // Resources that sanitize to the same slug still differ by digest.
    let d = ResourceLock::acquire(&lock_dir, "a/b").expect("a/b");
    let e = ResourceLock::acquire(&lock_dir, "a-b").expect("a-b");
    assert_ne!(lock_file_name("a/b"), lock_file_name("a-b"));
    assert_ne!(d.path(), e.path());
}

#[test]
fn arbitrary_resource_names_stay_inside_lock_dir() {
    let dir = tempdir().expect("tempdir");
    let lock_dir = dir.path().join("locks");
    let long = "a".repeat(500);
    let resources = [
        "../../etc/passwd",
        "/absolute/path",
        "a/../b",
        "..",
        ".",
        "res with spaces",
        "res\\backslash",
        "café/naïve",
        "x\0y",
        long.as_str(),
    ];

    for resource in resources {
        let path = lock_path(&lock_dir, resource);
        assert_eq!(
            path.parent(),
            Some(lock_dir.as_path()),
            "resource {resource:?}"
        );
        let name = path
            .file_name()
            .expect("file name")
            .to_str()
            .expect("utf8 name");
        assert!(!name.contains('/'));
        assert!(!name.contains('\\'));
        assert!(!name.contains(".."));
        assert!(name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '.'));
        assert!(name.ends_with(".lock"));
        assert!(name.len() < 128);

        let guard = ResourceLock::acquire(&lock_dir, resource).expect("acquire sanitized");
        assert!(guard.path().starts_with(&lock_dir));
        assert!(guard.path().parent() == Some(lock_dir.as_path()));
    }

    // Empty or whitespace-only resources are rejected rather than mapped.
    for bad in ["", "   "] {
        assert!(matches!(
            ResourceLock::try_acquire(&lock_dir, bad),
            Err(LockError::EmptyResource)
        ));
    }
}

#[test]
fn lock_conflicts_across_processes() {
    let dir = tempdir().expect("tempdir");
    let lock_dir = dir.path().join("locks");
    let resource = "cross-process/resource";
    let exe = std::env::current_exe().expect("current test exe");

    let mut child = Command::new(&exe)
        .args(["--exact", "cross_process_child_helper", "--nocapture"])
        .env("GLUE_LOCK_CHILD_DIR", &lock_dir)
        .env("GLUE_LOCK_CHILD_RESOURCE", resource)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");

    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    let mut acquired = false;
    let mut transcript = String::new();
    loop {
        line.clear();
        let read = stdout.read_line(&mut line).expect("read child stdout");
        if read == 0 {
            break;
        }
        transcript.push_str(&line);
        if line.contains("CHILD_LOCK_ACQUIRED") {
            acquired = true;
            break;
        }
    }
    if !acquired {
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        let status = child.wait().expect("wait child");
        panic!("child did not acquire lock: status={status:?}, stdout={transcript:?}, stderr={stderr:?}");
    }

    // Child process holds the lock: parent must be blocked.
    assert!(ResourceLock::try_acquire(&lock_dir, resource)
        .expect("parent try")
        .is_none());
    assert!(matches!(
        ResourceLock::acquire(&lock_dir, resource),
        Err(LockError::Busy { .. })
    ));

    // Tell the child to exit, which releases its lock.
    {
        let mut stdin = child.stdin.take().expect("child stdin");
        stdin.write_all(b"\n").expect("signal child");
    }
    let status = child.wait().expect("wait child");
    assert!(status.success(), "child status: {status:?}");
    drop(stdout);

    let guard = ResourceLock::try_acquire(&lock_dir, resource)
        .expect("parent try after child")
        .expect("parent acquired after child exit");
    assert_eq!(guard.resource(), resource);
}

/// Helper test run in a child test process; does nothing in the normal suite.
#[test]
fn cross_process_child_helper() {
    let Ok(lock_dir) = std::env::var("GLUE_LOCK_CHILD_DIR") else {
        return;
    };
    let resource = std::env::var("GLUE_LOCK_CHILD_RESOURCE").expect("resource env");
    let _guard = ResourceLock::acquire(&lock_dir, &resource).expect("child acquire");
    println!("CHILD_LOCK_ACQUIRED");
    std::io::stdout().flush().expect("flush stdout");
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
}
