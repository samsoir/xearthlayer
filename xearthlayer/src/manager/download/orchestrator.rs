//! Multi-part download orchestrator.
//!
//! Coordinates downloading all parts of a package using a
//! semaphore-bounded sliding window. With `parallel_downloads = 1`,
//! the semaphore reduces this to one active download at a time while
//! keeping the same retry, progress, and cancellation semantics.
//!
//! # First-failure-wins abort (issue #187)
//!
//! When any part exhausts its retries, the orchestrator sets a shared
//! `should_abort` flag. Other workers observe the flag at boundaries
//! they can act on (after acquiring their semaphore permit, between
//! retry attempts, during backoff sleeps, and between read buffers of an
//! in-flight HTTP download) and exit early without starting or completing
//! further attempts.
//!
//! # External cancel
//!
//! The caller's [`CancelToken`] is polled by the main loop, which raises the
//! same `should_abort` flag. Every abort path therefore serves a cancel too,
//! and `download_all` reports [`ManagerError::Cancelled`].
//!
//! Cleanup of partial files on disk is the caller's responsibility
//! and is handled by [`crate::manager::install_guard::InstallTempGuard`]
//! at the installer level.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tracing::{debug, error, warn};

use super::http::HttpDownloader;
use super::progress::{DownloadProgressCallback, ProgressCounters, ProgressReporter};
use super::semaphore::CountingSemaphore;
use super::state::DownloadState;
use crate::manager::cancel::CancelToken;
use crate::manager::error::{ManagerError, ManagerResult};
use crate::manager::traits::{PackageDownloader, ProgressCallback};

/// Maximum number of attempts per part.
///
/// One initial attempt plus two retries.
const MAX_RETRIES: u8 = 3;

/// Base delay for exponential backoff (2 seconds).
const BASE_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Granularity at which workers wake from backoff to check the abort
/// flag. 100 ms is a good tradeoff between abort responsiveness and
/// thread wake-up overhead.
const ABORT_CHECK_GRANULARITY: Duration = Duration::from_millis(100);

/// Outcome of a single worker's attempt to download one part.
///
/// Sent over an `mpsc` channel so the main loop can act on the first
/// hard failure without waiting for every worker to finish.
#[derive(Debug)]
enum WorkerOutcome {
    /// Part downloaded successfully; carries the byte count.
    Success { bytes: u64 },
    /// Part exhausted all retries; carries the last error message
    /// and the part's filename for use in the user-facing error.
    Failed { error: String, filename: String },
    /// Worker observed the abort flag and exited without finishing.
    Aborted,
}

/// Result of a sleep that can be interrupted by the abort flag.
#[derive(Debug, PartialEq, Eq)]
enum SleepResult {
    /// Slept the full requested duration.
    Completed,
    /// Returned early because the abort flag became set.
    Aborted,
}

/// What an interruptible sleep does next.
#[derive(Debug, PartialEq, Eq)]
enum SleepStep {
    /// The abort flag is set: stop now.
    Aborted,
    /// The whole duration has passed.
    Completed,
    /// Sleep this long, then look again.
    Nap(Duration),
}

/// The next step of a sleep of `total` that has run for `elapsed`: an
/// abort wins, then a sleep that is done, else a nap of at most
/// [`ABORT_CHECK_GRANULARITY`].
fn sleep_step(elapsed: Duration, total: Duration, aborted: bool) -> SleepStep {
    if aborted {
        SleepStep::Aborted
    } else if elapsed >= total {
        SleepStep::Completed
    } else {
        SleepStep::Nap(ABORT_CHECK_GRANULARITY.min(total - elapsed))
    }
}

/// Sleep up to `total`, waking every [`ABORT_CHECK_GRANULARITY`] to
/// check `abort`. Returns immediately if `abort` is already set.
fn interruptible_sleep(total: Duration, abort: &AtomicBool) -> SleepResult {
    let start = Instant::now();
    loop {
        let aborted = abort.load(Ordering::SeqCst);
        match sleep_step(start.elapsed(), total, aborted) {
            SleepStep::Aborted => return SleepResult::Aborted,
            SleepStep::Completed => return SleepResult::Completed,
            SleepStep::Nap(nap) => thread::sleep(nap),
        }
    }
}

