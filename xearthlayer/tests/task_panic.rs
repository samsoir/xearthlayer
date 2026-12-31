//! A panicking task fails its job (#540).
//!
//! The executor runs each task in a spawned future and counts it back in
//! when its result arrives. A panic used to unwind past that report: the
//! job's task never came back, so the job never completed, kept its
//! concurrency group permit for the session, was never told its status and
//! never published one. These tests run real jobs through a real executor
//! and wait for events only: on the old code they time out.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use xearthlayer::executor::{
    ErrorPolicy, ExecutorConfig, Job, JobConcurrencyLimits, JobExecutor, JobHandle, JobId,
    JobResult, JobStatus, JobSubmitter, ResourceType, Task, TaskContext, TaskResult,
    TaskResultKind, TelemetryEvent, TelemetrySink,
};

/// Long, because it is only spent when a test fails: a job stranded by a
/// panic never ends, and a loaded machine must not fail a correct run.
const WAIT: Duration = Duration::from_secs(30);

const GROUP: &str = "one-at-a-time";

// =============================================================================
// Test doubles
// =============================================================================

/// What a step task does.
#[derive(Clone, Copy, Debug)]
enum Step {
    Succeed,
    /// Panics on its first poll, with a `&str` payload.
    Panic,
    /// Yields once, then panics with a `String` payload: the panic comes
    /// from a later poll of the task's future, not the first.
    PanicAfterYield,
}

struct StepTask {
    name: String,
    step: Step,
    started: mpsc::UnboundedSender<String>,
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
        _ctx: &'a mut TaskContext,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = TaskResult> + Send + 'a>> {
        Box::pin(async move {
            let _ = self.started.send(self.name.clone());
            match self.step {
                Step::Succeed => TaskResult::Success,
                Step::Panic => panic!("a task that panics"),
                Step::PanicAfterYield => {
                    tokio::task::yield_now().await;
                    panic!("a task that panics after {} yield", 1);
                }
            }
        })
    }
}

/// Each hook call: the status it was given and the result's task counts
/// (succeeded, failed, cancelled).
type Calls = Arc<Mutex<Vec<(JobStatus, usize, usize, usize)>>>;

/// A job of steps under a policy, in [`GROUP`], recording its hook's calls
/// and reporting each task's start.
struct StepJob {
    id: String,
    policy: ErrorPolicy,
    steps: Vec<Step>,
    calls: Calls,
    started: mpsc::UnboundedSender<String>,
}

impl StepJob {
    fn new(
        id: &str,
        policy: ErrorPolicy,
        steps: &[Step],
    ) -> (Self, Calls, mpsc::UnboundedReceiver<String>) {
        let calls = Calls::default();
        let (started, started_rx) = mpsc::unbounded_channel();
        let job = Self {
            id: id.to_string(),
            policy,
            steps: steps.to_vec(),
            calls: Arc::clone(&calls),
            started,
        };
        (job, calls, started_rx)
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
        Some(GROUP)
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
    }
}

/// Keeps every task completion the executor reports.
#[derive(Default)]
struct Completions(Mutex<Vec<(String, TaskResultKind, Duration)>>);

