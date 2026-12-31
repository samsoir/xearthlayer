//! Every job's completion hook (#533).
//!
//! The executor tells a job its final status through `Job::on_complete`
//! once that status is decided, under every error policy, exactly once, and
//! before the job's handle reports it. These tests run real jobs through a
//! real executor and never call the hook themselves: `CacheGcJob`'s hook was
//! only ever called by its own unit test, which is why `gc_evicted_mb` read 0
//! on every flight.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use xearthlayer::executor::{
    ErrorPolicy, ExecutorConfig, Job, JobConcurrencyLimits, JobExecutor, JobHandle, JobId,
    JobResult, JobStatus, JobSubmitter, ResourcePoolConfig, ResourceType, Task, TaskContext,
    TaskError, TaskResult,
};

const WAIT: Duration = Duration::from_secs(5);

// =============================================================================
// Test doubles
// =============================================================================

/// What a step task does.
#[derive(Clone, Copy, Debug)]
enum Step {
    Succeed,
    Fail,
    /// Says it started, then waits for its job's cancellation.
    WaitForCancel,
    /// Spawns a [`RecordingJob`] child with one succeeding step.
    SpawnChild,
}

struct StepTask {
    name: String,
    step: Step,
    started: Option<mpsc::UnboundedSender<()>>,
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
            if let Some(started) = &self.started {
                let _ = started.send(());
            }
            match self.step {
                Step::Succeed => TaskResult::Success,
                Step::Fail => TaskResult::Failed(TaskError::new("step failed")),
                Step::WaitForCancel => {
                    ctx.cancellation_token().cancelled().await;
                    TaskResult::Cancelled
                }
                Step::SpawnChild => {
                    let child = RecordingJob::new("child", ErrorPolicy::FailFast, &[Step::Succeed])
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

/// A job of steps under a policy that records every call of its hook.
struct RecordingJob {
    id: String,
    policy: ErrorPolicy,
    steps: Vec<Step>,
    calls: Calls,
    started: Option<mpsc::UnboundedSender<()>>,
    child_calls: Calls,
    group: Option<&'static str>,
    panics: bool,
}

impl RecordingJob {
    fn new(id: &str, policy: ErrorPolicy, steps: &[Step]) -> Self {
        Self {
            id: id.to_string(),
            policy,
            steps: steps.to_vec(),
            calls: Calls::default(),
            started: None,
            child_calls: Calls::default(),
            group: None,
            panics: false,
        }
    }

    fn recording_into(mut self, calls: Calls) -> Self {
        self.calls = calls;
        self
    }

    fn reporting_starts(mut self, started: mpsc::UnboundedSender<()>) -> Self {
        self.started = Some(started);
        self
    }

    fn in_group(mut self, group: &'static str) -> Self {
        self.group = Some(group);
        self
    }

    fn panicking(mut self) -> Self {
        self.panics = true;
        self
    }
}

impl Job for RecordingJob {
    fn id(&self) -> JobId {
        JobId::new(&self.id)
    }

    fn name(&self) -> &str {
        "RecordingJob"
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
                    started: self.started.clone(),
                    child_calls: Arc::clone(&self.child_calls),
                }) as Box<dyn Task>
            })
            .collect()
    }

    fn on_complete(&self, result: &JobResult, status: JobStatus) {
        self.calls.lock().unwrap().push((
            status,
            result.succeeded_tasks.len(),
            result.failed_tasks.len(),
            result.cancelled_tasks.len(),
        ));
        if self.panics {
            panic!("a completion hook that panics");
        }
    }
}

// =============================================================================
// Helpers
// =============================================================================

struct Running {
    submitter: JobSubmitter,
    shutdown: CancellationToken,
    run: tokio::task::JoinHandle<()>,
}

fn start(config: ExecutorConfig) -> Running {
    let (executor, submitter) = JobExecutor::new(config);
    let shutdown = CancellationToken::new();
    let run = tokio::spawn(executor.run(shutdown.clone()));
    Running {
        submitter,
        shutdown,
        run,
    }
}