/// What a part's worker does after one attempt.
#[derive(Debug, PartialEq, Eq)]
enum AttemptStep {
    /// The part is downloaded; carries the byte count.
    Done(u64),
    /// The download was stopped: not a failed attempt, so no retry and no
    /// Failed state.
    Abort,
    /// The attempt failed: try attempt `next` after `delay`.
    Retry { next: u8, delay: Duration },
    /// The last attempt failed.
    GiveUp,
}

/// The step after attempt `attempt` (1-based) ended with `result`.
fn after_attempt(attempt: u8, result: &ManagerResult<u64>) -> AttemptStep {
    match result {
        Ok(bytes) => AttemptStep::Done(*bytes),
        Err(ManagerError::Cancelled) => AttemptStep::Abort,
        Err(_) if attempt < MAX_RETRIES => AttemptStep::Retry {
            next: attempt + 1,
            delay: retry_delay(attempt + 1),
        },
        Err(_) => AttemptStep::GiveUp,
    }
}

/// The backoff before attempt `attempt` (2 or more): 2 s, then 4 s.
fn retry_delay(attempt: u8) -> Duration {
    BASE_RETRY_DELAY * 2u32.pow(attempt as u32 - 2)
}

/// Whether attempt `attempt` gets a client, and so a connection, of its
/// own: every retry does, in case the shared connection is what failed
/// (see `HttpDownloader::for_retry`); a first attempt shares the client.
fn uses_fresh_client(attempt: u8) -> bool {
    attempt > 1
}

/// The parts' outcomes as the main loop receives them.
#[derive(Debug, Default, Clone)]
struct Tally {
    total_bytes: u64,
    completed: usize,
    failed_parts: Vec<usize>,
    /// The first hard failure: (filename, error).
    first_failure: Option<(String, String)>,
}

impl Tally {
    /// Record part `index`'s outcome. Returns true for the first hard
    /// failure, which raises the abort for every other part.
    fn record(&mut self, index: usize, outcome: WorkerOutcome) -> bool {
        match outcome {
            WorkerOutcome::Success { bytes } => {
                debug!(part_index = index, bytes, "part download completed");
                self.total_bytes += bytes;
                self.completed += 1;
                false
            }
            WorkerOutcome::Failed { error, filename } => {
                error!(
                    part_index = index,
                    filename = %filename,
                    attempts = MAX_RETRIES,
                    error = %error,
                    "part download failed (retries exhausted)"
                );
                self.failed_parts.push(index);
                if self.first_failure.is_none() {
                    self.first_failure = Some((filename, error));
                    true
                } else {
                    false
                }
            }
            WorkerOutcome::Aborted => {
                debug!(
                    part_index = index,
                    "part download aborted (sibling failed first)"
                );
                self.failed_parts.push(index);
                false
            }
        }
    }

    /// Write the tally into `state` and decide the download's result: a
    /// cancel wins, then the first failure, naming how many other parts
    /// also failed, else success.
    fn result(mut self, state: &mut DownloadState, cancelled: bool) -> ManagerResult<()> {
        // Sort failed_parts so the displayed list is deterministic across
        // runs (channel receive order is not guaranteed).
        self.failed_parts.sort_unstable();
        state.downloaded_parts = self.completed;
        state.bytes_downloaded = self.total_bytes;
        state.failed = self.failed_parts;

        // An external cancel ends with aborted parts and no failure of its
        // own. Without this it would look like a success.
        if cancelled {
            return Err(ManagerError::Cancelled);
        }

        // Surface a first-failure-specific error if anything failed.
        if let Some((filename, error)) = self.first_failure {
            let other_failures = state.failed.len().saturating_sub(1);
            let suffix = match other_failures {
                0 => String::new(),
                1 => " (1 other part also failed)".to_string(),
                n => format!(" ({} other parts also failed)", n),
            };
            return Err(ManagerError::DownloadFailed {
                url: filename,
                reason: format!("{}{}", error, suffix),
            });
        }

        Ok(())
    }
}

/// Multi-part download orchestrator.
///
/// Coordinates the download of all parts of a package with a
/// semaphore-bounded sliding window of concurrent workers.
#[derive(Debug)]
pub struct MultiPartDownloader {
    /// HTTP downloader for individual files.
    downloader: HttpDownloader,
    /// Number of parallel downloads (minimum 1).
    parallel_downloads: usize,
}

