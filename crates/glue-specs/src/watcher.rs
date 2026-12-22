//! Background watcher that periodically rescans a [`SpecIndex`].
//!
//! The watcher mirrors the legacy Spec Butler daemon thread: it waits for the
//! effective scan interval, scans, and repeats until stopped. Stopping wakes
//! the waiting thread promptly through a condition variable and joins it, and
//! dropping the handle also stops the thread so tests and role shutdown do not
//! leak threads.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::store::{clamp_scan_interval, ScanOutcome, SpecIndex};

/// Run one synchronous scan (convenience for callers without a watcher).
pub fn scan_once(index: &SpecIndex) -> ScanOutcome {
    index.scan()
}

/// Start a background watcher for `index` at the clamped `interval_secs`.
pub fn start_watcher(index: Arc<SpecIndex>, interval_secs: f64) -> WatcherHandle {
    WatcherHandle::start(index, interval_secs)
}

/// Handle to a running background watcher thread.
pub struct WatcherHandle {
    stop: Arc<(Mutex<bool>, Condvar)>,
    running: Arc<AtomicBool>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl WatcherHandle {
    /// Spawn the watcher thread. The interval is clamped to at least
    /// [`crate::store::MIN_SCAN_INTERVAL`] and recorded as the index's
    /// effective scan interval.
    pub fn start(index: Arc<SpecIndex>, interval_secs: f64) -> Self {
        let effective = clamp_scan_interval(interval_secs);
        index.set_scan_interval_secs(effective);
        let interval =
            Duration::try_from_secs_f64(effective).unwrap_or_else(|_| Duration::from_secs(60));

        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let running = Arc::new(AtomicBool::new(true));
        let thread_stop = Arc::clone(&stop);
        let thread_running = Arc::clone(&running);
        let thread_index = Arc::clone(&index);

        let spawned = thread::Builder::new()
            .name("glue-specs-watcher".to_owned())
            .spawn(move || {
                let _guard = RunningGuard(thread_running);
                loop {
                    {
                        let stop_guard =
                            thread_stop.0.lock().unwrap_or_else(PoisonError::into_inner);
                        if *stop_guard {
                            break;
                        }
                        let (stop_guard, wait) = thread_stop
                            .1
                            .wait_timeout(stop_guard, interval)
                            .unwrap_or_else(PoisonError::into_inner);
                        if *stop_guard {
                            break;
                        }
                        if !wait.timed_out() {
                            continue;
                        }
                    }
                    thread_index.scan();
                }
            });

        let join = match spawned {
            Ok(handle) => Some(handle),
            Err(_) => {
                running.store(false, Ordering::Release);
                None
            }
        };
        Self {
            stop,
            running,
            join: Mutex::new(join),
        }
    }

    /// Signal the watcher to stop, wake it immediately and join the thread.
    /// Calling this more than once is harmless.
    pub fn stop(&self) {
        {
            let mut stop = self.stop.0.lock().unwrap_or_else(PoisonError::into_inner);
            *stop = true;
        }
        self.stop.1.notify_all();
        let join = {
            let mut slot = self.join.lock().unwrap_or_else(PoisonError::into_inner);
            slot.take()
        };
        if let Some(handle) = join {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
        self.running.store(false, Ordering::Release);
    }

    /// True while the watcher thread is running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// True once the watcher thread has stopped.
    pub fn is_stopped(&self) -> bool {
        !self.is_running()
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct RunningGuard(Arc<AtomicBool>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
