//! The executor driven one step at a time.
//!
//! These tests hold the executor's state and drive a turn of its run loop
//! as [`JobExecutor::run`] does, with nothing running alongside: the
//! turn's event is the test's (a submission taken as the loop takes it,
//! [`JobExecutor::on_submission`]; a task's completion,
//! [`JobExecutor::handle_task_completion`]; the work notification's arm,
//! [`JobExecutor::dispatch_tasks`]), and the turn's tail is
//! [`JobExecutor::end_turn`], the function `run` calls, so the steps run in
//! the loop's order. Where `run` spawns a dispatched task, the harness keeps
//! it: the test runs it itself, in one poll, and hands its completion back.
//! A task "running" is one the loop has dispatched and the test not yet
//! run. The admission clock is the test's ([`JobExecutor::with_clock`]):
//! time passes only when a test moves it.

use super::core::JobExecutor;
use super::dispatch::Dispatched;
use super::{
    ErrorPolicy, ExecutorConfig, Job, JobConcurrencyLimits, JobHandle, JobId, JobResult, JobStatus,
    JobSubmitter, Priority, ResourcePoolConfig, ResourceType, Task, TaskContext, TaskError,
    TaskResult, TaskResultKind, TelemetryEvent, TelemetrySink, TILE_GENERATION_GROUP,
};
use crate::metrics::{MetricEvent, MetricsClient};
use futures::FutureExt;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, Instant};

// =============================================================================
// The harness
// =============================================================================

/// The executor's admission clock, moved by the test.
#[derive(Clone)]
struct TestClock(Arc<Mutex<Instant>>);

impl TestClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }

    fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }
}

/// A [`JobExecutor`] run one step at a time on the test's clock.
struct Harness {
    executor: JobExecutor,
    submitter: JobSubmitter,
    clock: TestClock,
    /// The tasks the loop dispatched, in order, that the test has not run.
    started: VecDeque<Dispatched>,
}

impl Harness {
    fn new(config: ExecutorConfig) -> Self {
        Self::of(JobExecutor::new(config))
    }

    fn of((executor, submitter): (JobExecutor, JobSubmitter)) -> Self {
        let clock = TestClock::new();
        let executor = executor.with_clock({
            let clock = clock.clone();
            move || clock.now()
        });
        Self {
            executor,
            submitter,
            clock,
            started: VecDeque::new(),
        }
    }

    /// Submits `job` and has the executor take it as its run loop does.
    async fn submit(&mut self, job: impl Job + 'static) -> JobHandle {
        let handle = self.submitter.submit(job);
        let submitted = self
            .executor
            .job_receiver
            .try_recv()
            .expect("the job is queued");
        self.executor.on_submission(submitted).await;
        handle
    }

    /// Submits `job` and decides it with no catch-up first, as a decision
    /// taken before a change was seen.
    async fn submit_undecided_change(&mut self, job: impl Job + 'static) -> JobHandle {
        let handle = self.submitter.submit(job);
        let submitted = self.executor.job_receiver.try_recv().unwrap();
        self.executor.handle_job_submission(submitted).await;
        handle
    }

    /// The run loop's tail, [`JobExecutor::end_turn`], the tasks it
    /// dispatches kept for the test.
    async fn tail(&mut self) {
        let started = &mut self.started;
        self.executor
            .end_turn(&mut |dispatched| started.push_back(dispatched))
            .await;
    }

    /// The work notification's arm, when a notification is pending (one
    /// poll of it): the tasks it dispatches kept for the test. Whether it
    /// fired.
    async fn notified(&mut self) -> bool {
        if self
            .executor
            .work_notify
            .notified()
            .now_or_never()
            .is_none()
        {
            return false;
        }
        let started = &mut self.started;
        self.executor
            .dispatch_tasks(&mut |dispatched| started.push_back(dispatched))
            .await;
        true
    }

    /// The next task the loop dispatched that the test has not run.
    fn started(&mut self) -> Option<Dispatched> {
        self.started.pop_front()
    }

    /// Runs a dispatched task, which must end in one poll, and hands its
    /// completion to the executor.
    async fn finish(&mut self, dispatched: Dispatched) {
        let completion = dispatched
            .run()
            .now_or_never()
            .expect("the task ends in one poll");
        self.executor.handle_task_completion(completion).await;
    }

    /// A tail, then a turn per task dispatched, each task run to its end
    /// and its completion followed by the tail, until nothing is
    /// dispatched.
    async fn run_ready(&mut self) {
        self.tail().await;
        while let Some(dispatched) = self.started() {
            self.finish(dispatched).await;
            self.tail().await;
        }
    }

    fn admitted_tiles(&self) -> u64 {
        self.executor.job_counts.admitted_tiles()
    }

    fn waiting(&self) -> usize {
        self.executor.waiting_for_permit.len()
    }

    fn counts(&self) -> (usize, usize) {
        let counts = &self.executor.job_counts;
        (counts.running(), counts.waiting())
    }

    fn available(&self, group: &str) -> Option<usize> {
        self.executor.config.job_concurrency_limits.available(group)
    }
}

/// An executor config whose tile-generation group holds `tiles`.
fn tile_group(tiles: usize) -> ExecutorConfig {
    ExecutorConfig {
        job_concurrency_limits: JobConcurrencyLimits::empty()
            .with_group(TILE_GENERATION_GROUP, tiles),
        ..ExecutorConfig::default()
    }
}

// =============================================================================
// Test doubles
// =============================================================================

/// A job of the tile-generation group with no task: admitted, it is done.
struct TileJob(u32);