impl Default for MultiPartDownloader {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiPartDownloader {
    /// Create a new multi-part downloader with default settings.
    pub fn new() -> Self {
        Self {
            downloader: HttpDownloader::new(),
            parallel_downloads: 4,
        }
    }

    /// Create a new multi-part downloader with custom settings.
    pub fn with_settings(timeout: Duration, parallel_downloads: usize) -> Self {
        Self {
            downloader: HttpDownloader::with_timeout(timeout),
            parallel_downloads: parallel_downloads.max(1),
        }
    }

    /// A multi-part downloader over `downloader`. For tests that trust a
    /// loopback server's certificate; the application builds through `new`
    /// and `with_settings`.
    #[doc(hidden)]
    pub fn from_downloader(downloader: HttpDownloader, parallel_downloads: usize) -> Self {
        Self {
            downloader,
            parallel_downloads: parallel_downloads.max(1),
        }
    }

    /// Get the number of parallel downloads.
    pub fn parallel_downloads(&self) -> usize {
        self.parallel_downloads
    }

    /// Get a reference to the underlying HTTP downloader.
    pub fn downloader(&self) -> &HttpDownloader {
        &self.downloader
    }

    /// Query the total size of all parts via HEAD requests.
    ///
    /// This updates `state.total_size` with the sum of all part sizes.
    /// HEAD requests are made in parallel for efficiency.
    pub fn query_sizes(&self, state: &mut DownloadState) {
        if state.urls.is_empty() {
            return;
        }

        // Query sizes in parallel using threads
        let urls = state.urls.clone();
        let handles: Vec<_> = urls
            .into_iter()
            .map(|url| {
                let downloader = self.downloader.clone();
                thread::spawn(move || downloader.get_file_size(&url))
            })
            .collect();

        let sizes: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap_or(0)).collect();

        state.total_size = sizes.iter().sum();
        state.part_sizes = sizes
            .iter()
            .map(|&s| if s > 0 { Some(s) } else { None })
            .collect();
    }

    /// Download all parts of a package.
    ///
    /// Returns `Ok(())` if every part completed successfully. Returns
    /// [`ManagerError::DownloadFailed`] when one or more parts failed:
    /// the first hard failure is reported with its filename, error
    /// detail, and a parenthetical count of any other parts that also
    /// failed before the abort cascade completed.
    pub fn download_all(
        &self,
        state: &mut DownloadState,
        on_progress: Option<DownloadProgressCallback>,
        cancel: &CancelToken,
    ) -> ManagerResult<()> {
        let on_progress = on_progress.map(Arc::new);
        self.run_downloads(state, on_progress, cancel)
    }

