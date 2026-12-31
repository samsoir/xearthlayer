//! Job executor core - main struct and run loop.
//!
//! This module contains the [`JobExecutor`] struct and its main event loop.
//! Handler methods are implemented in separate modules:
//! - `dispatch`: Task dispatching
//! - `lifecycle`: Job/task lifecycle management
//! - `signals`: Signal processing

use super::active_job::{ActiveJob, TaskCompletion};
use super::config::ExecutorConfig;
use super::dispatch::Dispatched;
use super::job::JobId;
use super::queue::PriorityQueue;
use super::resource_pool::ResourcePools;
use super::submitter::{JobSubmitter, SubmittedJob, WaitingJob};
use super::telemetry::{NullTelemetrySink, TelemetrySink};
use super::watchdog::{StallWatchdog, STALL_DETECTION_THRESHOLD_MS, STALL_WATCHDOG_INTERVAL_SECS};
use crate::metrics::MetricsClient;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Mutex, Notify};
use tokio_util::sync::CancellationToken;
use tracing::info;

/// Number of loop iterations between yield points (scheduler fairness).
pub(crate) const YIELD_EVERY_N_ITERATIONS: u64 = 50;

/// The clock the admission decisions read: tokio's in production, one a
/// test sets through [`JobExecutor::with_clock`].
pub(crate) type AdmissionClock = Arc<dyn Fn() -> tokio::time::Instant + Send + Sync>;

// =============================================================================
// Job Executor
// =============================================================================

/// The core job execution engine.
///
/// The executor manages the lifecycle of jobs and tasks:
/// - Receives submitted jobs via channel
/// - Creates tasks from jobs and enqueues them
/// - Dispatches tasks when resources are available
/// - Handles task completion and updates job state
/// - Processes signals (pause, resume, stop, kill)
/// - Manages parent-child job relationships
pub struct JobExecutor {
    /// Resource pools for limiting concurrency.
    pub(crate) resource_pools: Arc<ResourcePools>,

    /// Priority queue for pending tasks.
    pub(crate) task_queue: Arc<Mutex<PriorityQueue>>,

    /// Active jobs by ID.
    pub(crate) active_jobs: Arc<Mutex<HashMap<JobId, ActiveJob>>>,

    /// Receiver for submitted jobs.
    pub(crate) job_receiver: mpsc::Receiver<SubmittedJob>,

    /// Sender for task completions.
    pub(crate) completion_tx: mpsc::UnboundedSender<TaskCompletion>,

    /// Receiver for task completions.
    pub(crate) completion_rx: mpsc::UnboundedReceiver<TaskCompletion>,

    /// Telemetry sink for emitting events.
    pub(crate) telemetry: Arc<dyn TelemetrySink>,

    /// Notifier for when work might be available.
    pub(crate) work_notify: Arc<Notify>,

    /// Configuration.
    pub(crate) config: ExecutorConfig,

    /// Number of currently dispatched tasks.
    pub(crate) dispatched_count: usize,

    /// Metrics client for emitting metrics events.
    pub(crate) metrics_client: Option<MetricsClient>,

    /// Last activity timestamp (milliseconds since UNIX epoch).
    pub(crate) last_activity_ms: Arc<AtomicU64>,

    /// Count of pending work (active jobs + queued tasks).
    pub(crate) pending_work_count: Arc<AtomicU64>,

    /// Jobs admitted and jobs held in `waiting_for_permit`. Kept apart from
    /// [`Self::pending_work_count`] because the stall watchdog must not read
    /// a long admission pause as a stall, while a lane's gauges must count
    /// exactly those held jobs.
    pub(crate) job_counts: JobCounts,

    /// Loop iteration counter for periodic yield.
    pub(crate) loop_count: u64,

    /// Jobs waiting for concurrency group permits.
    ///
    /// Uses a priority-ordered heap so ON_DEMAND jobs are tried before PREFETCH,
    /// preventing priority inversion at the job level.
    pub(crate) waiting_for_permit: BinaryHeap<WaitingJob>,

    /// Monotonic sequence counter for FIFO ordering within same priority.
    pub(crate) waiting_sequence: u64,

    /// Cancelled by [`shutdown`](Self::shutdown) before it cancels the jobs,
    /// and handed to every task's context, so a task can tell a cancel by
    /// shutdown from a kill or an error policy, which cancel the same job
    /// token (#385).
    pub(crate) shutting_down: CancellationToken,

    /// The admission rate's tokens (#475).
    pub(crate) admission_bucket: super::TokenBucket,

    /// The clock the admission decisions read, once per decision.
    pub(crate) clock: AdmissionClock,
}

impl JobExecutor {
    /// Creates a new job executor.
    pub fn new(config: ExecutorConfig) -> (Self, JobSubmitter) {
        Self::with_telemetry(config, Arc::new(NullTelemetrySink))
    }