impl Job for TileJob {
    fn id(&self) -> JobId {
        JobId::new(format!("tile-{}", self.0))
    }
    fn name(&self) -> &str {
        "TileJob"
    }
    fn priority(&self) -> Priority {
        Priority::PREFETCH
    }
    fn concurrency_group(&self) -> Option<&str> {
        Some(TILE_GENERATION_GROUP)
    }
    fn create_tasks(&self) -> Vec<Box<dyn Task>> {
        Vec::new()
    }
}

/// A cache GC job: no group, housekeeping, no task.
struct GcJob;

impl Job for GcJob {
    fn id(&self) -> JobId {
        JobId::new("gc")
    }
    fn name(&self) -> &str {
        "CacheGc"
    }
    fn error_policy(&self) -> ErrorPolicy {
        ErrorPolicy::ContinueOnError
    }
    fn priority(&self) -> Priority {
        Priority::HOUSEKEEPING
    }
    fn create_tasks(&self) -> Vec<Box<dyn Task>> {
        Vec::new()
    }
}

/// What a step task does.
#[derive(Clone, Copy, Debug)]
enum Step {
    Succeed,
    Fail,
    Panic,
    /// Ends `Cancelled` once its job is cancelled; never ends before.
    WaitForCancel,
    /// Spawns a [`StepJob`] child with one succeeding step.
    SpawnChild,
}

struct StepTask {
    name: String,
    step: Step,
    ran: Arc<AtomicUsize>,
    child_calls: Calls,
}

impl Task for StepTask {
    fn name(&self) -> &str {
        &self.name
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::CPU
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a mut TaskContext,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = TaskResult> + Send + 'a>> {
        Box::pin(async move {
            self.ran.fetch_add(1, Ordering::Relaxed);
            match self.step {
                Step::Succeed => TaskResult::Success,
                Step::Fail => TaskResult::Failed(TaskError::new("step failed")),
                Step::Panic => panic!("a step that panics"),
                Step::WaitForCancel => {
                    ctx.cancellation_token().cancelled().await;
                    TaskResult::Cancelled
                }
                Step::SpawnChild => {
                    let child = StepJob::new("child", ErrorPolicy::FailFast, &[Step::Succeed])
                        .recording_into(Arc::clone(&self.child_calls));
                    assert!(ctx.spawn_child_job(child, "SpawnChild"));
                    TaskResult::Success
                }
            }
        })
    }
}

/// Each hook call: the status it was given and the result's task counts
/// (succeeded, failed, cancelled).
type Calls = Arc<Mutex<Vec<(JobStatus, usize, usize, usize)>>>;

fn calls_of(calls: &Calls) -> Vec<(JobStatus, usize, usize, usize)> {
    calls.lock().unwrap().clone()
}

/// What a hook sees when it runs, besides its call.
type Witness = Arc<dyn Fn() + Send + Sync>;

/// A job of steps under a policy that records every call of its hook.
struct StepJob {
    id: String,
    policy: ErrorPolicy,
    steps: Vec<Step>,
    calls: Calls,
    ran: Arc<AtomicUsize>,
    child_calls: Calls,
    group: Option<&'static str>,
    witness: Option<Witness>,
}

impl StepJob {
    fn new(id: &str, policy: ErrorPolicy, steps: &[Step]) -> Self {
        Self {
            id: id.to_string(),
            policy,
            steps: steps.to_vec(),
            calls: Calls::default(),
            ran: Arc::default(),
            child_calls: Calls::default(),
            group: None,
            witness: None,
        }
    }

    /// One succeeding step under FailFast.
    fn one_step(id: &str) -> Self {
        Self::new(id, ErrorPolicy::FailFast, &[Step::Succeed])
    }

    fn recording_into(mut self, calls: Calls) -> Self {
        self.calls = calls;
        self
    }

    fn in_group(mut self, group: &'static str) -> Self {
        self.group = Some(group);
        self
    }

    fn witnessed_by(mut self, witness: impl Fn() + Send + Sync + 'static) -> Self {
        self.witness = Some(Arc::new(witness));
        self
    }

    fn calls(&self) -> Calls {
        Arc::clone(&self.calls)
    }

    fn ran(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.ran)
    }
}

impl Job for StepJob {
    fn id(&self) -> JobId {
        JobId::new(&self.id)
    }

    fn name(&self) -> &str {
        "StepJob"
    }

    fn error_policy(&self) -> ErrorPolicy {
        self.policy.clone()
    }

    fn concurrency_group(&self) -> Option<&str> {
        self.group
    }

    fn create_tasks(&self) -> Vec<Box<dyn Task>> {
        self.steps
            .iter()
            .enumerate()
            .map(|(i, step)| {
                Box::new(StepTask {
                    name: format!("step-{i}"),
                    step: *step,
                    ran: Arc::clone(&self.ran),
                    child_calls: Arc::clone(&self.child_calls),
                }) as Box<dyn Task>
            })
            .collect()
    }

    fn on_complete(&self, result: &JobResult, status: JobStatus) {
        if let Some(witness) = &self.witness {
            witness();
        }
        self.calls.lock().unwrap().push((
            status,
            result.succeeded_tasks.len(),
            result.failed_tasks.len(),
            result.cancelled_tasks.len(),
        ));
    }
}

/// Keeps the task completions the executor reports.
#[derive(Default)]
struct Completions(Mutex<Vec<(String, TaskResultKind)>>);

impl TelemetrySink for Completions {
    fn emit(&self, event: TelemetryEvent) {
        if let TelemetryEvent::TaskCompleted {
            task_name, result, ..
        } = event
        {
            self.0.lock().unwrap().push((task_name, result));
        }
    }
}

// =============================================================================
// Admission: rate, gate and groups
// =============================================================================

