use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use glue_core::process::{
    describe_exit, run_process, signal_name, ProcessError, ProcessOutcome, ProcessSpec,
    ProcessStatus, DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_TIMEOUT,
};
use glue_core::GlueError;
use tempfile::tempdir;

struct EnvGuard {
    name: String,
}

impl EnvGuard {
    fn set(name: &str, value: &str) -> Self {
        std::env::set_var(name, value);
        Self {
            name: name.to_owned(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        std::env::remove_var(&self.name);
    }
}

fn sh(script: &str) -> ProcessSpec {
    ProcessSpec::new("sh", ["-c", script])
}

fn process_alive(pid: u32) -> bool {
    let stat_path = format!("/proc/{pid}/stat");
    let Ok(contents) = fs::read_to_string(stat_path) else {
        return false;
    };
    let Some(after_name) = contents.rfind(')').map(|index| &contents[index + 1..]) else {
        return false;
    };
    let state = after_name.trim_start().chars().next();
    !matches!(state, None | Some('Z') | Some('X'))
}

fn wait_until_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while process_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    !process_alive(pid)
}

#[test]
fn defaults_and_validation() {
    let defaults = ProcessSpec::default();
    assert_eq!(defaults.timeout, Duration::from_secs(3600));
    assert_eq!(defaults.timeout, DEFAULT_TIMEOUT);
    assert_eq!(defaults.max_output_bytes, 8 * 1024);
    assert_eq!(defaults.max_output_bytes, DEFAULT_MAX_OUTPUT_BYTES);
    assert!(defaults.args.is_empty());
    assert!(defaults.cwd.is_none());
    assert!(defaults.env.is_empty());

    let spec = ProcessSpec::new("echo", ["hello"])
        .with_cwd("/tmp")
        .with_env("A", "B")
        .with_timeout(Duration::from_millis(10))
        .with_max_output_bytes(5);
    assert_eq!(spec.program, "echo");
    assert_eq!(spec.args, ["hello"]);
    assert_eq!(spec.cwd.as_deref(), Some(Path::new("/tmp")));
    assert_eq!(spec.env.get("A").map(String::as_str), Some("B"));
    assert_eq!(spec.timeout, Duration::from_millis(10));
    assert_eq!(spec.max_output_bytes, 5);
    spec.validate().expect("valid spec");

    for bad in ["", "   ", "sh\0x"] {
        let spec = ProcessSpec::new(bad, ["-c", "true"]);
        assert!(
            matches!(spec.validate(), Err(ProcessError::InvalidInput(_))),
            "program {bad:?} should be rejected"
        );
        assert!(matches!(
            run_process(&spec),
            Err(ProcessError::InvalidInput(_))
        ));
    }

    let nul_arg = ProcessSpec::new("sh", ["-c", "bad\0arg"]);
    assert!(matches!(
        nul_arg.validate(),
        Err(ProcessError::InvalidInput(_))
    ));

    let mut envi = ProcessSpec::new("sh", ["-c", "true"]);
    envi.env.insert("A=B".to_owned(), "v".to_owned());
    assert!(matches!(
        envi.validate(),
        Err(ProcessError::InvalidInput(_))
    ));
    let mut envnul = ProcessSpec::new("sh", ["-c", "true"]);
    envnul.env.insert("A".to_owned(), "v\0".to_owned());
    assert!(matches!(
        envnul.validate(),
        Err(ProcessError::InvalidInput(_))
    ));
    let cwd_nul = ProcessSpec::new("sh", ["-c", "true"]).with_cwd("bad\0cwd");
    assert!(matches!(
        cwd_nul.validate(),
        Err(ProcessError::InvalidInput(_))
    ));

    // An empty argument string is a legitimate argv value.
    let empty_arg = ProcessSpec::new("sh", ["-c", "exit 0", ""]);
    empty_arg.validate().expect("empty arg allowed");
}

#[test]
fn success_combines_stdout_then_stderr() {
    let outcome =
        run_process(&sh("printf 'stdout-body'; printf 'stderr-tail' >&2")).expect("process runs");
    assert!(outcome.success);
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.signal, None);
    assert_eq!(outcome.signal_name, None);
    assert!(!outcome.timed_out);
    assert!(!outcome.oom_suspected);
    assert_eq!(outcome.output, "stdout-bodystderr-tail");
    assert_eq!(outcome.status(), ProcessStatus::Exited(0));
    assert!(outcome.duration < Duration::from_secs(5));
}

