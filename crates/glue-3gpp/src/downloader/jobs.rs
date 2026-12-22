//! Archive preparation pipeline and bounded background job processor.
//!
//! [`process_archive`] mirrors the legacy `spec_downloader.process_archive`
//! flow: validate/extract the archive, convert documents to PDF when requested,
//! purge intermediates only on success, and always keep the ZIP when any step
//! fails. [`ArchiveProcessor`] runs that pipeline on a bounded worker pool with
//! at most `2 * jobs` pending archives so long download runs do not accumulate
//! unbounded queued work.

use std::any::Any;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use thiserror::Error;

use crate::downloader::archive::{extract_spec, ZipLimits};
use crate::downloader::convert::DocConverter;

/// Default per-document conversion timeout (legacy `CONVERSION_TIMEOUT`).
pub const DEFAULT_CONVERSION_TIMEOUT: Duration = Duration::from_secs(600);

/// Options controlling archive preparation.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessOptions {
    /// Extract `.doc`/`.docx` documents even when PDF conversion is disabled.
    pub extract: bool,
    /// Convert every extracted document to PDF and record the PDF paths.
    pub pdf: bool,
    /// Remove source documents after successful conversion, and remove the ZIP
    /// only when every requested step succeeded.
    pub purge: bool,
    /// Timeout passed to the converter for each document.
    pub timeout: Duration,
    /// ZIP validation/extraction limits.
    pub limits: ZipLimits,
}

impl Default for ProcessOptions {
    fn default() -> Self {
        Self {
            extract: false,
            pdf: false,
            purge: false,
            timeout: DEFAULT_CONVERSION_TIMEOUT,
            limits: ZipLimits::default(),
        }
    }
}

/// Result of processing one archive.
///
/// `failures` contains human-readable detail strings that include the archive
/// stem and the concrete reason; `failure_count` is the number of entries in
/// `failures`. `extracted` records every extracted document path (including
/// documents later purged after successful conversion); `converted` records
/// the final PDF paths returned by the converter.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessResult {
    pub success: bool,
    pub extracted: Vec<PathBuf>,
    pub converted: Vec<PathBuf>,
    pub failures: Vec<String>,
    pub failure_count: usize,
}

/// Aggregate summary returned by [`ArchiveProcessor::close`].
///
/// `failures` has one legacy-style detail line per failed archive (including
/// the archive stem and failure reason).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessorSummary {
    pub processed: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub failures: Vec<String>,
}

impl ProcessorSummary {
    /// Whether every processed archive succeeded.
    pub fn is_success(&self) -> bool {
        self.failed == 0
    }
}

/// Errors from submitting work to or constructing [`ArchiveProcessor`].
#[derive(Debug, Error)]
pub enum ProcessorError {
    #[error("archive processor requires at least one worker (jobs was 0)")]
    InvalidJobs,

    #[error("archive processor is closed")]
    Closed,

    #[error("failed to spawn archive worker thread: {0}")]
    SpawnThread(#[source] io::Error),
}

/// Processes one ZIP archive: extract, optionally convert to PDF, optionally
/// purge intermediates.
///
/// Mirrors legacy behavior:
/// - neither `extract` nor `pdf`: no-op success, archive untouched;
/// - extraction/validation failure: failure, archive and existing files kept;
/// - each document conversion failure is recorded and processing continues;
///   the failed source document is kept;
/// - `purge` deletes each source document after its successful conversion and
///   deletes the archive only when all requested steps succeeded.
pub fn process_archive(
    archive_path: &Path,
    out_dir: &Path,
    converter: &dyn DocConverter,
    options: &ProcessOptions,
) -> ProcessResult {
    if !options.extract && !options.pdf {
        return ProcessResult {
            success: true,
            ..ProcessResult::default()
        };
    }

    let stem = archive_stem(archive_path);
    let extracted = match extract_spec(archive_path, out_dir, &options.limits) {
        Ok(archive) => archive,
        Err(error) => {
            let result = ProcessResult::default();
            return with_failure(result, format!("{stem}: {error}; archive kept"));
        }
    };

    let mut result = ProcessResult {
        success: true,
        extracted: extracted.paths.clone(),
        ..ProcessResult::default()
    };

    if options.pdf {
        let mut converted = Vec::new();
        for doc_path in &extracted.paths {
            match converter.convert(doc_path, options.timeout) {
                Ok(pdf_path) => {
                    converted.push(pdf_path);
                    if options.purge {
                        if let Err(error) = remove_file_if_exists(doc_path) {
                            result = with_failure(
                                result,
                                format!(
                                    "{stem}: failed to remove source document {}: {error}",
                                    doc_path.display()
                                ),
                            );
                        }
                    }
                }
                Err(error) => {
                    let document = doc_path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| doc_path.display().to_string());
                    result = with_failure(
                        result,
                        format!(
                            "{stem}: conversion failed; source document kept for download \
                             ({document}: {error})"
                        ),
                    );
                }
            }
        }
        result.converted = converted;
    }

