//! Bounded fixed-argv child-process runner.
//!
//! [`run_process`] runs a single program with an explicit argument vector and
//! no shell interpretation. The child inherits the parent environment with
//! [`ProcessSpec::env`] overrides, receives a null stdin and has stdout/stderr
//! captured concurrently by bounded tail readers, so a chatty child cannot
//! fill a pipe and deadlock while memory use stays bounded.
//!
//! The child is placed in its own process group. When it exceeds
//! [`ProcessSpec::timeout`] the whole group is terminated with `SIGKILL` and
//! reaped, so shell grandchildren do not survive as orphans.
//!
//! Output capture keeps only the last [`ProcessSpec::max_output_bytes`] bytes
//! of the completed stream data. stdout is placed before stderr
//! deterministically, then the combined tail is truncated to the same byte
//! limit and decoded as lossy UTF-8. This mirrors the legacy Hub
//! `(_tail(stdout, stderr))` behavior.
//!
//! OOM reporting is deliberately a suspicion only: on Unix, a process killed
//! by `SIGKILL` (9) or exiting with code 137 may have been killed by the kernel
//! OOM killer, but the runner never claims that with certainty.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::process::{kill_process_group, Pid, Signal};
use thiserror::Error;

use crate::error::GlueError;

/// Default child timeout (one hour), matching legacy Hub jobs.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3600);

/// Default maximum captured output bytes (8 KiB tail).
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024;

/// Timeout for draining pipe readers after the child has been reaped.
const READER_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Poll interval while waiting for the child to exit.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Default maximum captured output bytes (8 KiB tail).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = MAX_OUTPUT_BYTES;

/// `SIGKILL` on every Unix target supported by Glue.
const SIGKILL: i32 = 9;

/// Shell convention for a process killed by signal 9 (`128 + 9`).
const SIGKILL_EXIT_CODE: i32 = 137;

/// Errors from validating or running a child process.
#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("invalid process input: {0}")]
    InvalidInput(String),

    #[error("failed to spawn {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: io::Error,
    },

    #[error("failed to wait for {program}: {source}")]
    Wait {
        program: String,
        #[source]
        source: io::Error,
    },

    #[error("I/O error during {operation} for {program}: {source}")]
    Io {
        operation: &'static str,
        program: String,
        #[source]
        source: io::Error,
    },
}

impl From<ProcessError> for GlueError {
    fn from(error: ProcessError) -> Self {
        match error {
            ProcessError::InvalidInput(message) => GlueError::InvalidInput(message),
            ProcessError::Spawn { program, source } | ProcessError::Wait { program, source } => {
                GlueError::IoAt {
                    path: PathBuf::from(program),
                    source,
                }
            }
            ProcessError::Io {
                program, source, ..
            } => GlueError::IoAt {
                path: PathBuf::from(program),
                source,
            },
        }
    }
}

/// Specification of a bounded fixed-argv child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    /// Executable name or path. Never interpreted by a shell.
    pub program: String,
    /// Argument vector passed verbatim to the program.
    pub args: Vec<String>,
    /// Working directory; `None` inherits the parent's working directory.
    pub cwd: Option<PathBuf>,
    /// Environment overrides applied on top of the inherited parent env.
    pub env: BTreeMap<String, String>,
    /// Maximum wall-clock runtime before the process group is killed.
    pub timeout: Duration,
    /// Maximum captured output tail size in bytes.
    pub max_output_bytes: usize,
}