    /// Creates a new job executor with a telemetry sink.
    pub fn with_telemetry(
        config: ExecutorConfig,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> (Self, JobSubmitter) {
        Self::with_telemetry_and_metrics(config, telemetry, None)
    }

    /// Creates a new job executor with telemetry and metrics.
    pub fn with_telemetry_and_metrics(
        config: ExecutorConfig,
        telemetry: Arc<dyn TelemetrySink>,
        metrics_client: Option<MetricsClient>,
    ) -> (Self, JobSubmitter) {
        let (job_tx, job_rx) = mpsc::channel(config.job_channel_capacity);
        let (completion_tx, completion_rx) = mpsc::unbounded_channel();

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let clock: AdmissionClock = Arc::new(tokio::time::Instant::now);
        let admission_bucket = super::TokenBucket::new(
            config
                .admission_rate
                .as_ref()
                .and_then(|rate| *rate.borrow()),
            clock(),
        );

        let executor = Self {
            resource_pools: Arc::new(ResourcePools::new(config.resource_pools.clone())),
            task_queue: Arc::new(Mutex::new(PriorityQueue::new())),
            active_jobs: Arc::new(Mutex::new(HashMap::new())),
            job_receiver: job_rx,
            completion_tx,
            completion_rx,
            telemetry,
            work_notify: Arc::new(Notify::new()),
            config,
            dispatched_count: 0,
            metrics_client,
            last_activity_ms: Arc::new(AtomicU64::new(now_ms)),
            pending_work_count: Arc::new(AtomicU64::new(0)),
            job_counts: JobCounts::default(),
            loop_count: 0,
            waiting_for_permit: BinaryHeap::new(),
            waiting_sequence: 0,
            shutting_down: CancellationToken::new(),
            admission_bucket,
            clock,
        };

        let submitter = JobSubmitter::new(job_tx);
        (executor, submitter)
    }

    /// The executor with its admission decisions read on `clock`, its
    /// admission bucket started again at the clock's time.
    #[cfg(test)]
    pub(crate) fn with_clock(
        mut self,
        clock: impl Fn() -> tokio::time::Instant + Send + Sync + 'static,
    ) -> Self {
        self.clock = Arc::new(clock);
        self.admission_bucket =
            super::TokenBucket::new(self.admission_bucket.rate(), (self.clock)());
        self
    }

    /// The time on the admission clock.
    pub(crate) fn now(&self) -> tokio::time::Instant {
        (self.clock)()
    }

    /// Runs the executor until shutdown is signalled.
    pub async fn run(mut self, shutdown: CancellationToken) {
        self.spawn_watchdog(shutdown.clone());

        info!(
            "Executor started (stall_threshold={}s, check_interval={}s)",
            STALL_DETECTION_THRESHOLD_MS / 1000,
            STALL_WATCHDOG_INTERVAL_SECS
        );

        let mut start = self.task_spawner();

        loop {
            let token_due = self.begin_turn().await;

            tokio::select! {
                biased;

                _ = shutdown.cancelled() => {
                    self.shutdown().await;
                    break;
                }

                Some(submitted) = self.job_receiver.recv() => {
                    self.on_submission(submitted).await;
                }

                Some(completion) = self.completion_rx.recv() => {
                    self.handle_task_completion(completion).await;
                }

                _ = self.work_notify.notified() => {
                    self.dispatch_tasks(&mut start).await;
                }

                Ok(()) = gate_changed(&mut self.config.admission_gate) => {
                    // The loop tail runs complete_finished_jobs, which calls
                    // start_waiting_jobs: a resume is admitted there.
                }

                Ok(()) = rate_changed(&mut self.config.admission_rate) => {
                    self.refresh_admission_rate();
                }

                _ = sleep_until(token_due) => {
                    // A token is due for a waiting tile job: the loop tail
                    // admits it.
                }
            }

            self.end_turn(&mut start).await;
            self.maybe_yield().await;
        }
    }

    /// The tail of every turn of the run loop, after the turn's select arm,
    /// in its one order: the kill signals, the child jobs spawned, dispatch
    /// (each task dispatched handed to `start`), the finished jobs completed
    /// (which admits waiting jobs), the pending-work count.
    ///
    /// The one statement of that order: [`Self::run`] calls it with
    /// [`Self::task_spawner`], the step harness with a `start` that keeps
    /// the dispatched tasks for the test to run.
    pub(crate) async fn end_turn(&mut self, start: &mut impl FnMut(Dispatched)) {
        self.process_signals().await;
        self.collect_child_jobs().await;
        self.dispatch_tasks(start).await;
        self.complete_finished_jobs().await;
        self.update_pending_work_count().await;
    }

    /// The top of a turn of the run loop: marks the activity, catches up
    /// with an admission change and gives the instant a token is due, the
    /// timer the turn's wait is armed for.
    ///
    /// A change read here is marked seen and its select arm will not fire:
    /// what it allows is admitted now, or an open lane (no timer armed)
    /// would wait for an unrelated event.
    pub(crate) async fn begin_turn(&mut self) -> Option<tokio::time::Instant> {
        self.update_activity_timestamp();
        self.catch_up_admission().await;
        self.admission_token_due()
    }

    /// Takes a submitted job as the run loop does: a rate or gate change
    /// that arrived with the submission is caught up first, so the new job
    /// is decided after the jobs the change lets in.
    pub(crate) async fn on_submission(&mut self, submitted: SubmittedJob) {
        self.catch_up_admission().await;
        self.handle_job_submission(submitted).await;
    }

    /// Spawns the stall detection watchdog.
    fn spawn_watchdog(&self, shutdown: CancellationToken) {
        let watchdog = StallWatchdog::new(
            Arc::clone(&self.last_activity_ms),
            Arc::clone(&self.pending_work_count),
        );
        tokio::spawn(watchdog.run(shutdown));
    }

    /// Updates the activity timestamp.
    fn update_activity_timestamp(&self) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.last_activity_ms.store(now_ms, Ordering::Relaxed);
    }

    /// Yields periodically for scheduler fairness.
    async fn maybe_yield(&mut self) {
        self.loop_count += 1;
        if self.loop_count.is_multiple_of(YIELD_EVERY_N_ITERATIONS) {
            tokio::task::yield_now().await;
        }
    }