impl Running {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = tokio::time::timeout(WAIT, self.run).await;
    }
}

async fn wait(handle: &mut JobHandle) {
    tokio::time::timeout(WAIT, handle.wait())
        .await
        .expect("the job ends");
}

fn calls_of(calls: &Calls) -> Vec<(JobStatus, usize, usize, usize)> {
    calls.lock().unwrap().clone()
}

/// Runs `job` to its end and returns its hook's calls as its handle reports
/// the end, then again after the executor has had more turns.
async fn hook_calls(job: RecordingJob) -> (JobStatus, Vec<(JobStatus, usize, usize, usize)>) {
    let calls = Arc::clone(&job.calls);
    let running = start(ExecutorConfig::default());
    let mut handle = running.submitter.submit(job);
    wait(&mut handle).await;
    let at_end = calls_of(&calls);

    // More turns of the loop: a second submission and its completion.
    let mut other = running.submitter.submit(RecordingJob::new(
        "other",
        ErrorPolicy::FailFast,
        &[Step::Succeed],
    ));
    wait(&mut other).await;
    running.stop().await;
    assert_eq!(calls_of(&calls), at_end, "called once, never again");
    (handle.status(), at_end)
}

// =============================================================================
// Every policy
// =============================================================================

#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn fail_fast_hook_hears_success_once() {
    let job = RecordingJob::new(
        "ff-ok",
        ErrorPolicy::FailFast,
        &[Step::Succeed, Step::Succeed],
    );
    let (status, calls) = hook_calls(job).await;
    assert_eq!(status, JobStatus::Succeeded);
    assert_eq!(calls, vec![(JobStatus::Succeeded, 2, 0, 0)]);
}

#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn fail_fast_hook_hears_the_failure_once() {
    let job = RecordingJob::new(
        "ff-fail",
        ErrorPolicy::FailFast,
        &[Step::Succeed, Step::Fail, Step::Succeed],
    );
    let (status, calls) = hook_calls(job).await;
    assert_eq!(status, JobStatus::Failed);
    assert_eq!(calls, vec![(JobStatus::Failed, 1, 1, 0)]);
}

#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn continue_on_error_hook_hears_the_status_once() {
    let job = RecordingJob::new(
        "coe",
        ErrorPolicy::ContinueOnError,
        &[Step::Succeed, Step::Succeed],
    );
    let (status, calls) = hook_calls(job).await;
    assert_eq!(status, JobStatus::Succeeded);
    assert_eq!(calls, vec![(JobStatus::Succeeded, 2, 0, 0)]);
}

/// The policy's promise: every task is attempted despite a failure, and
/// the job then fails. A failure used to stop the sequence and leave the
/// job running for good, so its hook never ran.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn continue_on_error_runs_every_task_and_the_hook_hears_the_failure() {
    let job = RecordingJob::new(
        "coe-fail",
        ErrorPolicy::ContinueOnError,
        &[Step::Fail, Step::Succeed, Step::Fail, Step::Succeed],
    );
    let (status, calls) = hook_calls(job).await;
    assert_eq!(status, JobStatus::Failed);
    assert_eq!(calls, vec![(JobStatus::Failed, 2, 2, 0)]);
}

#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn partial_success_hook_hears_success_above_the_threshold() {
    let job = RecordingJob::new(
        "ps-ok",
        ErrorPolicy::partial_success(0.5),
        &[Step::Fail, Step::Succeed, Step::Succeed],
    );
    let (status, calls) = hook_calls(job).await;
    assert_eq!(status, JobStatus::Succeeded);
    assert_eq!(calls, vec![(JobStatus::Succeeded, 2, 1, 0)]);
}

#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn partial_success_hook_hears_failure_below_the_threshold() {
    let job = RecordingJob::new(
        "ps-fail",
        ErrorPolicy::partial_success(0.5),
        &[Step::Fail, Step::Fail, Step::Succeed],
    );
    let (status, calls) = hook_calls(job).await;
    assert_eq!(status, JobStatus::Failed);
    assert_eq!(calls, vec![(JobStatus::Failed, 1, 2, 0)]);
}