    /// Spawn one worker per part, gate concurrency via a semaphore,
    /// collect results from a result channel, and abort all remaining
    /// workers on the first hard failure.
    fn run_downloads(
        &self,
        state: &mut DownloadState,
        on_progress: Option<Arc<DownloadProgressCallback>>,
        cancel: &CancelToken,
    ) -> ManagerResult<()> {
        let total_parts = state.total_parts;

        // Build filenames from destination paths.
        let filenames: Vec<String> = state
            .destinations
            .iter()
            .map(|d| {
                d.file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_else(|| format!("part_{}", 0))
            })
            .collect();

        // Shared progress counters with extended metadata.
        let counters = Arc::new(ProgressCounters::new_extended(
            total_parts,
            filenames.clone(),
            state.part_sizes.clone(),
        ));

        // Start the progress reporter if a callback was provided.
        let _reporter = on_progress
            .as_ref()
            .map(|cb| ProgressReporter::start_detailed(Arc::clone(&counters), Arc::clone(cb)));

        // Concurrency limiter and abort flag, both shared across workers.
        let semaphore = Arc::new(CountingSemaphore::new(self.parallel_downloads));
        let should_abort = Arc::new(AtomicBool::new(false));

        // Single producer per worker, consumed by main loop. The channel
        // closes naturally once every worker has dropped its tx clone.
        let (result_tx, result_rx) = mpsc::channel::<(usize, WorkerOutcome)>();

        let mut handles = Vec::with_capacity(total_parts);
        // Index-based loop: the body needs `i` for four parallel
        // indexed accesses (urls, checksums, destinations, filenames)
        // and as the part identifier in the channel message, so the
        // standard iter().enumerate() rewrite doesn't simplify.
        #[allow(clippy::needless_range_loop)]
        for i in 0..total_parts {
            let url = state.urls[i].clone();
            let checksum = state.checksums[i].clone();
            let dest = state.destinations[i].clone();
            let filename = filenames[i].clone();
            let counters = Arc::clone(&counters);
            let semaphore = Arc::clone(&semaphore);
            let should_abort = Arc::clone(&should_abort);
            let downloader = self.downloader.clone();
            let tx = result_tx.clone();

            let handle = thread::spawn(move || {
                let outcome = run_part_worker(
                    i,
                    url,
                    checksum,
                    dest,
                    filename,
                    downloader,
                    counters,
                    semaphore,
                    should_abort,
                );
                let _ = tx.send((i, outcome));
            });
            handles.push(handle);
        }
        // Drop our tx so the channel closes once every worker exits.
        drop(result_tx);

        // Receive results until the channel closes. On the first hard
        // failure, set the abort flag; subsequent workers will exit
        // promptly via their next abort check.
        let mut tally = Tally::default();
        loop {
            let (index, outcome) = match result_rx.recv_timeout(ABORT_CHECK_GRANULARITY) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if cancel.is_cancelled() {
                        should_abort.store(true, Ordering::SeqCst);
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            if tally.record(index, outcome) {
                should_abort.store(true, Ordering::SeqCst);
            }
        }

        // Drain JoinHandles for clean thread exit. Each handle has
        // already sent its result and its closure has returned, so
        // join() should not block — but we still call it to avoid
        // detached threads.
        for handle in handles {
            let _ = handle.join();
        }

        // Tell the progress reporter to emit a final snapshot and exit.
        counters.signal_done();

        tally.result(state, cancel.is_cancelled())
    }

    /// Retry failed downloads.
    ///
    /// Attempts to re-download any parts that failed in a previous attempt.
    pub fn retry_failed(&self, state: &mut DownloadState) -> ManagerResult<()> {
        let failed_indices = state.take_failures();

        for i in failed_indices {
            let url = &state.urls[i];
            let checksum = &state.checksums[i];
            let dest = &state.destinations[i];

            match self.downloader.download(url, dest, Some(checksum)) {
                Ok(bytes) => {
                    state.record_success(bytes);
                }
                Err(_) => {
                    state.record_failure(i);
                }
            }
        }

        if state.has_failures() {
            Err(ManagerError::DownloadFailed {
                url: format!("{} parts still failed", state.failure_count()),
                reason: format!("Parts {:?} failed to download after retry", state.failed),
            })
        } else {
            Ok(())
        }
    }
}

/// Per-part worker body. Returns the outcome instead of sending so
/// the calling thread can wrap it in the `(index, outcome)` channel
/// message exactly once.
#[allow(clippy::too_many_arguments)]
fn run_part_worker(
    i: usize,
    url: String,
    checksum: String,
    dest: std::path::PathBuf,
    filename: String,
    downloader: HttpDownloader,
    counters: Arc<ProgressCounters>,
    semaphore: Arc<CountingSemaphore>,
    should_abort: Arc<AtomicBool>,
) -> WorkerOutcome {
    // Acquire permit — blocks until a slot is available. Workers that
    // were queued behind in-flight ones will wake here, then immediately
    // observe the abort flag below.
    let _permit = semaphore.acquire();

    if should_abort.load(Ordering::SeqCst) {
        return WorkerOutcome::Aborted;
    }

    counters.set_part_state(i, 1); // Downloading
    counters.set_part_attempt(i, 1);

    debug!(part_index = i, filename = %filename, url = %url, "part download started");

    let mut last_error = String::new();
    let mut attempt = 1;
    // The backoff before this attempt; none before the first.
    let mut backoff: Option<Duration> = None;

    loop {
        if let Some(delay) = backoff {
            warn!(
                part_index = i,
                filename = %filename,
                attempt,
                error = %last_error,
                "part download retry"
            );
            counters.set_part_state(i, 4); // Retrying
            counters.set_part_attempt(i, attempt);
            counters.update_part(i, 0); // Reset byte counter for retry

            // Exponential backoff (`retry_delay`), but interruptible.
            if interruptible_sleep(delay, &should_abort) == SleepResult::Aborted {
                std::fs::remove_file(&dest).ok();
                return WorkerOutcome::Aborted;
            }

            counters.set_part_state(i, 1); // Back to downloading
        }

        // Recheck abort just before kicking off another HTTP request,
        // so a flag set during backoff doesn't leak an extra attempt.
        if should_abort.load(Ordering::SeqCst) {
            std::fs::remove_file(&dest).ok();
            return WorkerOutcome::Aborted;
        }

        // Per-download progress callback updates the shared counter.
        let counters_clone = Arc::clone(&counters);
        let progress_cb: ProgressCallback = Box::new(move |downloaded: u64, _total: u64| {
            counters_clone.update_part(i, downloaded);
        });

        let attempt_downloader = if uses_fresh_client(attempt) {
            downloader.for_retry()
        } else {
            downloader.clone()
        };
        let result = attempt_downloader.download_cancellable(
            &url,
            &dest,
            Some(checksum.as_str()),
            progress_cb,
            &|| should_abort.load(Ordering::SeqCst),
        );

        match after_attempt(attempt, &result) {
            AttemptStep::Done(bytes) => {
                counters.mark_completed(i, bytes);
                counters.set_part_state(i, 2); // Done
                return WorkerOutcome::Success { bytes };
            }
            AttemptStep::Abort => {
                std::fs::remove_file(&dest).ok();
                return WorkerOutcome::Aborted;
            }
            AttemptStep::Retry { next, delay } => {
                last_error = result.err().map(|e| e.to_string()).unwrap_or_default();
                std::fs::remove_file(&dest).ok();
                attempt = next;
                backoff = Some(delay);
            }
            AttemptStep::GiveUp => {
                last_error = result.err().map(|e| e.to_string()).unwrap_or_default();
                std::fs::remove_file(&dest).ok();
                break;
            }
        }
    }

    counters.set_part_state(i, 3); // Failed
    counters.set_part_attempt(i, MAX_RETRIES);
    counters.set_part_error(i, last_error.clone());
    WorkerOutcome::Failed {
        error: last_error,
        filename,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn test_multi_part_downloader_default() {
        let downloader = MultiPartDownloader::default();
        assert_eq!(downloader.parallel_downloads(), 4);
    }

    #[test]
    fn test_multi_part_downloader_with_settings() {
        let downloader = MultiPartDownloader::with_settings(Duration::from_secs(60), 8);
        assert_eq!(downloader.parallel_downloads(), 8);
        assert_eq!(downloader.downloader().timeout.as_secs(), 60);
    }

    #[test]
    fn test_multi_part_downloader_min_parallel() {
        let downloader = MultiPartDownloader::with_settings(Duration::from_secs(60), 0);
        assert_eq!(downloader.parallel_downloads(), 1);
    }

    #[test]
    fn test_query_sizes_empty() {
        let downloader = MultiPartDownloader::new();
        let mut state = DownloadState::new(vec![], vec![], vec![]);

        downloader.query_sizes(&mut state);

        assert_eq!(state.total_size, 0);
    }

    #[test]
    fn test_download_state_from_new() {
        let state = DownloadState::new(
            vec!["http://a".to_string(), "http://b".to_string()],
            vec!["abc".to_string(), "def".to_string()],
            vec![PathBuf::from("/a"), PathBuf::from("/b")],
        );

        assert_eq!(state.total_parts, 2);
        assert_eq!(state.downloaded_parts, 0);
        assert!(!state.is_complete());
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn an_interruptible_sleep_naps_until_done_or_aborted() {
        assert_eq!(sleep_step(ms(0), secs(10), true), SleepStep::Aborted);
        assert_eq!(sleep_step(ms(300), ms(200), true), SleepStep::Aborted);
        assert_eq!(sleep_step(ms(200), ms(200), false), SleepStep::Completed);
        assert_eq!(sleep_step(ms(250), ms(200), false), SleepStep::Completed);
        assert_eq!(
            sleep_step(ms(50), secs(10), false),
            SleepStep::Nap(ABORT_CHECK_GRANULARITY)
        );
        assert_eq!(sleep_step(ms(170), ms(200), false), SleepStep::Nap(ms(30)));
    }

    fn failed_attempt() -> ManagerError {
        ManagerError::DownloadFailed {
            url: "p.aa".to_string(),
            reason: "Read error: connection reset".to_string(),
        }
    }

    #[test]
    fn a_stop_aborts_a_part_and_a_failure_retries_with_backoff_on_a_fresh_client() {
        assert_eq!(after_attempt(1, &Ok(42)), AttemptStep::Done(42));
        assert_eq!(
            after_attempt(1, &Err(ManagerError::Cancelled)),
            AttemptStep::Abort
        );
        assert_eq!(
            after_attempt(MAX_RETRIES, &Err(ManagerError::Cancelled)),
            AttemptStep::Abort
        );
        assert_eq!(
            after_attempt(1, &Err(failed_attempt())),
            AttemptStep::Retry {
                next: 2,
                delay: secs(2)
            }
        );
        assert_eq!(
            after_attempt(2, &Err(failed_attempt())),
            AttemptStep::Retry {
                next: 3,
                delay: secs(4)
            }
        );
        assert_eq!(
            after_attempt(MAX_RETRIES, &Err(failed_attempt())),
            AttemptStep::GiveUp
        );
        assert!(!uses_fresh_client(1));
        assert!(uses_fresh_client(2));
        assert!(uses_fresh_client(MAX_RETRIES));
    }

    #[test]
    fn production_retry_delay_is_the_backoff() {
        assert_eq!(MAX_RETRIES, 3);
        assert_eq!(BASE_RETRY_DELAY, secs(2));
        assert_eq!(retry_delay(2), secs(2));
        assert_eq!(retry_delay(3), secs(4));
    }

    fn part_failed(filename: &str, error: &str) -> WorkerOutcome {
        WorkerOutcome::Failed {
            error: error.to_string(),
            filename: filename.to_string(),
        }
    }

    fn three_parts() -> DownloadState {
        DownloadState::new(
            vec!["u0".into(), "u1".into(), "u2".into()],
            vec!["c0".into(), "c1".into(), "c2".into()],
            vec!["/a".into(), "/b".into(), "/c".into()],
        )
    }

    #[test]
    fn a_cancel_wins_and_the_first_failure_names_the_others() {
        let mut tally = Tally::default();
        assert!(tally.record(2, part_failed("a.ac", "reset")));
        assert!(!tally.record(0, WorkerOutcome::Aborted));
        assert!(!tally.record(1, part_failed("a.ab", "timeout")));

        let mut state = three_parts();
        let result = tally.clone().result(&mut state, false);
        assert!(
            matches!(&result, Err(ManagerError::DownloadFailed { url, reason })
                if url == "a.ac" && reason == "reset (2 other parts also failed)"),
            "{result:?}"
        );
        assert_eq!(state.failed, vec![0, 1, 2]);

        let mut state = three_parts();
        let result = tally.result(&mut state, true);
        assert!(matches!(result, Err(ManagerError::Cancelled)), "{result:?}");
        assert_eq!(state.failed, vec![0, 1, 2]);
    }

    #[test]
    fn a_first_failure_counts_one_other_part_in_the_singular_and_none_bare() {
        let mut one_other = Tally::default();
        one_other.record(0, part_failed("a.aa", "reset"));
        one_other.record(1, WorkerOutcome::Aborted);
        let result = one_other.result(&mut three_parts(), false);
        assert!(
            matches!(&result, Err(ManagerError::DownloadFailed { reason, .. })
                if reason == "reset (1 other part also failed)"),
            "{result:?}"
        );

        let mut alone = Tally::default();
        alone.record(0, part_failed("a.aa", "reset"));
        let result = alone.result(&mut three_parts(), false);
        assert!(
            matches!(&result, Err(ManagerError::DownloadFailed { reason, .. }) if reason == "reset"),
            "{result:?}"
        );
    }

    #[test]
    fn every_part_done_is_a_success_that_counts_its_bytes() {
        let mut tally = Tally::default();
        assert!(!tally.record(1, WorkerOutcome::Success { bytes: 10 }));
        assert!(!tally.record(0, WorkerOutcome::Success { bytes: 5 }));
        let mut state = three_parts();

        tally.result(&mut state, false).unwrap();

        assert_eq!(state.downloaded_parts, 2);
        assert_eq!(state.bytes_downloaded, 15);
        assert!(state.failed.is_empty());
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn interruptible_sleep_completes_when_not_aborted() {
        let abort = AtomicBool::new(false);
        let start = Instant::now();
        let result = interruptible_sleep(Duration::from_millis(200), &abort);
        let elapsed = start.elapsed();

        assert_eq!(result, SleepResult::Completed);
        assert!(
            elapsed >= Duration::from_millis(200),
            "should sleep at least the requested duration; got {:?}",
            elapsed
        );
        // Generous upper bound to tolerate scheduler jitter on busy CI.
        assert!(
            elapsed < Duration::from_millis(500),
            "should not sleep dramatically longer than requested; got {:?}",
            elapsed
        );
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn interruptible_sleep_returns_aborted_when_flag_set_upfront() {
        let abort = AtomicBool::new(true);
        let start = Instant::now();
        let result = interruptible_sleep(Duration::from_secs(10), &abort);
        let elapsed = start.elapsed();

        assert_eq!(result, SleepResult::Aborted);
        assert!(
            elapsed < Duration::from_millis(50),
            "must return immediately when abort is already set; got {:?}",
            elapsed
        );
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn interruptible_sleep_returns_aborted_when_flag_set_during_sleep() {
        let abort = Arc::new(AtomicBool::new(false));
        let abort_clone = Arc::clone(&abort);

        // Set abort after 50ms; the sleeper should observe within
        // one ABORT_CHECK_GRANULARITY tick and return.
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            abort_clone.store(true, Ordering::SeqCst);
        });

        let start = Instant::now();
        let result = interruptible_sleep(Duration::from_secs(10), &abort);
        let elapsed = start.elapsed();

        assert_eq!(result, SleepResult::Aborted);
        // 50ms (delay before flag set) + up to one granularity tick = ~150ms.
        // Allow generous slack for scheduling.
        assert!(
            elapsed < Duration::from_millis(500),
            "must observe abort within a few granularity ticks; got {:?}",
            elapsed
        );
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn an_external_cancel_stops_every_part_and_reports_cancelled() {
        let base = crate::manager::download::test_server::slow_server();
        let temp = tempfile::TempDir::new().unwrap();
        let names = ["p.aa", "p.ab", "p.ac"];
        let mut state = DownloadState::new(
            names.iter().map(|n| format!("{base}/{n}")).collect(),
            names.iter().map(|_| "0".repeat(64)).collect(),
            names.iter().map(|n| temp.path().join(n)).collect(),
        );
        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            trigger.cancel();
        });
        let begun = std::time::Instant::now();

        let result = MultiPartDownloader::with_settings(Duration::from_secs(30), 2)
            .download_all(&mut state, None, &cancel);

        assert!(matches!(result, Err(ManagerError::Cancelled)), "{result:?}");
        assert!(begun.elapsed() < Duration::from_secs(5));
        for name in names {
            assert!(!temp.path().join(name).exists(), "{name} left behind");
        }
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn a_stop_mid_stream_aborts_the_part_without_a_retry_or_a_failure() {
        let base = crate::manager::download::test_server::slow_server();
        let temp = tempfile::TempDir::new().unwrap();
        let dest = temp.path().join("p.aa");
        let counters = Arc::new(ProgressCounters::new(1));
        let should_abort = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&should_abort);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            trigger.store(true, Ordering::SeqCst);
        });
        let begun = Instant::now();

        let outcome = run_part_worker(
            0,
            format!("{base}/p.aa"),
            "0".repeat(64),
            dest.clone(),
            "p.aa".to_string(),
            HttpDownloader::with_timeout(Duration::from_secs(30)),
            Arc::clone(&counters),
            Arc::new(CountingSemaphore::new(1)),
            should_abort,
        );

        assert!(matches!(outcome, WorkerOutcome::Aborted), "{outcome:?}");
        assert!(begun.elapsed() < Duration::from_secs(5));
        // Still "downloading": never Retrying (4) or Failed (3), and no error.
        assert_eq!(counters.part_state(0), 1);
        assert_eq!(counters.part_error(0), None);
        assert!(!dest.exists(), "partial file left behind");
    }
}