/// A job with no group needs no token: a GC job is admitted at once under a
/// rate that holds a tile job, and counts as no tile.
#[tokio::test]
async fn a_job_without_a_group_passes_the_rate() {
    let (_rate_tx, rate_rx) = watch::channel(Some(2.0));
    let mut h = Harness::new(tile_group(16).with_admission_rate(rate_rx));

    let tile = h.submit(TileJob(0)).await;
    let gc = h.submit(GcJob).await;
    h.tail().await;

    assert_eq!(gc.status(), JobStatus::Succeeded);
    assert_eq!(tile.status(), JobStatus::Pending);
    assert_eq!(h.admitted_tiles(), 0);
}

/// Under 2 tiles a second, tile jobs wait for their tokens: none at t0, none
/// at t0 + 499 ms, one at t0 + 500 ms, and one token admits one job.
#[tokio::test]
async fn a_tile_job_waits_for_its_token_and_one_token_admits_one() {
    let (_rate_tx, rate_rx) = watch::channel(Some(2.0));
    let mut h = Harness::new(tile_group(16).with_admission_rate(rate_rx));

    for i in 0..4 {
        h.submit(TileJob(i)).await;
    }
    h.tail().await;
    assert_eq!(h.counts(), (0, 4));
    assert_eq!(h.admitted_tiles(), 0, "no token before one is earned");

    h.clock.advance(Duration::from_millis(499));
    h.executor.start_waiting_jobs().await;
    assert_eq!(h.admitted_tiles(), 0, "not yet due");

    h.clock.advance(Duration::from_millis(1));
    h.executor.start_waiting_jobs().await;
    assert_eq!(h.admitted_tiles(), 1, "one token at 2 a second");
    assert_eq!(h.waiting(), 3);
}

/// A rate opened while tile jobs wait for tokens admits every one of them
/// in the pass that catches up with it.
#[tokio::test]
async fn an_opened_rate_admits_every_waiting_tile() {
    let (rate_tx, rate_rx) = watch::channel(Some(2.0));
    let mut h = Harness::new(tile_group(16).with_admission_rate(rate_rx));
    for i in 0..4 {
        h.submit(TileJob(i)).await;
    }

    rate_tx.send_replace(None);
    h.executor.catch_up_admission().await;
    h.tail().await;

    assert_eq!(h.admitted_tiles(), 4);
    assert_eq!(h.counts(), (0, 0));
}

/// Under a rate, a tile job submitted when a token is there queues behind
/// the tile job already waiting, which takes the token.
#[tokio::test]
async fn under_a_rate_a_new_tile_job_queues_behind_the_waiting_ones() {
    let (_rate_tx, rate_rx) = watch::channel(Some(1.0));
    let mut h = Harness::new(tile_group(16).with_admission_rate(rate_rx));
    let oldest = h.submit(TileJob(0)).await;
    assert_eq!(h.waiting(), 1, "no token yet");

    h.clock.advance(Duration::from_secs(1));
    let newest = h.submit(TileJob(1)).await;
    assert_eq!(h.waiting(), 2, "the newest is held, the token there");
    h.tail().await;
    h.tail().await;

    assert_eq!(oldest.status(), JobStatus::Succeeded);
    assert_eq!(newest.status(), JobStatus::Pending);
    assert_eq!(h.admitted_tiles(), 1);
    assert_eq!(h.counts(), (0, 1));
}

/// A paused gate holds every job, grouped or not, and spends no token while
/// time passes; once it opens, the GC job is admitted and one second's worth
/// of tokens at most admits one tile.
#[tokio::test]
async fn a_paused_gate_holds_every_job_and_spends_no_token() {
    let (gate_tx, gate_rx) = watch::channel(true);
    let (_rate_tx, rate_rx) = watch::channel(Some(1.0));
    let mut h = Harness::new(
        tile_group(16)
            .with_admission_gate(gate_rx)
            .with_admission_rate(rate_rx),
    );
    for i in 0..3 {
        h.submit(TileJob(i)).await;
    }
    let gc = h.submit(GcJob).await;

    h.clock.advance(Duration::from_secs(5));
    h.executor.start_waiting_jobs().await;
    h.tail().await;
    assert_eq!(h.counts(), (0, 4), "all held by the gate");
    assert_eq!(h.admitted_tiles(), 0, "the gate holds tiles");

    gate_tx.send_replace(false);
    h.executor.catch_up_admission().await;
    h.tail().await;
    assert_eq!(gc.status(), JobStatus::Succeeded);
    assert_eq!(h.admitted_tiles(), 1, "one second's worth at most");
    assert_eq!(h.counts(), (0, 2));
}

/// A job decided after the gate opened but before the opening was seen is
/// held, and the opening's pass admits in heap order: the oldest takes the
/// group's one permit, the newcomer waits behind it.
#[tokio::test]
async fn a_job_decided_before_an_unseen_opening_is_held_and_waits_its_turn() {
    let (gate_tx, gate_rx) = watch::channel(true);
    let mut h = Harness::new(tile_group(1).with_admission_gate(gate_rx));
    let oldest = h
        .submit(StepJob::one_step("oldest").in_group(TILE_GENERATION_GROUP))
        .await;
    h.submit(TileJob(1)).await;

    gate_tx.send_replace(false);
    let newcomer = h.submit_undecided_change(TileJob(2)).await;
    assert_eq!(h.waiting(), 3, "the newcomer is held");

    h.executor.catch_up_admission().await;
    assert_eq!(oldest.status(), JobStatus::Running);
    assert_eq!(newcomer.status(), JobStatus::Pending);
    assert_eq!(h.waiting(), 2);
}