    /// Updates the pending work count for stall detection.
    pub(crate) async fn update_pending_work_count(&self) {
        let active_jobs = self.active_jobs.lock().await.len();
        let queued_tasks = self.task_queue.lock().await.len();
        let total = (active_jobs + queued_tasks) as u64;
        self.pending_work_count.store(total, Ordering::Relaxed);
        self.job_counts
            .store(active_jobs, self.waiting_for_permit.len());
    }
}

/// How many jobs an executor is running and how many it is holding back,
/// refreshed every executor loop. Jobs, not tasks: an admitted job whose
/// next task waits for a pool permit is running, because a lane busy with
/// work it has admitted is productive, not saturated.
#[derive(Clone, Debug, Default)]
pub struct JobCounts {
    running: Arc<AtomicUsize>,
    waiting: Arc<AtomicUsize>,
    admitted_tiles: Arc<AtomicU64>,
}

impl JobCounts {
    /// Jobs admitted and not yet finished.
    pub fn running(&self) -> usize {
        self.running.load(Ordering::Relaxed)
    }

    /// Jobs held before admission, by a full concurrency group, a paused
    /// admission gate or the admission rate.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }

    pub(crate) fn store(&self, running: usize, waiting: usize) {
        self.running.store(running, Ordering::Relaxed);
        self.waiting.store(waiting, Ordering::Relaxed);
    }

    /// Jobs of the tile-generation group admitted since the executor
    /// started (#475): the prefetch governor's measure of the rate prefetch
    /// runs at.
    pub fn admitted_tiles(&self) -> u64 {
        self.admitted_tiles.load(Ordering::Relaxed)
    }

    pub(crate) fn tile_admitted(&self) {
        self.admitted_tiles.fetch_add(1, Ordering::Relaxed);
    }
}

impl std::fmt::Debug for JobExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobExecutor")
            .field("dispatched_count", &self.dispatched_count)
            .field("loop_count", &self.loop_count)
            .field("waiting_for_permit", &self.waiting_for_permit.len())
            .finish_non_exhaustive()
    }
}