#[test]
fn output_tail_is_bounded_and_keeps_latest_bytes() {
    let stdout_only = sh("printf '0123456789ABCDEFGHIJ'")
        .with_max_output_bytes(12)
        .run()
        .expect("run");
    assert!(stdout_only.success);
    assert_eq!(stdout_only.output, "89ABCDEFGHIJ");

    let stderr_wins = sh("printf 'stdout-body'; printf 'stderr-tail' >&2")
        .with_max_output_bytes(11)
        .run()
        .expect("run");
    assert!(stderr_wins.success);
    assert_eq!(stderr_wins.output, "stderr-tail");

    let none = sh("printf 'ignored'")
        .with_max_output_bytes(0)
        .run()
        .expect("run");
    assert!(none.success);
    assert_eq!(none.output, "");

    // Invalid UTF-8 bytes are replaced lossily while keeping the byte bound.
    let lossy = sh("printf 'ok\\377tail'")
        .with_max_output_bytes(8)
        .run()
        .expect("run");
    assert!(lossy.success);
    assert!(lossy.output.len() <= 8);
    assert!(lossy.output.ends_with("tail"), "{:?}", lossy.output);
    assert!(lossy.output.contains('\u{FFFD}'), "{:?}", lossy.output);
}

#[test]
fn concurrent_large_output_does_not_deadlock_and_keeps_tail() {
    let script = "i=0; while [ \"$i\" -lt 100 ]; do \
        printf '%01000d' \"$i\"; printf '%01000d' \"$i\" >&2; i=$((i+1)); done; \
        printf 'STDERR-END' >&2";
    let outcome = sh(script)
        .with_timeout(Duration::from_secs(5))
        .with_max_output_bytes(32)
        .run()
        .expect("run");
    assert!(outcome.success, "output: {:?}", outcome.output);
    assert!(!outcome.timed_out);
    assert!(outcome.output.len() <= 32);
    assert!(
        outcome.output.ends_with("STDERR-END"),
        "{:?}",
        outcome.output
    );
    assert!(outcome.duration < Duration::from_secs(5));
}

#[test]
fn nonzero_exit_reports_code_elapsed_timeout_and_output() {
    let outcome = sh("printf 'failure-detail' >&2; exit 3")
        .with_timeout(Duration::from_secs(3600))
        .run()
        .expect("run");
    assert!(!outcome.success);
    assert_eq!(outcome.exit_code, Some(3));
    assert_eq!(outcome.signal, None);
    assert_eq!(outcome.signal_name, None);
    assert!(!outcome.timed_out);
    assert!(!outcome.oom_suspected);
    assert_eq!(outcome.output, "failure-detail");
    assert_eq!(outcome.status(), ProcessStatus::Exited(3));

    let described = describe_exit(
        "processor.py",
        &outcome,
        Duration::from_secs(3600),
        Duration::from_millis(1500),
    );
    assert_eq!(
        described,
        "processor.py exited with 3 after 1.5s (timeout: 3600s):\nfailure-detail"
    );
}

#[test]
fn signal_termination_reports_name_and_number() {
    let outcome = sh("kill -TERM $$").run().expect("run");
    assert!(!outcome.success);
    assert_eq!(outcome.exit_code, None);
    assert_eq!(outcome.signal, Some(15));
    assert_eq!(outcome.signal_name.as_deref(), Some("SIGTERM"));
    assert!(!outcome.timed_out);
    assert!(!outcome.oom_suspected);
    assert_eq!(outcome.status(), ProcessStatus::Signaled(15));

    let described = describe_exit(
        "worker",
        &outcome,
        Duration::from_secs(60),
        Duration::from_millis(250),
    );
    assert_eq!(
        described,
        "worker was killed by SIGTERM (15) after 0.2s (timeout: 60s)"
    );

    assert_eq!(signal_name(9), "SIGKILL");
    assert_eq!(signal_name(11), "SIGSEGV");
    assert_eq!(signal_name(99), "signal 99");
}