/// A rate or gate change that arrives with a submission is caught up before
/// the submission is decided: an opened rate admits the two waiting tiles
/// and then the new one; an opened gate gives the group's permit to the
/// oldest held job, not to the newcomer.
#[tokio::test]
async fn a_change_that_arrives_with_a_submission_is_caught_up_first() {
    let (rate_tx, rate_rx) = watch::channel(Some(0.001));
    let mut h = Harness::new(tile_group(16).with_admission_rate(rate_rx));
    h.submit(TileJob(0)).await;
    h.submit(TileJob(1)).await;
    assert_eq!(h.waiting(), 2);

    rate_tx.send_replace(None);
    h.submit(TileJob(2)).await;
    assert_eq!(h.admitted_tiles(), 3);
    assert_eq!(h.waiting(), 0);

    let (gate_tx, gate_rx) = watch::channel(true);
    let mut h = Harness::new(tile_group(1).with_admission_gate(gate_rx));
    let oldest = h
        .submit(StepJob::one_step("oldest").in_group(TILE_GENERATION_GROUP))
        .await;
    h.submit(TileJob(1)).await;
    gate_tx.send_replace(false);
    let newcomer = h.submit(TileJob(2)).await;
    assert_eq!(oldest.status(), JobStatus::Running);
    assert_eq!(newcomer.status(), JobStatus::Pending);
    assert_eq!(h.admitted_tiles(), 1, "the oldest alone");
}

/// A rate change is caught up at the top of a turn, before any completion
/// is handled: with five tasks finished and not yet handed back, the opened
/// rate admits the waiting tiles in `begin_turn`, which then arms no timer.
#[tokio::test]
async fn a_change_is_caught_up_at_the_top_of_a_turn() {
    let (rate_tx, rate_rx) = watch::channel(Some(0.001));
    let mut h = Harness::new(tile_group(16).with_admission_rate(rate_rx));
    h.submit(TileJob(0)).await;
    h.submit(TileJob(1)).await;
    let mut running = Vec::new();
    for i in 0..5 {
        h.submit(StepJob::one_step(&format!("held-{i}"))).await;
        h.tail().await;
        running.push(h.started().expect("its step dispatches"));
    }
    assert_eq!(h.admitted_tiles(), 0);

    rate_tx.send_replace(None);
    let due = h.executor.begin_turn().await;

    assert_eq!(h.admitted_tiles(), 2, "admitted before the completions");
    assert_eq!(due, None, "an open rate arms no timer");
}

/// A tile job held for its group's permit keeps the token that came due
/// meanwhile, and is admitted when the permit frees with the clock
/// unchanged.
#[tokio::test]
async fn a_tile_job_held_for_its_permit_keeps_its_token() {
    let (_rate_tx, rate_rx) = watch::channel(Some(1.0));
    let mut h = Harness::new(tile_group(1).with_admission_rate(rate_rx));
    let first = h
        .submit(StepJob::one_step("first").in_group(TILE_GENERATION_GROUP))
        .await;
    h.clock.advance(Duration::from_secs(1));
    h.tail().await;
    assert_eq!(h.admitted_tiles(), 1, "the first token admits it");
    assert!(
        h.started().is_none(),
        "the tail dispatches before it admits: the step waits for the next turn"
    );
    assert!(h.notified().await, "the admission wakes the loop");
    h.tail().await;
    let running = h.started().expect("its step dispatches");

    let next = h.submit(TileJob(1)).await;
    h.clock.advance(Duration::from_secs(1));
    h.executor.start_waiting_jobs().await;
    assert_eq!(h.admitted_tiles(), 1, "the group is full");
    assert_eq!(next.status(), JobStatus::Pending);

    h.finish(running).await;
    h.tail().await;
    h.tail().await;
    assert_eq!(first.status(), JobStatus::Succeeded);
    assert_eq!(next.status(), JobStatus::Succeeded, "the kept token");
    assert_eq!(h.admitted_tiles(), 2);
}

/// The due instant is the one a token is due at for a waiting tile job,
/// still that instant once it has passed; none without a rate, while the
/// gate is paused, or when no tile job waits.
#[tokio::test]
async fn the_due_instant_is_armed_only_for_a_waiting_tile_job() {
    let (_rate_tx, rate_rx) = watch::channel(Some(1.0));
    let mut h = Harness::new(tile_group(16).with_admission_rate(rate_rx));
    let held_at = h.clock.now();
    h.submit(TileJob(0)).await;
    assert_eq!(
        h.executor.admission_token_due(),
        Some(held_at + Duration::from_secs(1))
    );
    h.clock.advance(Duration::from_secs(2));
    assert_eq!(
        h.executor.admission_token_due(),
        Some(held_at + Duration::from_secs(1)),
        "still due once passed"
    );

    // No rate: a tile job held for its group's permit.
    let mut h = Harness::new(tile_group(1));
    h.submit(StepJob::one_step("first").in_group(TILE_GENERATION_GROUP))
        .await;
    h.submit(TileJob(1)).await;
    assert_eq!(h.waiting(), 1);
    assert_eq!(h.executor.admission_token_due(), None, "no rate");

    // A paused gate.
    let (_rate_tx, rate_rx) = watch::channel(Some(1.0));
    let (_gate_tx, gate_rx) = watch::channel(true);
    let mut h = Harness::new(
        tile_group(16)
            .with_admission_rate(rate_rx)
            .with_admission_gate(gate_rx),
    );
    h.submit(TileJob(0)).await;
    assert_eq!(h.executor.admission_token_due(), None, "paused");

    // Only a GC job waits: held by an opening no pass has seen.
    let (_rate_tx, rate_rx) = watch::channel(Some(1.0));
    let (gate_tx, gate_rx) = watch::channel(true);
    let mut h = Harness::new(
        tile_group(16)
            .with_admission_rate(rate_rx)
            .with_admission_gate(gate_rx),
    );
    gate_tx.send_replace(false);
    h.submit_undecided_change(GcJob).await;
    assert_eq!(h.waiting(), 1);
    assert_eq!(h.executor.admission_token_due(), None, "no tile waits");
}