/// Resolves when the admission gate changes; never resolves without a gate.
async fn gate_changed(
    gate: &mut Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<(), tokio::sync::watch::error::RecvError> {
    match gate {
        Some(rx) => rx.changed().await,
        None => std::future::pending().await,
    }
}

/// Resolves when the admission rate changes; never resolves without one.
async fn rate_changed(
    rate: &mut Option<tokio::sync::watch::Receiver<Option<f64>>>,
) -> Result<(), tokio::sync::watch::error::RecvError> {
    match rate {
        Some(rx) => rx.changed().await,
        None => std::future::pending().await,
    }
}

/// Resolves at `due`, at once when it has passed; never without one.
async fn sleep_until(due: Option<tokio::time::Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_executor_creation() {
        let config = ExecutorConfig::default();
        let (executor, _submitter) = JobExecutor::new(config);

        assert_eq!(executor.dispatched_count, 0);
        assert_eq!(executor.loop_count, 0);
        assert!(executor.waiting_for_permit.is_empty());
    }

    struct HeldJob;

    impl crate::executor::Job for HeldJob {
        fn id(&self) -> crate::executor::JobId {
            crate::executor::JobId::new("held")
        }
        fn name(&self) -> &str {
            "HeldJob"
        }
        fn error_policy(&self) -> crate::executor::ErrorPolicy {
            crate::executor::ErrorPolicy::FailFast
        }
        fn priority(&self) -> crate::executor::Priority {
            crate::executor::Priority::PREFETCH
        }
        fn create_tasks(&self) -> Vec<Box<dyn crate::executor::Task>> {
            Vec::new()
        }
    }

    /// A job of the tile-generation group with no task: admitted, it is done.
    struct TileJob(u32);

    impl crate::executor::Job for TileJob {
        fn id(&self) -> crate::executor::JobId {
            crate::executor::JobId::new(format!("tile-{}", self.0))
        }
        fn name(&self) -> &str {
            "TileJob"
        }
        fn error_policy(&self) -> crate::executor::ErrorPolicy {
            crate::executor::ErrorPolicy::FailFast
        }
        fn priority(&self) -> crate::executor::Priority {
            crate::executor::Priority::PREFETCH
        }
        fn concurrency_group(&self) -> Option<&str> {
            Some(crate::executor::TILE_GENERATION_GROUP)
        }
        fn create_tasks(&self) -> Vec<Box<dyn crate::executor::Task>> {
            Vec::new()
        }
    }

    /// A cache GC job: no group, housekeeping.
    struct GcJob;

    impl crate::executor::Job for GcJob {
        fn id(&self) -> crate::executor::JobId {
            crate::executor::JobId::new("gc")
        }
        fn name(&self) -> &str {
            "CacheGc"
        }
        fn error_policy(&self) -> crate::executor::ErrorPolicy {
            crate::executor::ErrorPolicy::ContinueOnError
        }
        fn priority(&self) -> crate::executor::Priority {
            crate::executor::Priority::HOUSEKEEPING
        }
        fn create_tasks(&self) -> Vec<Box<dyn crate::executor::Task>> {
            Vec::new()
        }
    }

    /// Yields until `done` holds: the executor runs on this thread between
    /// yields, and with the clock paused nothing advances it but the test.
    async fn settle(what: &str, done: impl Fn() -> bool) {
        for _ in 0..10_000 {
            if done() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("{what}: never");
    }

    /// An executor whose tile-generation group holds 16, admitting at `rate`.
    fn rated_executor(
        rate: tokio::sync::watch::Receiver<Option<f64>>,
    ) -> (JobExecutor, crate::executor::JobSubmitter) {
        JobExecutor::new(
            ExecutorConfig {
                job_concurrency_limits: crate::executor::JobConcurrencyLimits::empty()
                    .with_group(crate::executor::TILE_GENERATION_GROUP, 16),
                ..ExecutorConfig::default()
            }
            .with_admission_rate(rate),
        )
    }

    /// At 2 tiles a second, tile jobs wait for their tokens while a GC job
    /// passes; the first token admits one; a new rate (open) wakes the
    /// executor and admits the rest. No sleep: the clock is tokio's, paused.
    /// Catches: GC held by the rate, a token taken early, a new rate not
    /// waking the loop, the count not kept.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn the_admission_rate_holds_tile_jobs_and_lets_gc_pass() {
        let (rate_tx, rate_rx) = tokio::sync::watch::channel(Some(2.0));
        let (executor, submitter) = rated_executor(rate_rx);
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let _tiles: Vec<_> = (0..4).map(|i| submitter.submit(TileJob(i))).collect();
        let gc = submitter.submit(GcJob);
        settle("the GC job runs", || {
            gc.status() == crate::executor::JobStatus::Succeeded
        })
        .await;
        settle("the tiles wait", || counts.waiting() == 4).await;
        assert_eq!(counts.admitted_tiles(), 0, "no token before one is earned");

        tokio::time::advance(std::time::Duration::from_millis(499)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(counts.admitted_tiles(), 0, "not yet due");
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        settle("one token at 2 a second", || counts.admitted_tiles() == 1).await;

        rate_tx.send_replace(None);
        settle("open: the rest at once", || counts.admitted_tiles() == 4).await;
        assert_eq!(counts.waiting(), 0);

        shutdown.cancel();
        let _ = run.await;
    }

    /// A token that comes due goes to the oldest waiting tile job, not to one
    /// submitted in the same turn: the new job joins the queue behind it.
    /// Catches: a submission taking the token ahead of the heap.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_token_goes_to_the_oldest_waiting_tile_job() {
        let (_rate_tx, rate_rx) = tokio::sync::watch::channel(Some(1.0));
        let (executor, submitter) = rated_executor(rate_rx);
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let oldest = submitter.submit(TileJob(0));
        settle("the first tile waits", || counts.waiting() == 1).await;
        // Submitted with the token coming due: the executor's biased loop
        // takes the submission before the timer.
        let newest = submitter.submit(TileJob(1));
        tokio::time::advance(std::time::Duration::from_millis(1000)).await;
        settle("one token at 1 a second", || counts.admitted_tiles() == 1).await;
        settle("the oldest runs", || {
            oldest.status() == crate::executor::JobStatus::Succeeded
        })
        .await;
        assert_ne!(newest.status(), crate::executor::JobStatus::Succeeded);
        assert_eq!(counts.waiting(), 1, "the newest waits its turn");

        shutdown.cancel();
        let _ = run.await;
    }

    /// A paused gate holds tile jobs without taking a token, and a GC job
    /// held with them starts when the gate opens while the tiles still wait
    /// for the rate. Catches: the gate burning tokens, GC held by the rate
    /// from the waiting heap.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_paused_gate_burns_no_token_and_gc_passes_the_rate() {
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let (_rate_tx, rate_rx) = tokio::sync::watch::channel(Some(1.0));
        let (executor, submitter) = JobExecutor::new(
            ExecutorConfig {
                job_concurrency_limits: crate::executor::JobConcurrencyLimits::empty()
                    .with_group(crate::executor::TILE_GENERATION_GROUP, 16),
                ..ExecutorConfig::default()
            }
            .with_admission_gate(gate_rx)
            .with_admission_rate(rate_rx),
        );
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let _tiles: Vec<_> = (0..3).map(|i| submitter.submit(TileJob(i))).collect();
        let gc = submitter.submit(GcJob);
        settle("all held by the gate", || counts.waiting() == 4).await;
        tokio::time::advance(std::time::Duration::from_millis(5000)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(counts.admitted_tiles(), 0, "the gate holds tiles");

        gate_tx.send_replace(false);
        settle("the GC job runs", || {
            gc.status() == crate::executor::JobStatus::Succeeded
        })
        .await;
        settle("the token kept while paused admits one", || {
            counts.admitted_tiles() == 1
        })
        .await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(counts.admitted_tiles(), 1, "one second's worth at most");
        assert_eq!(counts.waiting(), 2);

        shutdown.cancel();
        let _ = run.await;
    }

    /// A rate change that arrives with a submission is caught up before the
    /// submission is decided: the biased select takes the submission, its
    /// arm reads the open rate and admits the two waiting tiles in a pass,
    /// then the new tile is admitted too. Nothing else happens after: no
    /// submission, completion, gate change or timer (the open bucket arms
    /// none). Catches: a consumed change leaving the lane idle with tiles
    /// waiting.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_rate_change_with_a_submission_is_caught_up_before_it() {
        let (rate_tx, rate_rx) = tokio::sync::watch::channel(Some(0.001));
        let (executor, submitter) = rated_executor(rate_rx);
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let _waiting: Vec<_> = (0..2).map(|i| submitter.submit(TileJob(i))).collect();
        settle("the tiles wait for tokens", || counts.waiting() == 2).await;

        // One turn: the submission and the open rate, before the executor
        // runs again.
        let _last = submitter.submit(TileJob(2));
        rate_tx.send_replace(None);
        settle("open: every tile admitted", || counts.admitted_tiles() == 3).await;
        assert_eq!(counts.waiting(), 0);

        shutdown.cancel();
        let _ = run.await;
    }

    /// Records the jobs started and completed, in order.
    #[derive(Default)]
    struct JobOrder(std::sync::Mutex<Vec<String>>);

    impl TelemetrySink for JobOrder {
        fn emit(&self, event: crate::executor::TelemetryEvent) {
            let line = match event {
                crate::executor::TelemetryEvent::JobStarted { job_id } => {
                    format!("start {job_id}")
                }
                crate::executor::TelemetryEvent::JobCompleted { job_id, .. } => {
                    format!("done {job_id}")
                }
                _ => return,
            };
            self.0.lock().unwrap().push(line);
        }
    }

    /// A rate change is caught up at the top of the loop, not only when its
    /// select arm fires: here a completion wins the turn the change arrives
    /// in, and four more are queued behind it, so the biased select would
    /// take completions for five turns before the rate arm. The open rate
    /// admits the waiting tiles after the first. Catches: a rate change
    /// starved by a stream of completions, the tail admitting under the old
    /// rate meanwhile.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_rate_change_is_caught_up_when_a_completion_wins_the_turn() {
        let (rate_tx, rate_rx) = tokio::sync::watch::channel(Some(0.001));
        let order = Arc::new(JobOrder::default());
        let (executor, submitter) = JobExecutor::with_telemetry(
            ExecutorConfig {
                job_concurrency_limits: crate::executor::JobConcurrencyLimits::empty()
                    .with_group(crate::executor::TILE_GENERATION_GROUP, 16),
                ..ExecutorConfig::default()
            }
            .with_admission_rate(rate_rx),
            Arc::clone(&order) as Arc<dyn TelemetrySink>,
        );
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let _tiles: Vec<_> = (0..2).map(|i| submitter.submit(TileJob(i))).collect();
        let release = Arc::new(Notify::new());
        let held: Vec<_> = ["held-0", "held-1", "held-2", "held-3", "held-4"]
            .into_iter()
            .map(|id| {
                submitter.submit(HoldingJob {
                    id,
                    group: None,
                    release: Arc::clone(&release),
                })
            })
            .collect();
        settle("five running, two tiles waiting", || {
            (counts.running(), counts.waiting()) == (5, 2)
        })
        .await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }

        // The five tasks finish and send their completions before the
        // executor runs again; the open rate arrives with them.
        release.notify_waiters();
        rate_tx.send_replace(None);
        settle("every job done", || {
            counts.admitted_tiles() == 2
                && held
                    .iter()
                    .all(|h| h.status() == crate::executor::JobStatus::Succeeded)
        })
        .await;

        let order = order.0.lock().unwrap().clone();
        let at = |line: &str| order.iter().position(|l| l == line).unwrap();
        let last_done = order
            .iter()
            .rposition(|l| l.starts_with("done held"))
            .unwrap();
        assert!(
            at("start tile-0") < last_done && at("start tile-1") < last_done,
            "tiles admitted before the completions ran out: {order:?}"
        );

        shutdown.cancel();
        let _ = run.await;
    }

    /// A job submitted after the gate opened, but decided before the
    /// opening was seen, is held: the decision reads the gate as last seen,
    /// so the opening's pass admits the held jobs in heap order first, and
    /// the loop still wakes for the unseen opening. Catches: a newcomer
    /// decided on a live opening no pass has run for, taking a permit ahead
    /// of the jobs the gate held.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_job_decided_before_the_opening_is_seen_is_held() {
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let (mut executor, submitter) = JobExecutor::new(
            ExecutorConfig {
                job_concurrency_limits: crate::executor::JobConcurrencyLimits::empty()
                    .with_group(crate::executor::TILE_GENERATION_GROUP, 1),
                ..ExecutorConfig::default()
            }
            .with_admission_gate(gate_rx),
        );
        let release = Arc::new(Notify::new());
        let oldest = submitter.submit(HoldingJob {
            id: "oldest",
            group: Some(crate::executor::TILE_GENERATION_GROUP),
            release: Arc::clone(&release),
        });
        let _second = submitter.submit(TileJob(1));
        let newcomer = submitter.submit(TileJob(2));
        for _ in 0..2 {
            let submitted = executor.job_receiver.recv().await.unwrap();
            executor.handle_job_submission(submitted).await;
        }

        gate_tx.send_replace(false);
        let submitted = executor.job_receiver.recv().await.unwrap();
        executor.handle_job_submission(submitted).await;
        assert_eq!(executor.waiting_for_permit.len(), 3, "the newcomer is held");

        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));
        settle("the oldest runs", || {
            oldest.status() == crate::executor::JobStatus::Running
        })
        .await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_ne!(newcomer.status(), crate::executor::JobStatus::Succeeded);

        release.notify_one();
        shutdown.cancel();
        let _ = run.await;
    }

    /// A tile job of the tile-generation group whose one task holds its
    /// group permit until released.
    struct RunningTileJob(Arc<Notify>);

    impl crate::executor::Job for RunningTileJob {
        fn id(&self) -> crate::executor::JobId {
            crate::executor::JobId::new("running-tile")
        }
        fn name(&self) -> &str {
            "RunningTileJob"
        }
        fn error_policy(&self) -> crate::executor::ErrorPolicy {
            crate::executor::ErrorPolicy::FailFast
        }
        fn priority(&self) -> crate::executor::Priority {
            crate::executor::Priority::PREFETCH
        }
        fn concurrency_group(&self) -> Option<&str> {
            Some(crate::executor::TILE_GENERATION_GROUP)
        }
        fn create_tasks(&self) -> Vec<Box<dyn crate::executor::Task>> {
            vec![Box::new(RunningTask(Arc::clone(&self.0)))]
        }
    }

    /// A tile job held for its group's permit spends no token: the token
    /// that came due while the group was full admits it the moment the
    /// permit is free, with no time passing. Catches: a token taken before
    /// the permit is known, and lost when there is none.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_job_held_for_its_permit_spends_no_token() {
        let (_rate_tx, rate_rx) = tokio::sync::watch::channel(Some(1.0));
        let (executor, submitter) = JobExecutor::new(
            ExecutorConfig {
                job_concurrency_limits: crate::executor::JobConcurrencyLimits::empty()
                    .with_group(crate::executor::TILE_GENERATION_GROUP, 1),
                ..ExecutorConfig::default()
            }
            .with_admission_rate(rate_rx),
        );
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let release = Arc::new(Notify::new());
        let running = submitter.submit(RunningTileJob(Arc::clone(&release)));
        settle("the first tile waits for a token", || counts.waiting() == 1).await;
        tokio::time::advance(std::time::Duration::from_millis(1000)).await;
        settle("the first token admits it", || counts.admitted_tiles() == 1).await;

        let next = submitter.submit(TileJob(1));
        settle("the next tile waits", || counts.waiting() == 1).await;
        // A token comes due while the group's one permit is held: the pass
        // it wakes holds the tile for the permit.
        tokio::time::advance(std::time::Duration::from_millis(1000)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(counts.admitted_tiles(), 1, "the group is full");

        release.notify_one();
        settle("the first tile finishes", || {
            running.status() == crate::executor::JobStatus::Succeeded
        })
        .await;
        settle("the kept token admits the next at once", || {
            next.status() == crate::executor::JobStatus::Succeeded
        })
        .await;
        assert_eq!(counts.admitted_tiles(), 2);

        shutdown.cancel();
        let _ = run.await;
    }

    /// A token that came due after the pass that held its tile job, but
    /// before the loop arms its timer, still wakes the loop: the timer is
    /// armed for the instant the token is due, which has passed, so it
    /// fires at once. Here the bucket is refilled at T as the job is held,
    /// the token is due at T + 1 s, and the loop first waits at T + 2 s.
    /// Catches: a wait read from a fresh clock that finds the token there,
    /// arms nothing and leaves the job waiting for an unrelated event.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_token_due_before_the_loop_waits_still_wakes_it() {
        let (_rate_tx, rate_rx) = tokio::sync::watch::channel(Some(1.0));
        let (mut executor, submitter) = rated_executor(rate_rx);
        let counts = executor.job_counts.clone();

        let tile = submitter.submit(TileJob(0));
        let submitted = executor.job_receiver.recv().await.unwrap();
        executor.handle_job_submission(submitted).await;
        assert_eq!(executor.waiting_for_permit.len(), 1, "held for a token");

        tokio::time::advance(std::time::Duration::from_millis(2000)).await;
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));
        settle("the due token admits the tile", || {
            tile.status() == crate::executor::JobStatus::Succeeded
        })
        .await;
        assert_eq!(counts.admitted_tiles(), 1);

        shutdown.cancel();
        let _ = run.await;
    }

    /// A job whose one task holds its permit until released, with its own
    /// id and the group it names.
    struct HoldingJob {
        id: &'static str,
        group: Option<&'static str>,
        release: Arc<Notify>,
    }

    impl crate::executor::Job for HoldingJob {
        fn id(&self) -> crate::executor::JobId {
            crate::executor::JobId::new(self.id)
        }
        fn name(&self) -> &str {
            "HoldingJob"
        }
        fn error_policy(&self) -> crate::executor::ErrorPolicy {
            crate::executor::ErrorPolicy::FailFast
        }
        fn priority(&self) -> crate::executor::Priority {
            crate::executor::Priority::PREFETCH
        }
        fn concurrency_group(&self) -> Option<&str> {
            self.group
        }
        fn create_tasks(&self) -> Vec<Box<dyn crate::executor::Task>> {
            vec![Box::new(RunningTask(Arc::clone(&self.release)))]
        }
    }

    /// A job submitted in the turn the gate opens does not overtake the jobs
    /// of its group the gate held: the oldest takes the group's one permit.
    /// The executor is parked in its select when both arrive, and the
    /// biased select takes the submission first. Catches: a newcomer
    /// decided before the held jobs it competes with.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_job_submitted_as_the_gate_opens_waits_behind_the_held_ones() {
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let (executor, submitter) = JobExecutor::new(
            ExecutorConfig {
                job_concurrency_limits: crate::executor::JobConcurrencyLimits::empty()
                    .with_group(crate::executor::TILE_GENERATION_GROUP, 1),
                ..ExecutorConfig::default()
            }
            .with_admission_gate(gate_rx),
        );
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let release = Arc::new(Notify::new());
        let oldest = submitter.submit(HoldingJob {
            id: "oldest",
            group: Some(crate::executor::TILE_GENERATION_GROUP),
            release: Arc::clone(&release),
        });
        let _second = submitter.submit(TileJob(1));
        settle("both held by the gate", || counts.waiting() == 2).await;

        gate_tx.send_replace(false);
        let newcomer = submitter.submit(TileJob(2));
        settle("the oldest runs", || {
            oldest.status() == crate::executor::JobStatus::Running
        })
        .await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_ne!(newcomer.status(), crate::executor::JobStatus::Succeeded);
        assert_eq!(counts.admitted_tiles(), 1, "the oldest alone");
        assert_eq!(counts.waiting(), 2, "the second and the newcomer wait");

        release.notify_one();
        shutdown.cancel();
        let _ = run.await;
    }

    /// A job naming a group that is not configured has no limit and starts
    /// at once, while a job of a full configured group waits. Catches: an
    /// unconfigured group read as a full one, which held its jobs forever.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_job_of_an_unconfigured_group_starts_at_once() {
        let (executor, submitter) = JobExecutor::new(ExecutorConfig {
            job_concurrency_limits: crate::executor::JobConcurrencyLimits::empty()
                .with_group("configured", 1),
            ..ExecutorConfig::default()
        });
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let release = Arc::new(Notify::new());
        let job = |id, group| HoldingJob {
            id,
            group: Some(group),
            release: Arc::clone(&release),
        };
        let first = submitter.submit(job("first", "configured"));
        let full = submitter.submit(job("full", "configured"));
        let unconfigured = submitter.submit(job("unconfigured", "nowhere"));
        settle("the unconfigured group's job runs", || {
            unconfigured.status() == crate::executor::JobStatus::Running
        })
        .await;
        assert_eq!(first.status(), crate::executor::JobStatus::Running);
        assert_eq!(full.status(), crate::executor::JobStatus::Pending);
        assert_eq!((counts.running(), counts.waiting()), (2, 1));

        shutdown.cancel();
        let _ = run.await;
    }

    /// Without a rate every tile job is admitted at once and counted.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn without_a_rate_tiles_are_admitted_and_counted() {
        let (executor, submitter) = JobExecutor::new(ExecutorConfig {
            job_concurrency_limits: crate::executor::JobConcurrencyLimits::empty()
                .with_group(crate::executor::TILE_GENERATION_GROUP, 16),
            ..ExecutorConfig::default()
        });
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));
        let _tiles: Vec<_> = (0..3).map(|i| submitter.submit(TileJob(i))).collect();
        settle("all admitted", || counts.admitted_tiles() == 3).await;
        shutdown.cancel();
        let _ = run.await;
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn job_counts_see_jobs_held_by_the_gate_but_the_watchdog_figure_does_not() {
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let config = ExecutorConfig::default().with_admission_gate(gate_rx);
        let (executor, submitter) = JobExecutor::new(config);
        let counts = executor.job_counts.clone();
        let pending = Arc::clone(&executor.pending_work_count);
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let _a = submitter.submit(HeldJob);
        let _b = submitter.submit(HeldJob);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert_eq!(counts.waiting(), 2, "held jobs are waiting");
        assert_eq!(counts.running(), 0, "held jobs are not running");
        assert_eq!(
            pending.load(Ordering::Relaxed),
            0,
            "watchdog figure unchanged"
        );

        gate_tx.send_replace(false);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(counts.waiting(), 0);

        shutdown.cancel();
        let _ = run.await;
    }

    /// A job whose one task holds its permit until released.
    struct RunningJob(Arc<Notify>);

    struct RunningTask(Arc<Notify>);

    impl crate::executor::Task for RunningTask {
        fn name(&self) -> &str {
            "RunningTask"
        }
        fn resource_type(&self) -> crate::executor::ResourceType {
            crate::executor::ResourceType::CPU
        }
        fn execute<'a>(
            &'a self,
            _ctx: &'a mut crate::executor::TaskContext,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = crate::executor::TaskResult> + Send + 'a>,
        > {
            Box::pin(async move {
                self.0.notified().await;
                crate::executor::TaskResult::Success
            })
        }
    }

    impl crate::executor::Job for RunningJob {
        fn id(&self) -> crate::executor::JobId {
            crate::executor::JobId::new("running")
        }
        fn name(&self) -> &str {
            "RunningJob"
        }
        fn error_policy(&self) -> crate::executor::ErrorPolicy {
            crate::executor::ErrorPolicy::FailFast
        }
        fn priority(&self) -> crate::executor::Priority {
            crate::executor::Priority::PREFETCH
        }
        fn create_tasks(&self) -> Vec<Box<dyn crate::executor::Task>> {
            vec![Box::new(RunningTask(Arc::clone(&self.0)))]
        }
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn admitted_jobs_count_as_running_until_they_finish() {
        let (executor, submitter) = JobExecutor::new(ExecutorConfig::default());
        let counts = executor.job_counts.clone();
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let release = Arc::new(Notify::new());
        let _job = submitter.submit(RunningJob(Arc::clone(&release)));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!((counts.running(), counts.waiting()), (1, 0));

        release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(counts.running(), 0);

        shutdown.cancel();
        let _ = run.await;
    }

    /// Reports whether its context says the executor is shutting down: once
    /// when it starts, then again with `is_cancelled` once its job is
    /// cancelled.
    struct ShutdownWitnessTask(mpsc::UnboundedSender<(bool, bool)>);

    impl crate::executor::Task for ShutdownWitnessTask {
        fn name(&self) -> &str {
            "ShutdownWitnessTask"
        }
        fn resource_type(&self) -> crate::executor::ResourceType {
            crate::executor::ResourceType::CPU
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a mut crate::executor::TaskContext,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = crate::executor::TaskResult> + Send + 'a>,
        > {
            Box::pin(async move {
                let _ = self.0.send((ctx.is_cancelled(), ctx.is_shutting_down()));
                ctx.cancellation_token().cancelled().await;
                let _ = self.0.send((ctx.is_cancelled(), ctx.is_shutting_down()));
                crate::executor::TaskResult::Cancelled
            })
        }
    }

    struct ShutdownWitnessJob(mpsc::UnboundedSender<(bool, bool)>);

    impl crate::executor::Job for ShutdownWitnessJob {
        fn id(&self) -> crate::executor::JobId {
            crate::executor::JobId::new("shutdown-witness")
        }
        fn name(&self) -> &str {
            "ShutdownWitnessJob"
        }
        fn error_policy(&self) -> crate::executor::ErrorPolicy {
            crate::executor::ErrorPolicy::FailFast
        }
        fn priority(&self) -> crate::executor::Priority {
            crate::executor::Priority::ON_DEMAND
        }
        fn create_tasks(&self) -> Vec<Box<dyn crate::executor::Task>> {
            vec![Box::new(ShutdownWitnessTask(self.0.clone()))]
        }
    }

    /// A task can tell a cancel by executor shutdown from any other (#385):
    /// its context reports the shutdown by the time its job's token is
    /// cancelled, and not before.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn tasks_see_the_executor_shutting_down_when_shutdown_cancels_their_job() {
        let (executor, submitter) = JobExecutor::new(ExecutorConfig::default());
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let _job = submitter.submit(ShutdownWitnessJob(tx));
        let wait = std::time::Duration::from_secs(2);

        let started = tokio::time::timeout(wait, rx.recv()).await.unwrap();
        assert_eq!(started, Some((false, false)), "running, not shutting down");

        shutdown.cancel();
        let cancelled = tokio::time::timeout(wait, rx.recv()).await.unwrap();
        assert_eq!(cancelled, Some((true, true)), "cancelled by the shutdown");

        let _ = run.await;
    }

    /// Borrows every idle CPU permit it can and reports how many.
    struct BorrowWitnessTask(mpsc::UnboundedSender<usize>);

    impl crate::executor::Task for BorrowWitnessTask {
        fn name(&self) -> &str {
            "BorrowWitnessTask"
        }
        fn resource_type(&self) -> crate::executor::ResourceType {
            crate::executor::ResourceType::CPU
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a mut crate::executor::TaskContext,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = crate::executor::TaskResult> + Send + 'a>,
        > {
            Box::pin(async move {
                let _ = self.0.send(ctx.try_borrow_cpu(usize::MAX).len());
                crate::executor::TaskResult::Success
            })
        }
    }

    struct BorrowWitnessJob(mpsc::UnboundedSender<usize>);

    impl crate::executor::Job for BorrowWitnessJob {
        fn id(&self) -> crate::executor::JobId {
            crate::executor::JobId::new("borrow-witness")
        }
        fn name(&self) -> &str {
            "BorrowWitnessJob"
        }
        fn error_policy(&self) -> crate::executor::ErrorPolicy {
            crate::executor::ErrorPolicy::FailFast
        }
        fn priority(&self) -> crate::executor::Priority {
            crate::executor::Priority::ON_DEMAND
        }
        fn create_tasks(&self) -> Vec<Box<dyn crate::executor::Task>> {
            vec![Box::new(BorrowWitnessTask(self.0.clone()))]
        }
    }

    /// A dispatched task borrows from its lane's CPU pool (#450): every
    /// idle permit, which is all but its own on an idle executor.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_dispatched_task_borrows_from_its_lanes_cpu_pool() {
        let (executor, submitter) = JobExecutor::new(ExecutorConfig::default());
        let pools = Arc::clone(&executor.resource_pools);
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let _job = submitter.submit(BorrowWitnessJob(tx));
        let borrowed = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            borrowed,
            pools.capacity(crate::executor::ResourceType::CPU) - 1
        );

        shutdown.cancel();
        let _ = run.await;
    }

    /// A job killed through its handle (the FUSE timeout's path) is
    /// cancelled while the executor keeps running.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_killed_job_is_cancelled_without_the_executor_shutting_down() {
        let (executor, submitter) = JobExecutor::new(ExecutorConfig::default());
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let job = submitter.submit(ShutdownWitnessJob(tx));
        let wait = std::time::Duration::from_secs(2);

        let started = tokio::time::timeout(wait, rx.recv()).await.unwrap();
        assert_eq!(started, Some((false, false)));

        // Nothing else happens on this executor: the kill alone must reach
        // the running task (#407), with no submission to wake the loop.
        job.kill();
        let cancelled = tokio::time::timeout(wait, rx.recv()).await.unwrap();
        assert_eq!(cancelled, Some((true, false)), "killed, not shut down");

        shutdown.cancel();
        let _ = run.await;
    }

    /// A job killed before the executor takes its submission is cancelled
    /// without its task ever running: the gate opens before the loop's
    /// first turn, so the job is admitted on submission (never held), and
    /// that turn's tail reads the kill before it dispatches. A job killed
    /// while held is not this case: see the step harness's
    /// `a_job_killed_while_held_is_dispatched_on_admission_with_its_context_cancelled`
    /// (#407).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_job_killed_while_waiting_never_runs() {
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let config = ExecutorConfig::default().with_admission_gate(gate_rx);
        let (executor, submitter) = JobExecutor::new(config);
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut job = submitter.submit(ShutdownWitnessJob(tx));
        job.kill();
        gate_tx.send_replace(false);
        let wait = std::time::Duration::from_secs(2);

        let started = tokio::time::timeout(wait, rx.recv()).await.unwrap();
        assert_eq!(started, None, "its task never ran");
        tokio::time::timeout(wait, job.wait()).await.unwrap();
        assert_eq!(job.status(), crate::executor::JobStatus::Cancelled);

        shutdown.cancel();
        let _ = run.await;
    }

    #[tokio::test]
    async fn test_executor_with_telemetry() {
        let config = ExecutorConfig::default();
        let telemetry = Arc::new(NullTelemetrySink);
        let (executor, _submitter) = JobExecutor::with_telemetry(config, telemetry);

        assert_eq!(executor.dispatched_count, 0);
    }
}