impl Default for ProcessSpec {
    fn default() -> Self {
        Self {
            program: String::new(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

impl ProcessSpec {
    /// Creates a process spec with the default timeout and output bound.
    pub fn new(
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// Sets the working directory.
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Adds or overrides one environment variable.
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Sets the wall-clock timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the maximum captured output tail size.
    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    /// Validates the program, arguments, environment and working directory.
    ///
    /// Programs must be non-empty and neither the program, its arguments, the
    /// environment, nor the working directory may contain NUL bytes. Empty
    /// argument strings are permitted because they are meaningful argv values.
    pub fn validate(&self) -> Result<(), ProcessError> {
        if self.program.trim().is_empty() {
            return Err(ProcessError::InvalidInput(
                "program must not be empty".to_owned(),
            ));
        }
        if self.program.contains('\0') {
            return Err(ProcessError::InvalidInput(
                "program must not contain NUL".to_owned(),
            ));
        }
        for (index, arg) in self.args.iter().enumerate() {
            if arg.contains('\0') {
                return Err(ProcessError::InvalidInput(format!(
                    "argument {index} must not contain NUL"
                )));
            }
        }
        for (key, value) in &self.env {
            if key.is_empty() || key.contains('=') || key.contains('\0') {
                return Err(ProcessError::InvalidInput(
                    "environment key must be non-empty and must not contain '=' or NUL".to_owned(),
                ));
            }
            if value.contains('\0') {
                return Err(ProcessError::InvalidInput(format!(
                    "environment value for {key:?} must not contain NUL"
                )));
            }
        }
        if self
            .cwd
            .as_ref()
            .is_some_and(|cwd| cwd.as_os_str().as_encoded_bytes().contains(&0))
        {
            return Err(ProcessError::InvalidInput(
                "working directory must not contain NUL".to_owned(),
            ));
        }
        Ok(())
    }

    /// Validates and runs this spec; see [`run_process`].
    pub fn run(&self) -> Result<ProcessOutcome, ProcessError> {
        run_process(self)
    }
}

/// Terminal status category of a child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProcessStatus {
    /// Process exited normally with this exit code (0 means success).
    Exited(i32),
    /// Process was terminated by this Unix signal number.
    Signaled(i32),
    /// Process exceeded its timeout and its process group was killed.
    TimedOut,
}

/// Result of a completed (or timed-out) bounded process run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutcome {
    /// True only when the process exited normally with code 0 in time.
    pub success: bool,
    /// Exit code when the process exited normally.
    pub exit_code: Option<i32>,
    /// Terminating signal number when the process was signalled.
    pub signal: Option<i32>,
    /// Human-readable name for `signal`, for example `SIGTERM`.
    pub signal_name: Option<String>,
    /// True when the timeout elapsed and the process group was killed.
    pub timed_out: bool,
    /// True when `SIGKILL` or exit code 137 suggests a possible OOM kill.
    ///
    /// This is only a signal/exit-code based suspicion, never a certainty.
    pub oom_suspected: bool,
    /// Bounded output tail (stdout then stderr, lossy UTF-8).
    pub output: String,
    /// Wall-clock runtime from spawn through reaping and output drain.
    pub duration: Duration,
}

impl ProcessOutcome {
    /// Classifies the outcome as exited, signalled or timed out.
    pub fn status(&self) -> ProcessStatus {
        if self.timed_out {
            ProcessStatus::TimedOut
        } else if let Some(signal) = self.signal {
            ProcessStatus::Signaled(signal)
        } else {
            ProcessStatus::Exited(self.exit_code.unwrap_or(0))
        }
    }
}

/// Runs `spec` with fixed argv, timeout and bounded output capture.
pub fn run_process(spec: &ProcessSpec) -> Result<ProcessOutcome, ProcessError> {
    spec.validate()?;
    let program = spec.program.clone();

    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }

    let started = Instant::now();
    let child = command.spawn().map_err(|source| ProcessError::Spawn {
        program: program.clone(),
        source,
    })?;
    let mut guard = ChildGuard::new(child);
    let pid = guard.pid;

    let stdout_pipe = guard
        .child_mut()
        .stdout
        .take()
        .ok_or_else(|| ProcessError::Io {
            operation: "capture stdout",
            program: program.clone(),
            source: io::Error::other("stdout pipe missing after spawn"),
        })?;
    let stderr_pipe = guard
        .child_mut()
        .stderr
        .take()
        .ok_or_else(|| ProcessError::Io {
            operation: "capture stderr",
            program: program.clone(),
            source: io::Error::other("stderr pipe missing after spawn"),
        })?;

    let stdout_reader = spawn_tail_reader(stdout_pipe, spec.max_output_bytes);
    let stderr_reader = spawn_tail_reader(stderr_pipe, spec.max_output_bytes);

    let deadline = started.checked_add(spec.timeout);
    let mut timed_out = false;
    let status = loop {
        match guard.child_mut().try_wait() {
            Ok(Some(status)) => {
                guard.mark_reaped();
                break status;
            }
            Ok(None) => {}
            Err(source) => {
                let _ = guard.kill_and_reap();
                let _ = finish_reader(stdout_reader, pid, spec.max_output_bytes);
                let _ = finish_reader(stderr_reader, pid, spec.max_output_bytes);
                return Err(ProcessError::Wait {
                    program: program.clone(),
                    source,
                });
            }
        }

        if let Some(deadline) = deadline {
            let now = Instant::now();
            if now >= deadline {
                timed_out = true;
                match guard.kill_and_reap() {
                    Ok(status) => break status,
                    Err(source) => {
                        let _ = finish_reader(stdout_reader, pid, spec.max_output_bytes);
                        let _ = finish_reader(stderr_reader, pid, spec.max_output_bytes);
                        return Err(ProcessError::Wait {
                            program: program.clone(),
                            source,
                        });
                    }
                }
            }
            thread::sleep((deadline - now).min(WAIT_POLL_INTERVAL));
        } else {
            thread::sleep(WAIT_POLL_INTERVAL);
        }
    };

    let stdout = finish_reader(stdout_reader, pid, spec.max_output_bytes);
    let stderr = finish_reader(stderr_reader, pid, spec.max_output_bytes);
    let output = combine_tails(stdout, stderr, spec.max_output_bytes);
    let duration = started.elapsed();

    let signal = status.signal();
    let exit_code = status.code();
    let oom_suspected =
        !timed_out && (signal == Some(SIGKILL) || exit_code == Some(SIGKILL_EXIT_CODE));
    Ok(ProcessOutcome {
        success: !timed_out && status.success(),
        exit_code,
        signal,
        signal_name: signal.map(signal_name),
        timed_out,
        oom_suspected,
        output,
        duration,
    })
}

/// Convenience alias for [`run_process`].
pub fn run(spec: &ProcessSpec) -> Result<ProcessOutcome, ProcessError> {
    run_process(spec)
}

/// Returns the conventional Unix signal name, or `signal {n}` when unknown.
pub fn signal_name(number: i32) -> String {
    let name = match number {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        16 => "SIGSTKFLT",
        17 => "SIGCHLD",
        18 => "SIGCONT",
        19 => "SIGSTOP",
        20 => "SIGTSTP",
        21 => "SIGTTIN",
        22 => "SIGTTOU",
        23 => "SIGURG",
        24 => "SIGXCPU",
        25 => "SIGXFSZ",
        26 => "SIGVTALRM",
        27 => "SIGPROF",
        28 => "SIGWINCH",
        29 => "SIGIO",
        30 => "SIGPWR",
        31 => "SIGSYS",
        other => return format!("signal {other}"),
    };
    name.to_owned()
}

/// Formats a legacy-compatible one-line description of an unsuccessful process.
///
/// Timeout outcomes produce `"{label} timed out after {N}s"`. Non-zero exits
/// and signals include the elapsed seconds and timeout, and `SIGKILL` or exit
/// code 137 adds ` (possible OOM kill)`. A non-empty output tail is appended
/// after `":\n"`. `N` is `timeout.as_secs()` (truncated integer seconds).
pub fn describe_exit(
    label: &str,
    outcome: &ProcessOutcome,
    timeout: Duration,
    elapsed: Duration,
) -> String {
    let timeout_secs = timeout.as_secs();
    let elapsed_secs = elapsed.as_secs_f64();
    let mut message = if outcome.timed_out {
        format!("{label} timed out after {timeout_secs}s")
    } else if let Some(signal) = outcome.signal {
        let name = outcome
            .signal_name
            .clone()
            .unwrap_or_else(|| signal_name(signal));
        let mut message = format!(
            "{label} was killed by {name} ({signal}) after {elapsed_secs:.1}s (timeout: {timeout_secs}s)"
        );
        if signal == SIGKILL || outcome.oom_suspected {
            message.push_str(" (possible OOM kill)");
        }
        message
    } else if let Some(code) = outcome.exit_code {
        let mut message = format!(
            "{label} exited with {code} after {elapsed_secs:.1}s (timeout: {timeout_secs}s)"
        );
        if code == SIGKILL_EXIT_CODE || outcome.oom_suspected {
            message.push_str(" (possible OOM kill)");
        }
        message
    } else {
        format!(
            "{label} terminated unexpectedly after {elapsed_secs:.1}s (timeout: {timeout_secs}s)"
        )
    };
    if !outcome.output.is_empty() {
        message.push_str(":\n");
        message.push_str(&outcome.output);
    }
    message
}

struct ChildGuard {
    child: Child,
    pid: Pid,
    reaped: bool,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        let pid = Pid::from_child(&child);
        Self {
            child,
            pid,
            reaped: false,
        }
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    fn mark_reaped(&mut self) {
        self.reaped = true;
    }

    fn kill_and_reap(&mut self) -> io::Result<ExitStatus> {
        let _ = kill_process_group(self.pid, Signal::KILL);
        let _ = self.child.kill();
        let status = self.child.wait();
        if status.is_ok() {
            self.reaped = true;
        }
        status
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = kill_process_group(self.pid, Signal::KILL);
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

struct TailBuffer {
    limit: usize,
    bytes: VecDeque<u8>,
}

impl TailBuffer {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            bytes: VecDeque::new(),
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.limit == 0 {
            return;
        }
        if chunk.len() >= self.limit {
            self.bytes.clear();
            self.bytes.extend(&chunk[chunk.len() - self.limit..]);
            return;
        }
        let overflow = (self.bytes.len() + chunk.len()).saturating_sub(self.limit);
        for _ in 0..overflow {
            self.bytes.pop_front();
        }
        self.bytes.extend(chunk);
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes.into_iter().collect()
    }
}

struct TailReader {
    handle: JoinHandle<()>,
    receiver: mpsc::Receiver<TailBuffer>,
}

fn spawn_tail_reader<R: Read + Send + 'static>(
    mut reader: R,
    max_output_bytes: usize,
) -> TailReader {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut tail = TailBuffer::new(max_output_bytes);
        let mut chunk = [0_u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => tail.push(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = sender.send(tail);
    });
    TailReader { handle, receiver }
}

fn finish_reader(reader: TailReader, pid: Pid, max_output_bytes: usize) -> TailBuffer {
    match reader.receiver.recv_timeout(READER_DRAIN_TIMEOUT) {
        Ok(tail) => {
            let _ = reader.handle.join();
            tail
        }
        Err(RecvTimeoutError::Timeout) => {
            // A descendant kept stdout/stderr open after the direct child was
            // reaped. Terminate the leftover process group so the pipe closes.
            let _ = kill_process_group(pid, Signal::KILL);
            match reader.receiver.recv_timeout(Duration::from_millis(500)) {
                Ok(tail) => {
                    let _ = reader.handle.join();
                    tail
                }
                Err(_) => TailBuffer::new(max_output_bytes),
            }
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = reader.handle.join();
            TailBuffer::new(max_output_bytes)
        }
    }
}

fn combine_tails(stdout: TailBuffer, stderr: TailBuffer, max_output_bytes: usize) -> String {
    let mut combined = stdout.into_bytes();
    combined.extend(stderr.into_bytes());
    if combined.len() > max_output_bytes {
        let start = combined.len() - max_output_bytes;
        combined.drain(..start);
    }
    let mut text = String::from_utf8_lossy(&combined).into_owned();
    if text.len() > max_output_bytes {
        // Lossy replacement can expand invalid bytes; keep the byte bound.
        let mut start = text.len() - max_output_bytes;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text.drain(..start);
    }
    text
}