/// A job naming a group that is not configured has no limit, while a job
/// of a full configured group waits.
#[tokio::test]
async fn an_unconfigured_group_is_unlimited_and_a_full_group_holds() {
    let mut h = Harness::new(ExecutorConfig {
        job_concurrency_limits: JobConcurrencyLimits::empty().with_group("configured", 1),
        ..ExecutorConfig::default()
    });
    let first = h
        .submit(StepJob::one_step("first").in_group("configured"))
        .await;
    let full = h
        .submit(StepJob::one_step("full").in_group("configured"))
        .await;
    let unconfigured = h
        .submit(StepJob::one_step("unconfigured").in_group("nowhere"))
        .await;
    h.tail().await;

    assert_eq!(first.status(), JobStatus::Running);
    assert_eq!(full.status(), JobStatus::Pending);
    assert_eq!(unconfigured.status(), JobStatus::Running);
    assert_eq!(h.counts(), (2, 1));
}

/// Without a rate every tile job is admitted at once and counted.
#[tokio::test]
async fn without_a_rate_tile_jobs_are_admitted_and_counted() {
    let mut h = Harness::new(tile_group(16));
    for i in 0..3 {
        h.submit(TileJob(i)).await;
    }
    assert_eq!(h.admitted_tiles(), 3);
    assert_eq!(h.waiting(), 0);
}

/// Jobs held by the gate count as waiting and not running, and are left
/// out of the watchdog's figure; an admitted job counts as running until
/// its completion is handled.
#[tokio::test]
async fn job_counts_split_held_and_running_and_the_watchdog_figure_excludes_held() {
    let (gate_tx, gate_rx) = watch::channel(true);
    let mut h = Harness::new(ExecutorConfig::default().with_admission_gate(gate_rx));
    h.submit(StepJob::new("held-0", ErrorPolicy::FailFast, &[]))
        .await;
    h.submit(StepJob::new("held-1", ErrorPolicy::FailFast, &[]))
        .await;
    h.tail().await;
    assert_eq!(h.counts(), (0, 2));
    assert_eq!(
        h.executor.pending_work_count.load(Ordering::Relaxed),
        0,
        "the watchdog's figure leaves held jobs out"
    );

    gate_tx.send_replace(false);
    h.executor.catch_up_admission().await;
    h.tail().await;
    assert_eq!(h.counts(), (0, 0));

    h.submit(StepJob::one_step("running")).await;
    h.tail().await;
    let running = h.started().unwrap();
    assert_eq!(h.counts(), (1, 0), "running until its completion");
    h.finish(running).await;
    h.tail().await;
    assert_eq!(h.counts(), (0, 0));
}

// =============================================================================
// Tasks, policies and endings
// =============================================================================

/// A job's tasks are dispatched one at a time, in order, each after the
/// previous one's completion, and the job then succeeds; a job with no task
/// succeeds when the finished jobs are completed.
#[tokio::test]
async fn a_jobs_tasks_run_one_at_a_time_in_order_and_it_then_succeeds() {
    let mut h = Harness::new(ExecutorConfig::default());
    let job = StepJob::new("steps", ErrorPolicy::FailFast, &[Step::Succeed; 3]);
    let calls = job.calls();
    let handle = h.submit(job).await;
    h.tail().await;

    for step in ["step-0", "step-1", "step-2"] {
        let dispatched = h.started().expect("the next step");
        assert_eq!(dispatched.task_name, step);
        assert!(h.started().is_none(), "one at a time");
        h.finish(dispatched).await;
        h.tail().await;
    }
    assert_eq!(handle.status(), JobStatus::Succeeded);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Succeeded, 3, 0, 0)]);

    let empty = StepJob::new("empty", ErrorPolicy::FailFast, &[]);
    let calls = empty.calls();
    let handle = h.submit(empty).await;
    h.executor.complete_finished_jobs().await;
    assert_eq!(handle.status(), JobStatus::Succeeded);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Succeeded, 0, 0, 0)]);
}

/// After a failure only a policy that continues dispatches the next task:
/// FailFast dispatches nothing more and fails, ContinueOnError runs every
/// task and fails at the end.
#[tokio::test]
async fn after_a_failure_only_a_continuing_policy_dispatches_the_next_task() {
    let steps = [Step::Succeed, Step::Fail, Step::Succeed];

    let mut h = Harness::new(ExecutorConfig::default());
    let job = StepJob::new("fail-fast", ErrorPolicy::FailFast, &steps);
    let (calls, ran) = (job.calls(), job.ran());
    let handle = h.submit(job).await;
    h.tail().await;
    for _ in 0..2 {
        let dispatched = h.started().unwrap();
        h.finish(dispatched).await;
        h.tail().await;
    }
    assert!(h.started().is_none(), "nothing after the failure");
    assert_eq!(handle.status(), JobStatus::Failed);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Failed, 1, 1, 0)]);
    assert_eq!(ran.load(Ordering::Relaxed), 2);

    let mut h = Harness::new(ExecutorConfig::default());
    let job = StepJob::new("continue", ErrorPolicy::ContinueOnError, &steps);
    let calls = job.calls();
    let handle = h.submit(job).await;
    h.tail().await;
    for _ in 0..2 {
        let dispatched = h.started().unwrap();
        h.finish(dispatched).await;
        h.tail().await;
    }
    let last = h.started().expect("the step after the failure");
    assert_eq!(last.task_name, "step-2");
    h.finish(last).await;
    h.tail().await;
    assert_eq!(handle.status(), JobStatus::Failed);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Failed, 2, 1, 0)]);
}