#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_job_with_no_task_is_told_it_succeeded() {
    let job = RecordingJob::new("empty", ErrorPolicy::ContinueOnError, &[]);
    let (status, calls) = hook_calls(job).await;
    assert_eq!(status, JobStatus::Succeeded);
    assert_eq!(calls, vec![(JobStatus::Succeeded, 0, 0, 0)]);
}

// =============================================================================
// Cancelled jobs
// =============================================================================

/// The FUSE timeout's path: a running job killed through its handle.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_killed_job_is_told_it_was_cancelled_once() {
    let (tx, mut started) = mpsc::unbounded_channel();
    let job = RecordingJob::new(
        "killed",
        ErrorPolicy::FailFast,
        &[Step::WaitForCancel, Step::Succeed],
    )
    .reporting_starts(tx);
    let calls = Arc::clone(&job.calls);
    let running = start(ExecutorConfig::default());
    let mut handle = running.submitter.submit(job);
    tokio::time::timeout(WAIT, started.recv()).await.unwrap();

    handle.kill();
    wait(&mut handle).await;
    assert_eq!(handle.status(), JobStatus::Cancelled);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Cancelled, 0, 0, 1)]);

    running.stop().await;
    assert_eq!(calls_of(&calls).len(), 1, "shutdown does not call it again");
}

/// #407: a killed job that never ran a task is still told it was cancelled.
/// The gate opens before the loop's first turn, so the job is admitted on
/// submission and the tail reads the kill before any task is dispatched.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_job_killed_before_admission_is_told_it_was_cancelled() {
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(true);
    let running = start(ExecutorConfig::default().with_admission_gate(gate_rx));
    let (tx, mut started) = mpsc::unbounded_channel();
    let job =
        RecordingJob::new("held", ErrorPolicy::FailFast, &[Step::Succeed]).reporting_starts(tx);
    let calls = Arc::clone(&job.calls);
    let mut handle = running.submitter.submit(job);

    handle.kill();
    gate_tx.send_replace(false);
    wait(&mut handle).await;
    assert_eq!(handle.status(), JobStatus::Cancelled);
    assert!(started.try_recv().is_err(), "its task never ran");
    assert_eq!(calls_of(&calls), vec![(JobStatus::Cancelled, 0, 0, 0)]);

    running.stop().await;
    assert_eq!(calls_of(&calls).len(), 1);
}

/// A job running when the executor shuts down is told it was cancelled.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_job_running_at_shutdown_is_told_it_was_cancelled() {
    let (tx, mut started) = mpsc::unbounded_channel();
    let job = RecordingJob::new("at-shutdown", ErrorPolicy::FailFast, &[Step::WaitForCancel])
        .reporting_starts(tx);
    let calls = Arc::clone(&job.calls);
    let running = start(ExecutorConfig::default());
    let handle = running.submitter.submit(job);
    tokio::time::timeout(WAIT, started.recv()).await.unwrap();

    running.stop().await;
    assert_eq!(handle.status(), JobStatus::Cancelled);
    let calls = calls_of(&calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, JobStatus::Cancelled);
}

/// A job still waiting for admission at shutdown never started and has no
/// final status: its hook is not called.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_job_never_admitted_before_shutdown_is_not_told() {
    let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
    let running = start(ExecutorConfig::default().with_admission_gate(gate_rx));
    let job = RecordingJob::new("never", ErrorPolicy::FailFast, &[Step::Succeed]);
    let calls = Arc::clone(&job.calls);
    let handle = running.submitter.submit(job);
    tokio::time::sleep(Duration::from_millis(50)).await;

    running.stop().await;
    assert_eq!(handle.status(), JobStatus::Pending);
    assert!(calls_of(&calls).is_empty());
}