    if result.success && options.purge {
        if let Err(error) = remove_file_if_exists(archive_path) {
            result = with_failure(
                result,
                format!(
                    "{stem}: failed to remove archive {}: {error}",
                    archive_path.display()
                ),
            );
        }
    }

    result
}

fn with_failure(mut result: ProcessResult, message: String) -> ProcessResult {
    result.success = false;
    result.failures.push(message);
    result.failure_count = result.failures.len();
    result
}

fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn archive_stem(archive_path: &Path) -> String {
    if let Some(stem) = archive_path.file_stem() {
        return stem.to_string_lossy().into_owned();
    }
    if let Some(name) = archive_path.file_name() {
        return name.to_string_lossy().into_owned();
    }
    archive_path.display().to_string()
}

#[derive(Debug)]
struct Task {
    archive: PathBuf,
    out_dir: PathBuf,
}

#[derive(Debug)]
struct Completed {
    archive: PathBuf,
    result: ProcessResult,
}

#[derive(Debug, Default)]
struct SummaryAccumulator {
    processed: usize,
    succeeded: usize,
    failed: usize,
    failures: Vec<String>,
}

impl SummaryAccumulator {
    fn record(&mut self, completed: Completed) {
        self.processed += 1;
        if completed.result.success {
            self.succeeded += 1;
            return;
        }
        self.failed += 1;
        let message = if completed.result.failures.is_empty() {
            format!(
                "{}: conversion failed; source document kept for download",
                archive_stem(&completed.archive)
            )
        } else {
            completed.result.failures.join("; ")
        };
        self.failures.push(message);
    }
}

#[derive(Debug, Default)]
struct State {
    queue: VecDeque<Task>,
    /// Tasks submitted but not yet collected into `accumulator` (running,
    /// queued, or completed awaiting collection).
    pending: usize,
    completed: Vec<Completed>,
    accumulator: SummaryAccumulator,
    closing: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, State> {
    shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn drain_completed(state: &mut State) {
    let completed = std::mem::take(&mut state.completed);
    let count = completed.len();
    state.pending = state.pending.saturating_sub(count);
    for item in completed {
        state.accumulator.record(item);
    }
}

/// Bounded multi-worker archive processor.
///
/// At most `2 * jobs` archives are pending (running, queued or awaiting
/// collection) at a time. [`submit`](Self::submit) blocks when that bound is
/// reached, waiting for a completion, instead of growing an unbounded queue.
pub struct ArchiveProcessor {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    max_pending: usize,
    closed: bool,
}

impl ArchiveProcessor {
    /// Creates a processor with `jobs` worker threads.
    ///
    /// Returns [`ProcessorError::InvalidJobs`] if `jobs` is zero.
    pub fn new(
        jobs: usize,
        converter: Arc<dyn DocConverter>,
        options: ProcessOptions,
    ) -> Result<Self, ProcessorError> {
        if jobs == 0 {
            return Err(ProcessorError::InvalidJobs);
        }
        let max_pending = jobs.saturating_mul(2).max(1);
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
        });

        let mut workers = Vec::with_capacity(jobs);
        for index in 0..jobs {
            let worker_shared = Arc::clone(&shared);
            let worker_converter = Arc::clone(&converter);
            let worker_options = options.clone();
            let spawned = thread::Builder::new()
                .name(format!("glue-archive-{index}"))
                .spawn(move || worker_loop(worker_shared, worker_converter, worker_options));
            match spawned {
                Ok(handle) => workers.push(handle),
                Err(error) => {
                    {
                        let mut state = lock(&shared);
                        state.closing = true;
                    }
                    shared.wake.notify_all();
                    for handle in workers {
                        let _ = handle.join();
                    }
                    return Err(ProcessorError::SpawnThread(error));
                }
            }
        }

        Ok(Self {
            shared,
            workers,
            max_pending,
            closed: false,
        })
    }