/// A kill cancels the dispatched task's token, not the executor's; the
/// task ends Cancelled, the tail after its completion reads the kill and
/// the job ends Cancelled, dispatches nothing more, and is told once:
/// shutdown does not tell it again.
#[tokio::test]
async fn a_kill_cancels_the_dispatched_task_but_not_the_executor() {
    let mut h = Harness::new(ExecutorConfig::default());
    let job = StepJob::new(
        "killed",
        ErrorPolicy::FailFast,
        &[Step::WaitForCancel, Step::Succeed],
    );
    let calls = job.calls();
    let handle = h.submit(job).await;
    h.tail().await;
    let dispatched = h.started().unwrap();

    handle.kill();
    assert!(dispatched.ctx.is_cancelled());
    assert!(!dispatched.ctx.is_shutting_down());

    h.finish(dispatched).await;
    h.tail().await;
    assert!(h.started().is_none(), "nothing after the kill");
    assert_eq!(handle.status(), JobStatus::Cancelled);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Cancelled, 0, 0, 1)]);

    h.executor.shutdown().await;
    assert_eq!(calls_of(&calls).len(), 1, "shutdown does not tell it again");
}

/// A job killed while the gate holds it, then admitted by the catch-up at
/// the top of a turn, is dispatched by that turn's work notification arm
/// before the turn's tail reads its kill: its task starts with its context
/// already cancelled, because the kill cancelled the job's token at once
/// (the job's token is shared with its handle), and the job ends Cancelled
/// once the tail reads the kill. The arm dispatching before the signals
/// are read is the open hazard of #554: a task that never reads its token
/// would run.
#[tokio::test]
async fn a_job_killed_while_held_is_dispatched_on_admission_with_its_context_cancelled() {
    let (gate_tx, gate_rx) = watch::channel(true);
    let mut h = Harness::new(ExecutorConfig::default().with_admission_gate(gate_rx));
    let job = StepJob::new("held", ErrorPolicy::FailFast, &[Step::WaitForCancel]);
    let (calls, ran) = (job.calls(), job.ran());
    let handle = h.submit(job).await;
    h.tail().await;
    assert_eq!(h.waiting(), 1, "held by the gate");

    handle.kill();
    gate_tx.send_replace(false);
    h.executor.begin_turn().await;
    assert!(h.notified().await, "the admission wakes the loop");
    let dispatched = h
        .started()
        .expect("dispatched before the kill is read (#407)");
    assert!(dispatched.ctx.is_cancelled(), "its context is cancelled");
    assert_eq!(handle.status(), JobStatus::Running, "the kill not yet read");

    h.tail().await;
    assert_eq!(handle.status(), JobStatus::Cancelled);
    h.finish(dispatched).await;
    h.tail().await;
    assert_eq!(ran.load(Ordering::Relaxed), 1, "its task ran");
    assert_eq!(calls_of(&calls), vec![(JobStatus::Cancelled, 0, 0, 1)]);
}

/// The tail reads the kills before it dispatches: a job killed while its
/// task waits in the queue for a pool permit has its task discarded when
/// the permit frees, never run, and ends Cancelled.
#[tokio::test]
async fn the_tail_reads_a_kill_before_it_dispatches_the_killed_jobs_task() {
    let mut h = Harness::new(ExecutorConfig {
        resource_pools: ResourcePoolConfig {
            network: 1,
            disk_io: 1,
            cpu: 1,
        },
        ..ExecutorConfig::default()
    });
    h.submit(StepJob::one_step("blocker")).await;
    h.tail().await;
    let blocker = h.started().unwrap();
    let queued = StepJob::one_step("queued");
    let (calls, ran) = (queued.calls(), queued.ran());
    let queued = h.submit(queued).await;
    h.tail().await;
    assert!(h.started().is_none(), "no CPU permit");

    queued.kill();
    h.finish(blocker).await;
    h.tail().await;

    assert!(
        h.started().is_none(),
        "the killed job's task is not dispatched"
    );
    assert_eq!(ran.load(Ordering::Relaxed), 0);
    assert_eq!(queued.status(), JobStatus::Cancelled);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Cancelled, 0, 0, 0)]);
}

/// Completing a job releases its group's permit, whether it was killed or
/// failed, so the next job of the group is admitted.
#[tokio::test]
async fn completing_a_job_releases_its_group_permit() {
    const GROUP: &str = "one-at-a-time";
    let one_at_a_time = || ExecutorConfig {
        job_concurrency_limits: JobConcurrencyLimits::empty().with_group(GROUP, 1),
        ..ExecutorConfig::default()
    };

    // Killed.
    let mut h = Harness::new(one_at_a_time());
    let killed = h
        .submit(
            StepJob::new("killed", ErrorPolicy::FailFast, &[Step::WaitForCancel]).in_group(GROUP),
        )
        .await;
    let next = h.submit(StepJob::one_step("next").in_group(GROUP)).await;
    h.tail().await;
    let dispatched = h.started().unwrap();
    assert_eq!(h.available(GROUP), Some(0));
    killed.kill();
    h.tail().await;
    h.finish(dispatched).await;
    h.tail().await;
    assert_eq!(killed.status(), JobStatus::Cancelled);
    assert_eq!(next.status(), JobStatus::Running, "the next one admitted");

    // Failed under FailFast, by a panic.
    let mut h = Harness::new(one_at_a_time());
    let failed = h
        .submit(
            StepJob::new(
                "failed",
                ErrorPolicy::FailFast,
                &[Step::Panic, Step::Succeed],
            )
            .in_group(GROUP),
        )
        .await;
    h.tail().await;
    let dispatched = h.started().unwrap();
    h.finish(dispatched).await;
    h.tail().await;
    assert_eq!(failed.status(), JobStatus::Failed);
    assert_eq!(h.available(GROUP), Some(1));
    let next = h.submit(StepJob::one_step("next").in_group(GROUP)).await;
    assert_eq!(next.status(), JobStatus::Running);
}