#[test]
fn sigkill_and_exit_137_report_possible_oom() {
    let killed = sh("kill -KILL $$").run().expect("run");
    assert!(!killed.success);
    assert_eq!(killed.exit_code, None);
    assert_eq!(killed.signal, Some(9));
    assert_eq!(killed.signal_name.as_deref(), Some("SIGKILL"));
    assert!(killed.oom_suspected);
    assert_eq!(killed.status(), ProcessStatus::Signaled(9));
    let described = describe_exit(
        "worker",
        &killed,
        Duration::from_secs(30),
        Duration::from_millis(100),
    );
    assert!(
        described.starts_with(
            "worker was killed by SIGKILL (9) after 0.1s (timeout: 30s) (possible OOM kill)"
        ),
        "{described}"
    );

    let exited = sh("exit 137").run().expect("run");
    assert!(!exited.success);
    assert_eq!(exited.exit_code, Some(137));
    assert_eq!(exited.signal, None);
    assert!(!exited.timed_out);
    assert!(exited.oom_suspected);
    let described = describe_exit(
        "worker",
        &exited,
        Duration::from_secs(30),
        Duration::from_millis(200),
    );
    assert!(
        described
            .starts_with("worker exited with 137 after 0.2s (timeout: 30s) (possible OOM kill)"),
        "{described}"
    );

    // A plain non-zero exit or other signal is not flagged as OOM.
    let plain = sh("exit 2").run().expect("run");
    assert!(!plain.oom_suspected);
    assert!(
        !describe_exit("x", &plain, Duration::from_secs(1), Duration::from_secs(1))
            .contains("possible OOM")
    );
}

#[test]
fn timeout_kills_child_and_grandchild_process_group() {
    let dir = tempdir().expect("tempdir");
    let pid_file = dir.path().join("pids.txt");
    let script = "sleep 30 & printf '%s\\n%s\\n' \"$$\" \"$!\" > \"$GLUE_PROC_PIDFILE\"; \
                  echo partial-output; wait";
    let spec = ProcessSpec::new("sh", ["-c", script])
        .with_env("GLUE_PROC_PIDFILE", pid_file.to_string_lossy())
        .with_timeout(Duration::from_millis(500));
    let started = Instant::now();
    let outcome = run_process(&spec).expect("run");
    let elapsed = started.elapsed();

    assert!(outcome.timed_out, "{outcome:?}");
    assert!(!outcome.success);
    assert!(!outcome.oom_suspected);
    assert_eq!(outcome.status(), ProcessStatus::TimedOut);
    assert!(
        outcome.output.contains("partial-output"),
        "output: {:?}",
        outcome.output
    );
    assert!(elapsed < Duration::from_secs(3), "timeout took {elapsed:?}");

    let described = describe_exit(
        "slow-job",
        &outcome,
        Duration::from_millis(500),
        outcome.duration,
    );
    assert!(
        described.starts_with("slow-job timed out after 0s:\n"),
        "{described}"
    );
    assert!(!described.contains("possible OOM"));
    assert!(described.contains("partial-output"));

    let pids_text = fs::read_to_string(&pid_file).expect("pid file written");
    let pids: Vec<u32> = pids_text
        .lines()
        .map(|line| line.trim().parse().expect("pid"))
        .collect();
    assert_eq!(
        pids.len(),
        2,
        "expected shell and sleep pids: {pids_text:?}"
    );
    for pid in pids {
        assert!(
            wait_until_dead(pid, Duration::from_secs(2)),
            "process {pid} survived timeout"
        );
    }
}

