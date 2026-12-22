//! Injectable document-to-PDF conversion boundary.
//!
//! The downloader's only external converter is LibreOffice (`soffice`). It is
//! launched directly with a fixed argument vector (never through a shell), a
//! private temporary user profile, a temporary output directory on the same
//! filesystem as the source document, a bounded output capture and a hard
//! timeout that kills the whole process group (`SIGKILL`). The resulting PDF is
//! synced and atomically renamed over `<doc stem>.pdf`; any failure leaves an
//! existing PDF untouched and cleans up temporary directories.
//!
//! Tests inject [`DocConverter`] implementations or point [`SofficeConverter`]
//! at an executable fake script, so neither LibreOffice nor network access is
//! needed in CI.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use thiserror::Error;

/// Maximum bytes retained from each converter output stream (tail).
pub const MAX_CONVERTER_OUTPUT_BYTES: usize = 64 * 1024;
/// Maximum number of stderr/stdout lines included in an exit-status error.
const MAX_DETAIL_LINES: usize = 20;

/// Document-to-PDF converter boundary.
pub trait DocConverter: Send + Sync {
    /// Converts `doc_path` to a PDF, returning the final PDF path.
    ///
    /// Implementations must preserve any existing PDF at the destination when
    /// conversion fails and must not delete the source document.
    fn convert(&self, doc_path: &Path, timeout: Duration) -> Result<PathBuf, ConvertError>;
}

/// Typed conversion errors.
#[derive(Debug, Error)]
pub enum ConvertError {
    #[error("soffice not found; install LibreOffice or configure a converter")]
    NotFound,

    #[error("converter {path} is not executable")]
    NotExecutable { path: PathBuf },

    #[error("source document {path} does not exist")]
    SourceNotFound { path: PathBuf },

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to spawn converter {program}: {source}")]
    Spawn {
        program: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("converter failed ({reason}); stderr: {stderr}")]
    ExitStatus { reason: String, stderr: String },

    #[error("conversion of {doc} timed out after {seconds:.1}s")]
    Timeout { doc: PathBuf, seconds: f64 },

    #[error("converter reported success but the output PDF is missing: {expected}")]
    MissingOutput { expected: PathBuf },

    #[error("converter output {path} is not a regular file")]
    InvalidOutput { path: PathBuf },
}

/// LibreOffice (`soffice`) converter using fixed argv and a private profile.
#[derive(Debug, Clone)]
pub struct SofficeConverter {
    soffice_path: PathBuf,
    extra_env: Vec<(OsString, OsString)>,
}

impl SofficeConverter {
    /// Creates a converter that executes `soffice_path`.
    pub fn new(soffice_path: impl Into<PathBuf>) -> Self {
        Self {
            soffice_path: soffice_path.into(),
            extra_env: Vec::new(),
        }
    }

    /// Discovers `soffice` in the current `PATH`.
    pub fn discover() -> Option<Self> {
        let path_var = std::env::var_os("PATH")?;
        Self::discover_in_path(&path_var)
    }

    /// Discovers `soffice` in the given `PATH`-formatted value.
    ///
    /// Entries are split with [`std::env::split_paths`] and checked for an
    /// executable regular file; no shell is involved.
    pub fn discover_in_path(path_var: &OsStr) -> Option<Self> {
        find_soffice_in_path(path_var).map(Self::new)
    }

    /// Adds an environment variable for the child process.
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.extra_env.push((key.into(), value.into()));
        self
    }

    /// Configured/converted `soffice` executable path.
    pub fn soffice_path(&self) -> &Path {
        &self.soffice_path
    }
}

/// Finds an executable `soffice` in a `PATH`-formatted value.
pub fn find_soffice_in_path(path_var: &OsStr) -> Option<PathBuf> {
    find_executable_in_path("soffice", path_var)
}