/// Shutdown marks itself before it cancels the jobs: a dispatched task's
/// context then reads cancelled and shutting down, and the running job is
/// told Cancelled with the shutdown already marked. A job still waiting for
/// admission is not told, its handle stays Pending, and the task queue is
/// emptied.
#[tokio::test]
async fn shutdown_marks_itself_before_cancelling_and_tells_only_running_jobs() {
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut h = Harness::new(ExecutorConfig::default().with_admission_gate(gate_rx));
    let shutting_down = h.executor.shutting_down.clone();
    let marked_when_told = Arc::new(OnceLock::new());
    let running = StepJob::new(
        "running",
        ErrorPolicy::FailFast,
        &[Step::WaitForCancel, Step::Succeed],
    )
    .witnessed_by({
        let marked = Arc::clone(&marked_when_told);
        move || {
            let _ = marked.set(shutting_down.is_cancelled());
        }
    });
    let running_calls = running.calls();
    let running = h.submit(running).await;
    h.tail().await;
    let dispatched = h.started().unwrap();

    gate_tx.send_replace(true);
    let waiting = StepJob::one_step("waiting");
    let waiting_calls = waiting.calls();
    let waiting = h.submit(waiting).await;
    assert_eq!(h.waiting(), 1);

    h.executor.shutdown().await;

    assert!(dispatched.ctx.is_cancelled() && dispatched.ctx.is_shutting_down());
    assert_eq!(running.status(), JobStatus::Cancelled);
    assert_eq!(
        calls_of(&running_calls),
        vec![(JobStatus::Cancelled, 0, 0, 0)]
    );
    assert_eq!(marked_when_told.get(), Some(&true), "marked before told");
    assert!(calls_of(&waiting_calls).is_empty());
    assert_eq!(waiting.status(), JobStatus::Pending);
    assert!(h.executor.task_queue.lock().await.is_empty());
}

/// A dispatched task's context borrows from its lane's CPU pool: every idle
/// permit, all but its own on an idle executor.
#[tokio::test]
async fn a_dispatched_context_borrows_from_its_lanes_cpu_pool() {
    let mut h = Harness::new(ExecutorConfig::default());
    let pools = Arc::clone(&h.executor.resource_pools);
    h.submit(StepJob::one_step("borrower")).await;
    h.tail().await;
    let dispatched = h.started().unwrap();

    assert_eq!(
        dispatched.ctx.try_borrow_cpu(usize::MAX).len(),
        pools.capacity(ResourceType::CPU) - 1
    );
}

/// The gate holds new jobs only: an admitted job runs every task while it
/// is paused.
#[tokio::test]
async fn an_admitted_job_runs_every_task_while_the_gate_is_paused() {
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut h = Harness::new(ExecutorConfig::default().with_admission_gate(gate_rx));
    let job = StepJob::new("admitted", ErrorPolicy::FailFast, &[Step::Succeed; 3]);
    let handle = h.submit(job).await;
    h.tail().await;
    let first = h.started().unwrap();

    gate_tx.send_replace(true);
    h.executor.catch_up_admission().await;
    h.finish(first).await;
    for step in ["step-1", "step-2"] {
        h.tail().await;
        let dispatched = h.started().expect("paused, still dispatched");
        assert_eq!(dispatched.task_name, step);
        h.finish(dispatched).await;
    }
    h.tail().await;
    assert_eq!(handle.status(), JobStatus::Succeeded);
}

/// The hook is told once, before the handle reports the end and before the
/// group's permit is released; later turns and shutdown do not tell it
/// again.
#[tokio::test]
async fn the_hook_is_told_once_before_the_handle_and_the_permit() {
    const GROUP: &str = "one-at-a-time";
    let mut h = Harness::new(ExecutorConfig {
        job_concurrency_limits: JobConcurrencyLimits::empty().with_group(GROUP, 1),
        ..ExecutorConfig::default()
    });
    let handle_slot: Arc<OnceLock<JobHandle>> = Arc::new(OnceLock::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let limits = h.executor.config.job_concurrency_limits.clone();
    let job = StepJob::one_step("ordered").in_group(GROUP).witnessed_by({
        let (handle_slot, seen) = (Arc::clone(&handle_slot), Arc::clone(&seen));
        move || {
            let status = handle_slot.get().map(JobHandle::status);
            seen.lock().unwrap().push((status, limits.available(GROUP)));
        }
    });
    let calls = job.calls();
    let handle = h.submit(job).await;
    let _ = handle_slot.set(handle.clone());

    h.run_ready().await;

    assert_eq!(
        *seen.lock().unwrap(),
        vec![(Some(JobStatus::Running), Some(0))],
        "told before the handle and the permit"
    );
    assert!(handle.status().is_terminal());
    assert_eq!(h.available(GROUP), Some(1));
    h.submit(StepJob::one_step("other")).await;
    h.run_ready().await;
    h.executor.shutdown().await;
    assert_eq!(calls_of(&calls).len(), 1, "told once");
}

/// A child job spawned by a task is started, run and told like any job,
/// counted in its parent, and the parent completes after it.
#[tokio::test]
async fn a_child_job_is_started_completed_told_and_counted_in_its_parent() {
    let mut h = Harness::new(ExecutorConfig::default());
    let parent = StepJob::new("parent", ErrorPolicy::FailFast, &[Step::SpawnChild]);
    let (calls, child_calls) = (parent.calls(), Arc::clone(&parent.child_calls));
    let parent = h.submit(parent).await;
    h.tail().await;
    let spawning = h.started().unwrap();
    h.finish(spawning).await;
    h.tail().await;
    assert_eq!(parent.status(), JobStatus::Running, "its child is running");

    let child = h.started().expect("the child's step");
    assert_eq!(child.job_id, JobId::new("child"));
    h.finish(child).await;
    h.tail().await;
    assert_eq!(
        calls_of(&child_calls),
        vec![(JobStatus::Succeeded, 1, 0, 0)]
    );
    assert_eq!(
        h.executor.active_jobs.lock().await[parent.id()].succeeded_children,
        vec![JobId::new("child")]
    );
    assert!(calls_of(&calls).is_empty(), "the parent completes after it");

    h.tail().await;
    assert_eq!(parent.status(), JobStatus::Succeeded);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Succeeded, 1, 0, 0)]);
}