#[test]
fn zero_and_tiny_timeouts_are_safe() {
    let zero_started = Instant::now();
    let zero = ProcessSpec::new("sh", ["-c", "sleep 30"])
        .with_timeout(Duration::ZERO)
        .run()
        .expect("zero timeout run");
    assert!(zero.timed_out);
    assert!(!zero.success);
    assert!(!zero.oom_suspected);
    assert!(zero_started.elapsed() < Duration::from_secs(2));

    let tiny_started = Instant::now();
    let tiny = ProcessSpec::new("sh", ["-c", "sleep 30"])
        .with_timeout(Duration::from_millis(20))
        .run()
        .expect("tiny timeout run");
    assert!(tiny.timed_out);
    assert!(!tiny.success);
    assert!(!tiny.oom_suspected);
    assert!(tiny_started.elapsed() < Duration::from_secs(2));
}

#[test]
fn spawn_error_is_typed_and_maps_to_glue_error() {
    let program = "/nonexistent/glue-process-missing-binary".to_owned();
    let spec = ProcessSpec::new(program.clone(), ["--version"]);
    let error = run_process(&spec).expect_err("spawn must fail");
    match &error {
        ProcessError::Spawn {
            program: reported,
            source,
        } => {
            assert_eq!(reported, &program);
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    let glue: GlueError = error.into();
    match glue {
        GlueError::IoAt { path, .. } => assert_eq!(path, PathBuf::from(&program)),
        other => panic!("unexpected GlueError: {other:?}"),
    }
}

#[test]
fn env_override_and_cwd_behavior() {
    let dir = tempdir().expect("tempdir");
    let _inherit = EnvGuard::set("GLUE_PROC_TEST_INHERIT", "inherited");
    let _override = EnvGuard::set("GLUE_PROC_TEST_OVERRIDE", "parent");
    let expected_path = std::env::var("PATH").expect("PATH");

    let mut env = BTreeMap::new();
    env.insert("GLUE_PROC_TEST_OVERRIDE".to_owned(), "spec".to_owned());
    env.insert("GLUE_PROC_TEST_SPEC".to_owned(), "spec-only".to_owned());
    let mut spec = ProcessSpec::new(
        "sh",
        [
            "-c",
            "printf '%s\\n%s\\n%s\\n%s\\n' \"$PWD\" \"$GLUE_PROC_TEST_INHERIT\" \
             \"$GLUE_PROC_TEST_OVERRIDE\" \"$GLUE_PROC_TEST_SPEC\"; \
             printf '%s' \"$PATH\" | wc -c",
        ],
    )
    .with_cwd(dir.path())
    .with_timeout(Duration::from_secs(5));
    spec.env = env;
    let outcome = run_process(&spec).expect("run");
    assert!(outcome.success, "{outcome:?}");
    let lines: Vec<&str> = outcome.output.lines().collect();
    assert_eq!(lines.len(), 5, "output: {:?}", outcome.output);
    let expected_cwd = fs::canonicalize(dir.path()).expect("canonical cwd");
    let reported_cwd = fs::canonicalize(lines[0]).expect("canonical reported cwd");
    assert_eq!(reported_cwd, expected_cwd);
    assert_eq!(lines[1], "inherited");
    assert_eq!(lines[2], "spec");
    assert_eq!(lines[3], "spec-only");
    assert_eq!(lines[4], expected_path.len().to_string());
}

#[test]
fn describe_timeout_truncates_seconds_and_appends_tail() {
    let outcome = ProcessOutcome {
        success: false,
        exit_code: None,
        signal: Some(9),
        signal_name: Some("SIGKILL".to_owned()),
        timed_out: true,
        oom_suspected: false,
        output: "tail-marker".to_owned(),
        duration: Duration::from_millis(100),
    };
    assert_eq!(
        describe_exit(
            "job",
            &outcome,
            Duration::from_millis(1900),
            Duration::from_secs(99)
        ),
        "job timed out after 1s:\ntail-marker"
    );

    let empty = ProcessOutcome {
        output: String::new(),
        ..outcome
    };
    assert_eq!(
        describe_exit("job", &empty, Duration::from_secs(5), Duration::ZERO),
        "job timed out after 5s"
    );
}