    /// Number of worker threads.
    pub fn jobs(&self) -> usize {
        self.workers.len()
    }

    /// Maximum number of pending archives (`2 * jobs`).
    pub fn max_pending(&self) -> usize {
        self.max_pending
    }

    /// Submits one archive to be processed into `out_dir`.
    ///
    /// Blocks while `2 * jobs` archives are pending, collecting completed
    /// results until a slot is free. Returns [`ProcessorError::Closed`] after
    /// [`close`](Self::close) has begun.
    pub fn submit(
        &self,
        archive: impl AsRef<Path>,
        out_dir: impl AsRef<Path>,
    ) -> Result<(), ProcessorError> {
        let task = Task {
            archive: archive.as_ref().to_path_buf(),
            out_dir: out_dir.as_ref().to_path_buf(),
        };
        let mut state = lock(&self.shared);
        loop {
            if state.closing {
                return Err(ProcessorError::Closed);
            }
            drain_completed(&mut state);
            if state.pending < self.max_pending {
                state.queue.push_back(task);
                state.pending += 1;
                self.shared.wake.notify_all();
                return Ok(());
            }
            state = self
                .shared
                .wake
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Waits for all queued tasks, joins workers and returns the summary.
    pub fn close(mut self) -> ProcessorSummary {
        let summary = self.shutdown_and_join();
        self.closed = true;
        summary
    }

    fn shutdown_and_join(&mut self) -> ProcessorSummary {
        {
            let mut state = lock(&self.shared);
            state.closing = true;
            self.shared.wake.notify_all();
        }
        for handle in std::mem::take(&mut self.workers) {
            let _ = handle.join();
        }
        let mut state = lock(&self.shared);
        drain_completed(&mut state);
        let accumulator = std::mem::take(&mut state.accumulator);
        ProcessorSummary {
            processed: accumulator.processed,
            succeeded: accumulator.succeeded,
            failed: accumulator.failed,
            failures: accumulator.failures,
        }
    }
}

impl Drop for ArchiveProcessor {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.shutdown_and_join();
        self.closed = true;
    }
}

fn worker_loop(shared: Arc<Shared>, converter: Arc<dyn DocConverter>, options: ProcessOptions) {
    loop {
        let task = {
            let mut state = lock(&shared);
            loop {
                if let Some(task) = state.queue.pop_front() {
                    break Some(task);
                }
                if state.closing {
                    break None;
                }
                state = shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(task) = task else {
            return;
        };

        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            process_archive(&task.archive, &task.out_dir, converter.as_ref(), &options)
        }))
        .unwrap_or_else(|payload| panic_result(&task.archive, payload));

        let mut state = lock(&shared);
        state.completed.push(Completed {
            archive: task.archive,
            result,
        });
        shared.wake.notify_all();
    }
}

fn panic_result(archive: &Path, payload: Box<dyn Any + Send>) -> ProcessResult {
    let detail = if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    };
    let result = ProcessResult::default();
    with_failure(
        result,
        format!(
            "{}: archive worker panicked: {detail}",
            archive_stem(archive)
        ),
    )
}