/// Finds an executable named `program` in a `PATH`-formatted value.
pub fn find_executable_in_path(program: &str, path_var: &OsStr) -> Option<PathBuf> {
    for directory in std::env::split_paths(path_var) {
        let directory = if directory.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            directory
        };
        let candidate = directory.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Builds the fixed `soffice` argument vector (excluding the program name).
///
/// The argument vector is:
/// `--headless --norestore -env:UserInstallation=file://<profile> --convert-to
/// pdf:writer_pdf_Export --outdir <out_dir> <doc_path>`.
pub fn soffice_args(profile: &Path, out_dir: &Path, doc_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("--headless"),
        OsString::from("--norestore"),
        OsString::from(format!("-env:UserInstallation={}", file_url(profile))),
        OsString::from("--convert-to"),
        OsString::from("pdf:writer_pdf_Export"),
        OsString::from("--outdir"),
        out_dir.as_os_str().to_os_string(),
        doc_path.as_os_str().to_os_string(),
    ]
}

fn file_url(path: &Path) -> String {
    if let Ok(url) = url::Url::from_directory_path(path) {
        return url.to_string();
    }
    if let Ok(absolute) = fs::canonicalize(path) {
        if let Ok(url) = url::Url::from_directory_path(&absolute) {
            return url.to_string();
        }
    }
    format!("file://{}", path.display())
}

impl DocConverter for SofficeConverter {
    fn convert(&self, doc_path: &Path, timeout: Duration) -> Result<PathBuf, ConvertError> {
        let metadata = fs::metadata(doc_path).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                ConvertError::SourceNotFound {
                    path: doc_path.to_path_buf(),
                }
            } else {
                ConvertError::Io {
                    path: doc_path.to_path_buf(),
                    source,
                }
            }
        })?;
        if !metadata.is_file() {
            return Err(ConvertError::SourceNotFound {
                path: doc_path.to_path_buf(),
            });
        }

        let parent = doc_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        let Some(stem) = doc_path.file_stem() else {
            return Err(ConvertError::SourceNotFound {
                path: doc_path.to_path_buf(),
            });
        };
        let mut pdf_name = stem.to_os_string();
        pdf_name.push(".pdf");

        // Private temporary profile and sibling output directory. Both are
        // removed by their guards on every exit path.
        let profile = tempfile::Builder::new()
            .prefix(".glue-soffice-profile-")
            .tempdir()
            .map_err(|source| ConvertError::Io {
                path: std::env::temp_dir(),
                source,
            })?;
        let profile_path =
            fs::canonicalize(profile.path()).unwrap_or_else(|_| profile.path().to_path_buf());

        let output_dir = tempfile::Builder::new()
            .prefix(".glue-convert-")
            .tempdir_in(parent)
            .map_err(|source| ConvertError::Io {
                path: parent.to_path_buf(),
                source,
            })?;

        let mut command = Command::new(&self.soffice_path);
        command
            .args(soffice_args(&profile_path, output_dir.path(), doc_path))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &self.extra_env {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        // A freshly written/replaced converter executable can transiently
        // return ETXTBSY when another thread is briefly holding the file open
        // for writing. Retry that specific error a few times; all other spawn
        // errors are reported immediately.
        let mut spawn_attempt = 0;
        let mut child = loop {
            match command.spawn() {
                Ok(child) => break child,
                Err(source) if source.raw_os_error() == Some(26) && spawn_attempt < 5 => {
                    spawn_attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(source) => {
                    return Err(match source.kind() {
                        io::ErrorKind::NotFound => ConvertError::NotFound,
                        io::ErrorKind::PermissionDenied => ConvertError::NotExecutable {
                            path: self.soffice_path.clone(),
                        },
                        _ => ConvertError::Spawn {
                            program: self.soffice_path.clone(),
                            source,
                        },
                    });
                }
            }
        };

        let stdout_reader = child.stdout.take().map(spawn_tail_reader);
        let stderr_reader = child.stderr.take().map(spawn_tail_reader);

        let wait_result = wait_for_child(&mut child, timeout);

        let deadline = Instant::now() + Duration::from_secs(2);
        let stdout = poll_reader(stdout_reader, deadline);
        let stderr = poll_reader(stderr_reader, deadline);
        let pipes_stuck = stdout.is_pending() || stderr.is_pending();
        if pipes_stuck {
            // A descendant kept stdout/stderr open after the main process
            // exited (or timed out); clean up the process group so reader
            // threads can finish.
            kill_process_group(&mut child);
            let _ = child.wait();
        }
        let stdout = stdout.finish();
        let stderr = stderr.finish();

        match wait_result {
            Err(source) => Err(ConvertError::Io {
                path: doc_path.to_path_buf(),
                source,
            }),
            Ok(WaitOutcome::TimedOut) => Err(ConvertError::Timeout {
                doc: doc_path.to_path_buf(),
                seconds: timeout.as_secs_f64(),
            }),
            Ok(WaitOutcome::Exited(status)) => {
                if !status.success() {
                    let reason = describe_exit_status(&status);
                    let details = if stderr.trim().is_empty() {
                        &stdout
                    } else {
                        &stderr
                    };
                    return Err(ConvertError::ExitStatus {
                        reason,
                        stderr: tail_lines(details, MAX_DETAIL_LINES),
                    });
                }

                let expected = output_dir.path().join(&pdf_name);
                match fs::symlink_metadata(&expected) {
                    Ok(metadata) if metadata.file_type().is_file() => {}
                    Ok(_) => {
                        return Err(ConvertError::InvalidOutput { path: expected });
                    }
                    Err(source) if source.kind() == io::ErrorKind::NotFound => {
                        return Err(ConvertError::MissingOutput { expected });
                    }
                    Err(source) => {
                        return Err(ConvertError::Io {
                            path: expected,
                            source,
                        });
                    }
                }

                let file = File::open(&expected).map_err(|source| ConvertError::Io {
                    path: expected.clone(),
                    source,
                })?;
                file.sync_all().map_err(|source| ConvertError::Io {
                    path: expected.clone(),
                    source,
                })?;
                drop(file);

                let final_pdf = doc_path.with_extension("pdf");
                fs::rename(&expected, &final_pdf).map_err(|source| ConvertError::Io {
                    path: final_pdf.clone(),
                    source,
                })?;
                if let Some(parent) = final_pdf.parent() {
                    if let Ok(directory) = File::open(parent) {
                        let _ = directory.sync_all();
                    }
                }
                Ok(final_pdf)
            }
        }
    }
}