// =============================================================================
// Children, panics and ordering
// =============================================================================

/// A child job spawned by a task is a job like any other: told once.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_child_job_is_told_its_status_too() {
    let parent = RecordingJob::new("parent", ErrorPolicy::FailFast, &[Step::SpawnChild]);
    let child_calls = Arc::clone(&parent.child_calls);
    let (status, calls) = hook_calls(parent).await;
    assert_eq!(status, JobStatus::Succeeded);
    assert_eq!(calls, vec![(JobStatus::Succeeded, 1, 0, 0)]);
    assert_eq!(
        calls_of(&child_calls),
        vec![(JobStatus::Succeeded, 1, 0, 0)]
    );
}

/// A job whose only task waits for a pool permit is not done: it is told
/// its status once the task has run, not at admission.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_one_task_job_waiting_for_a_permit_is_told_after_its_task_ran() {
    let config = ExecutorConfig {
        resource_pools: ResourcePoolConfig {
            network: 1,
            disk_io: 1,
            cpu: 1,
        },
        ..ExecutorConfig::default()
    };
    let running = start(config);
    let (tx, mut started) = mpsc::unbounded_channel();
    let blocker = RecordingJob::new("blocker", ErrorPolicy::FailFast, &[Step::WaitForCancel])
        .reporting_starts(tx);
    let mut blocker = running.submitter.submit(blocker);
    tokio::time::timeout(WAIT, started.recv()).await.unwrap();

    let (tx, mut waiting_started) = mpsc::unbounded_channel();
    let waiting =
        RecordingJob::new("waiting", ErrorPolicy::FailFast, &[Step::Succeed]).reporting_starts(tx);
    let calls = Arc::clone(&waiting.calls);
    let mut waiting = running.submitter.submit(waiting);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        calls_of(&calls).is_empty(),
        "not told while its task waits for the CPU permit"
    );
    assert!(!waiting.status().is_terminal());

    blocker.kill();
    wait(&mut blocker).await;
    wait(&mut waiting).await;
    assert!(waiting_started.try_recv().is_ok(), "its task ran");
    assert_eq!(waiting.status(), JobStatus::Succeeded);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Succeeded, 1, 0, 0)]);

    running.stop().await;
}

/// A hook that panics ends neither the executor nor its job: the job keeps
/// its status and the lane keeps running jobs.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_panicking_hook_leaves_the_executor_running() {
    let running = start(ExecutorConfig::default());
    let job = RecordingJob::new("panics", ErrorPolicy::FailFast, &[Step::Succeed]).panicking();
    let calls = Arc::clone(&job.calls);
    let mut handle = running.submitter.submit(job);
    wait(&mut handle).await;
    assert_eq!(handle.status(), JobStatus::Succeeded);
    assert_eq!(calls_of(&calls).len(), 1);

    let mut next = running.submitter.submit(RecordingJob::new(
        "after",
        ErrorPolicy::FailFast,
        &[Step::Succeed],
    ));
    wait(&mut next).await;
    assert_eq!(next.status(), JobStatus::Succeeded);
    running.stop().await;
}

/// The hook of a job in a concurrency group runs before the group's permit
/// goes to the next job, and before the handle reports the end: a waiter
/// woken by the status finds the hook's work done.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn the_hook_has_run_when_the_handle_reports_the_end() {
    const GROUP: &str = "one-at-a-time";
    let config = ExecutorConfig {
        job_concurrency_limits: JobConcurrencyLimits::empty().with_group(GROUP, 1),
        ..ExecutorConfig::default()
    };
    let running = start(config);
    for i in 0..20 {
        let job =
            RecordingJob::new(&format!("ordered-{i}"), ErrorPolicy::FailFast, &[]).in_group(GROUP);
        let calls = Arc::clone(&job.calls);
        let mut handle = running.submitter.submit(job);
        wait(&mut handle).await;
        assert_eq!(calls_of(&calls).len(), 1, "job {i}");
    }
    running.stop().await;
}