impl TelemetrySink for Completions {
    fn emit(&self, event: TelemetryEvent) {
        if let TelemetryEvent::TaskCompleted {
            task_name,
            result,
            duration,
            ..
        } = event
        {
            self.0.lock().unwrap().push((task_name, result, duration));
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
    completions: Arc<Completions>,
}

/// An executor whose group [`GROUP`] admits one job at a time, so a job
/// that kept its permit would hold every later job of the group.
fn start() -> Running {
    let config = ExecutorConfig {
        job_concurrency_limits: JobConcurrencyLimits::empty().with_group(GROUP, 1),
        ..ExecutorConfig::default()
    };
    let completions = Arc::new(Completions::default());
    let sink: Arc<dyn TelemetrySink> = completions.clone();
    let (executor, submitter) = JobExecutor::with_telemetry(config, sink);
    let shutdown = CancellationToken::new();
    let run = tokio::spawn(executor.run(shutdown.clone()));
    Running {
        submitter,
        shutdown,
        run,
        completions,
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

fn started_tasks(started: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
    let mut names = Vec::new();
    while let Ok(name) = started.try_recv() {
        names.push(name);
    }
    names
}

/// Runs a job of the group after the one under test: it is admitted only
/// once the group's one permit has been released.
async fn next_job_of_the_group_runs(running: &Running) {
    let (job, calls, _started) = StepJob::new("next", ErrorPolicy::FailFast, &[Step::Succeed]);
    let mut handle = running.submitter.submit(job);
    wait(&mut handle).await;
    assert_eq!(handle.status(), JobStatus::Succeeded);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Succeeded, 1, 0, 0)]);
}

// =============================================================================
// Tests
// =============================================================================

/// Under FailFast, the panic is the job's failure: the job completes Failed,
/// its later task never runs, its hook hears it once, and the group's permit
/// goes to the next job.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_panicking_task_fails_its_fail_fast_job_and_frees_its_group() {
    let running = start();
    let (job, calls, mut started) = StepJob::new(
        "panics",
        ErrorPolicy::FailFast,
        &[Step::Panic, Step::Succeed],
    );
    let mut handle = running.submitter.submit(job);
    wait(&mut handle).await;

    assert_eq!(handle.status(), JobStatus::Failed);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Failed, 0, 1, 0)]);
    assert_eq!(started_tasks(&mut started), vec!["step-0".to_string()]);

    next_job_of_the_group_runs(&running).await;
    assert_eq!(calls_of(&calls).len(), 1, "told once, never again");
    running.stop().await;
}

/// A panic from a later poll of the task's future, not its first, is
/// caught the same way.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_task_panicking_after_a_yield_fails_its_job() {
    let running = start();
    let (job, calls, _started) = StepJob::new(
        "panics-late",
        ErrorPolicy::FailFast,
        &[Step::PanicAfterYield],
    );
    let mut handle = running.submitter.submit(job);
    wait(&mut handle).await;

    assert_eq!(handle.status(), JobStatus::Failed);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Failed, 0, 1, 0)]);
    next_job_of_the_group_runs(&running).await;
    running.stop().await;
}

/// Under ContinueOnError the panic is one failed task among others: the
/// job's next task still runs, and the job ends Failed.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn continue_on_error_runs_the_task_after_a_panic() {
    let running = start();
    let (job, calls, mut started) = StepJob::new(
        "continues",
        ErrorPolicy::ContinueOnError,
        &[Step::Panic, Step::Succeed],
    );
    let mut handle = running.submitter.submit(job);
    wait(&mut handle).await;

    assert_eq!(handle.status(), JobStatus::Failed);
    assert_eq!(calls_of(&calls), vec![(JobStatus::Failed, 1, 1, 0)]);
    assert_eq!(
        started_tasks(&mut started),
        vec!["step-0".to_string(), "step-1".to_string()]
    );
    next_job_of_the_group_runs(&running).await;
    running.stop().await;
}

/// The panicking task is reported as any task is: one completion, a
/// failure, with its duration.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_panicking_task_is_reported_as_a_failed_task() {
    let running = start();
    let (job, _calls, _started) = StepJob::new(
        "reported",
        ErrorPolicy::ContinueOnError,
        &[Step::Panic, Step::Succeed],
    );
    let mut handle = running.submitter.submit(job);
    wait(&mut handle).await;

    let completions = running.completions.0.lock().unwrap().clone();
    let kinds: Vec<(String, TaskResultKind)> = completions
        .iter()
        .map(|(name, kind, _)| (name.clone(), *kind))
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("step-0".to_string(), TaskResultKind::Failed),
            ("step-1".to_string(), TaskResultKind::Success),
        ]
    );
    running.stop().await;
}