enum WaitOutcome {
    Exited(ExitStatus),
    TimedOut,
}

fn wait_for_child(child: &mut Child, timeout: Duration) -> io::Result<WaitOutcome> {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(WaitOutcome::Exited(status));
        }
        if started.elapsed() >= timeout {
            kill_process_group(child);
            let _ = child.wait();
            return Ok(WaitOutcome::TimedOut);
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        thread::sleep(remaining.min(Duration::from_millis(20)));
    }
}

fn kill_process_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = rustix::process::Pid::from_child(child);
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
}

fn describe_exit_status(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("killed by signal {signal}");
        }
    }
    "terminated by signal".to_string()
}

struct TailReader {
    handle: JoinHandle<()>,
    receiver: mpsc::Receiver<String>,
}

fn spawn_tail_reader<R: Read + Send + 'static>(mut reader: R) -> TailReader {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        let mut tail: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    tail.extend_from_slice(&buffer[..read]);
                    if tail.len() > MAX_CONVERTER_OUTPUT_BYTES {
                        let excess = tail.len() - MAX_CONVERTER_OUTPUT_BYTES;
                        tail.drain(..excess);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = sender.send(String::from_utf8_lossy(&tail).into_owned());
    });
    TailReader { handle, receiver }
}

enum ReaderWait {
    Done(String),
    Pending(TailReader),
}

impl ReaderWait {
    fn is_pending(&self) -> bool {
        matches!(self, Self::Pending(_))
    }

    fn finish(self) -> String {
        match self {
            Self::Done(text) => text,
            Self::Pending(reader) => {
                let _ = reader.handle.join();
                reader.receiver.try_recv().unwrap_or_default()
            }
        }
    }
}

fn poll_reader(reader: Option<TailReader>, deadline: Instant) -> ReaderWait {
    let Some(TailReader { handle, receiver }) = reader else {
        return ReaderWait::Done(String::new());
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    match receiver.recv_timeout(remaining) {
        Ok(text) => {
            let _ = handle.join();
            ReaderWait::Done(text)
        }
        Err(RecvTimeoutError::Timeout) => ReaderWait::Pending(TailReader { handle, receiver }),
        Err(RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            ReaderWait::Done(String::new())
        }
    }
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n").trim().to_string()
}