/// A job whose one task waits for a pool permit is neither dispatched nor
/// completed; once the blocker's task ends, it is dispatched.
#[tokio::test]
async fn a_one_task_job_waiting_for_a_pool_permit_is_not_complete() {
    let mut h = Harness::new(ExecutorConfig {
        resource_pools: ResourcePoolConfig {
            network: 1,
            disk_io: 1,
            cpu: 1,
        },
        ..ExecutorConfig::default()
    });
    h.submit(StepJob::one_step("blocker")).await;
    h.tail().await;
    let blocker = h.started().unwrap();
    let waiting = StepJob::one_step("waiting");
    let calls = waiting.calls();
    let waiting = h.submit(waiting).await;

    h.tail().await;
    assert!(h.started().is_none(), "no CPU permit");
    assert!(!waiting.status().is_terminal());
    assert!(calls_of(&calls).is_empty());

    h.finish(blocker).await;
    h.tail().await;
    let dispatched = h.started().expect("the permit is free");
    assert_eq!(dispatched.job_id, JobId::new("waiting"));
}

/// Each completion is reported with its result's kind: a panicking task as a
/// failed one, then the next task's success.
#[tokio::test]
async fn a_task_completion_is_reported_with_its_kind() {
    let completions = Arc::new(Completions::default());
    let mut h = Harness::of(JobExecutor::with_telemetry(
        ExecutorConfig::default(),
        Arc::clone(&completions) as Arc<dyn TelemetrySink>,
    ));
    let job = StepJob::new(
        "panics",
        ErrorPolicy::ContinueOnError,
        &[Step::Panic, Step::Succeed],
    );
    let calls = job.calls();
    h.submit(job).await;

    h.run_ready().await;

    assert_eq!(
        *completions.0.lock().unwrap(),
        vec![
            ("step-0".to_string(), TaskResultKind::Failed),
            ("step-1".to_string(), TaskResultKind::Success),
        ]
    );
    assert_eq!(calls_of(&calls), vec![(JobStatus::Failed, 1, 1, 0)]);
}

/// A job reports its start to the metrics when it is admitted and its finish
/// exactly once when it leaves: on success, on failure and on a kill.
#[tokio::test]
async fn a_job_reports_its_start_at_admission_and_its_finish_at_completion() {
    for (steps, kill) in [
        (&[Step::Succeed][..], false),
        (&[Step::Fail][..], false),
        (&[Step::WaitForCancel][..], true),
    ] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut h = Harness::of(JobExecutor::with_telemetry_and_metrics(
            ExecutorConfig::default(),
            Arc::new(super::NullTelemetrySink),
            Some(MetricsClient::new(tx)),
        ));
        let mut events = move || {
            let mut events = Vec::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    MetricEvent::JobStarted => events.push("started"),
                    MetricEvent::JobFinished => events.push("finished"),
                    _ => {}
                }
            }
            events
        };

        let handle = h
            .submit(StepJob::new("reported", ErrorPolicy::FailFast, steps))
            .await;
        assert_eq!(events(), vec!["started"], "{steps:?}");
        h.tail().await;
        let dispatched = h.started().unwrap();
        if kill {
            handle.kill();
        }
        h.finish(dispatched).await;
        h.tail().await;
        assert!(handle.status().is_terminal());
        assert_eq!(events(), vec!["finished"], "{steps:?}");
    }
}

/// Every admission decision reads the executor's clock once: a submission
/// decided at once reads it, a submission that queues behind the waiting
/// tiles reads nothing, and a pass over two waiting jobs reads it once, not
/// once a job.
#[tokio::test]
async fn two_admission_decisions_read_the_clock_twice() {
    let (_rate_tx, rate_rx) = watch::channel(Some(1.0));
    let (executor, submitter) = JobExecutor::new(tile_group(16).with_admission_rate(rate_rx));
    let reads = Arc::new(AtomicUsize::new(0));
    let at = Instant::now();
    let mut executor = executor.with_clock({
        let reads = Arc::clone(&reads);
        move || {
            reads.fetch_add(1, Ordering::Relaxed);
            at
        }
    });
    reads.store(0, Ordering::Relaxed);

    for i in 0..2 {
        let _tile = submitter.submit(TileJob(i));
        let submitted = executor.job_receiver.try_recv().unwrap();
        executor.handle_job_submission(submitted).await;
    }
    assert_eq!(executor.waiting_for_permit.len(), 2, "both held");
    assert_eq!(
        reads.load(Ordering::Relaxed),
        1,
        "the first decided, the second queued behind it"
    );

    executor.start_waiting_jobs().await;
    assert_eq!(executor.waiting_for_permit.len(), 2, "no token yet");
    assert_eq!(reads.load(Ordering::Relaxed), 2, "one read for the pass");
}
