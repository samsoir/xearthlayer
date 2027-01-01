//! Active job state management.
//!
//! This module contains [`ActiveJob`] - the internal state for a job that
//! is currently being executed by the executor.

use bytes::Bytes;

use super::context::{SharedTaskOutputs, SpawnedChildJob};
use super::handle::{JobStatus, Signal};
use super::job::{Job, JobId, JobResult, OUTPUT_KEY_MISSING_IMAGERY};
use super::policy::{ErrorPolicy, Priority};
use super::submitter::SubmittedJob;
use super::task::{Task, TaskResult};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit};
use tokio_util::sync::CancellationToken;

// =============================================================================
// Active Job State
// =============================================================================

/// State of an actively executing job.
///
/// This tracks all runtime state for a job being processed by the executor,
/// including task progress, child jobs, and error handling state.
pub(crate) struct ActiveJob {
    /// The job being executed.
    pub job: Box<dyn Job>,

    /// Job priority (stored for potential priority boosting).
    pub priority: Priority,

    /// Channel to update job status.
    pub status_tx: watch::Sender<JobStatus>,

    /// Channel to receive signals.
    pub signal_rx: mpsc::Receiver<Signal>,

    /// Current job status.
    pub status: JobStatus,

    /// When the job started executing.
    pub started_at: Instant,

    /// Cancellation token for this job's tasks.
    pub cancellation: CancellationToken,

    /// Channel for child jobs spawned by tasks.
    pub child_job_tx: mpsc::UnboundedSender<SpawnedChildJob>,

    /// Receiver for child jobs (polled by executor).
    pub child_job_rx: mpsc::UnboundedReceiver<SpawnedChildJob>,

    /// Tasks waiting to be enqueued (from create_tasks).
    pub pending_tasks: Vec<Box<dyn Task>>,

    /// Number of tasks currently executing.
    pub tasks_in_flight: usize,

    /// Number of tasks queued but not yet dispatched.
    /// This prevents the race condition where job completion check sees
    /// both pending_tasks empty and tasks_in_flight == 0 before a
    /// sequential task is picked up from the queue.
    pub queued_tasks: usize,

    /// Names of tasks that succeeded.
    pub succeeded_tasks: Vec<String>,

    /// Names of tasks that failed.
    pub failed_tasks: Vec<String>,

    /// Names of tasks that were cancelled.
    pub cancelled_tasks: Vec<String>,

    /// Outputs from completed tasks (shared with task contexts).
    pub task_outputs: SharedTaskOutputs,

    /// Child jobs that have been spawned.
    pub child_job_ids: Vec<JobId>,

    /// Child jobs that succeeded.
    pub succeeded_children: Vec<JobId>,

    /// Child jobs that failed.
    pub failed_children: Vec<JobId>,

    /// Parent job ID if this is a child job.
    pub parent_job_id: Option<JobId>,

    /// Result holder shared with the JobHandle for returning job output.
    pub result_holder: std::sync::Arc<tokio::sync::Mutex<Option<JobResult>>>,

    /// Concurrency group permit (RAII - auto-releases when job completes).
    /// Jobs with a concurrency group hold this permit for their entire duration,
    /// limiting how many jobs in that group can run simultaneously.
    #[allow(dead_code)]
    pub concurrency_permit: Option<OwnedSemaphorePermit>,
}

impl ActiveJob {
    /// Creates a new active job from a submitted job.
    pub fn new(submitted: SubmittedJob) -> Self {
        let (child_job_tx, child_job_rx) = mpsc::unbounded_channel();
        let cancellation = submitted.cancellation;
        let result_holder = submitted.result_holder;

        Self {
            job: submitted.job,
            priority: submitted.priority,
            status_tx: submitted.status_tx,
            signal_rx: submitted.signal_rx,
            status: JobStatus::Pending,
            started_at: Instant::now(),
            cancellation,
            child_job_tx,
            child_job_rx,
            pending_tasks: Vec::new(),
            tasks_in_flight: 0,
            queued_tasks: 0,
            succeeded_tasks: Vec::new(),
            failed_tasks: Vec::new(),
            cancelled_tasks: Vec::new(),
            task_outputs: Arc::new(std::sync::RwLock::new(HashMap::new())),
            child_job_ids: Vec::new(),
            succeeded_children: Vec::new(),
            failed_children: Vec::new(),
            parent_job_id: None,
            result_holder,
            concurrency_permit: None,
        }
    }

    /// Creates a new active job with a parent relationship.
    pub fn with_parent(submitted: SubmittedJob, parent_id: JobId) -> Self {
        let mut job = Self::new(submitted);
        job.parent_job_id = Some(parent_id);
        job
    }

    /// Updates the job status and notifies waiters.
    pub fn update_status(&mut self, status: JobStatus) {
        self.status = status;
        let _ = self.status_tx.send(status);
    }

    /// Returns true if the job should stop processing new tasks.
    pub fn should_stop(&self) -> bool {
        matches!(self.status, JobStatus::Cancelled | JobStatus::Failed)
    }

    /// Returns true if the job has pending work (tasks or children).
    pub fn has_pending_work(&self) -> bool {
        !self.pending_tasks.is_empty()
            || self.tasks_in_flight > 0
            || self.queued_tasks > 0
            || !self.child_job_ids.is_empty()
    }

    /// Returns true if all child jobs have completed.
    pub fn all_children_complete(&self) -> bool {
        self.child_job_ids.is_empty()
    }

    /// Builds the job result from current state.
    pub fn build_result(&self) -> JobResult {
        // Extract DDS data from task outputs if available
        // This is used by BuildAndCacheDdsTask to return data directly
        let (output_data, output_missing_imagery) = {
            let outputs = self.task_outputs.read().unwrap();
            let build = outputs.get("BuildAndCacheDds");
            (
                // `.cloned()` on a Bytes is a refcount bump; on the Vec
                // this used to be it copied the whole 10.66 MiB tile (#237).
                build
                    .and_then(|output| output.get::<Bytes>("dds_data"))
                    .cloned(),
                build
                    .and_then(|output| output.get::<bool>(OUTPUT_KEY_MISSING_IMAGERY))
                    .copied()
                    .unwrap_or(false),
            )
        };

        JobResult {
            succeeded_tasks: self.succeeded_tasks.clone(),
            failed_tasks: self.failed_tasks.clone(),
            cancelled_tasks: self.cancelled_tasks.clone(),
            succeeded_children: self.succeeded_children.clone(),
            failed_children: self.failed_children.clone(),
            cancelled_children: Vec::new(), // Not tracked separately
            duration: self.started_at.elapsed(),
            output_data,
            output_missing_imagery,
        }
    }

    /// Tells the job its final status through its completion hook (#533).
    ///
    /// Called once per job, by whichever path ends it (`complete_job` or the
    /// executor's shutdown), before the status is published to its handle.
    /// A panic in the hook is caught and logged: the hook runs on the
    /// executor's loop, and one job's hook must not end the lane.
    pub fn tell_completion(&self, result: &JobResult, status: JobStatus) {
        let hook = std::panic::AssertUnwindSafe(|| self.job.on_complete(result, status));
        if let Err(payload) = std::panic::catch_unwind(hook) {
            tracing::error!(
                job_id = %self.job.id(),
                job_name = %self.job.name(),
                status = %status,
                panic = %crate::panic::panic_message(payload.as_ref()),
                "Job completion hook panicked"
            );
        }
    }

    /// Applies the error policy after a task failed: ends the job when the
    /// policy says so (its status set, its token cancelled), and returns
    /// whether the job's next task is to be enqueued, which is while the job
    /// has not ended. So `ContinueOnError` and `PartialSuccess` attempt every
    /// task as they promise; a failure used to stop the sequence and leave
    /// the job running for good, its completion hook never called (#533).
    pub fn apply_error_policy(&mut self) -> bool {
        if let Some(status) = self.check_error_policy() {
            self.update_status(status);
            self.cancellation.cancel();
        }
        !self.status.is_terminal()
    }

    /// Checks if the error policy requires early termination.
    ///
    /// Returns `Some(JobStatus::Failed)` if the job should fail early,
    /// `None` if execution should continue.
    pub fn check_error_policy(&self) -> Option<JobStatus> {
        match self.job.error_policy() {
            ErrorPolicy::FailFast => {
                if !self.failed_tasks.is_empty() || !self.failed_children.is_empty() {
                    Some(JobStatus::Failed)
                } else {
                    None
                }
            }
            ErrorPolicy::ContinueOnError => None, // Never fail early
            ErrorPolicy::PartialSuccess { threshold } => {
                let total = self.succeeded_tasks.len() + self.failed_tasks.len();
                if total > 0 {
                    let success_ratio = self.succeeded_tasks.len() as f64 / total as f64;
                    if success_ratio < threshold && self.pending_tasks.is_empty() {
                        Some(JobStatus::Failed)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        }
    }

    /// Computes the final job status based on results and error policy.
    pub fn compute_final_status(&self) -> JobStatus {
        let result = self.build_result();
        match self.job.error_policy() {
            ErrorPolicy::PartialSuccess { threshold } => {
                let total = result.succeeded_tasks.len() + result.failed_tasks.len();
                if total == 0 {
                    JobStatus::Succeeded
                } else {
                    let success_ratio = result.succeeded_tasks.len() as f64 / total as f64;
                    if success_ratio >= threshold {
                        JobStatus::Succeeded
                    } else {
                        JobStatus::Failed
                    }
                }
            }
            _ => {
                if result.failed_tasks.is_empty() && result.failed_children.is_empty() {
                    JobStatus::Succeeded
                } else {
                    JobStatus::Failed
                }
            }
        }
    }
}

// =============================================================================
// Task Completion
// =============================================================================

/// Result of a completed task execution.
///
/// This is sent from the task execution future back to the executor
/// when a task finishes (success, failure, or cancellation).
pub(crate) struct TaskCompletion {
    /// ID of the job this task belongs to.
    pub job_id: JobId,

    /// Name of the completed task.
    pub task_name: String,

    /// The task's result.
    pub result: TaskResult,

    /// How long the task took to execute.
    pub duration: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A job under `policy` whose completion hook counts its calls into
    /// `hook_calls`, and panics after counting when `hook_panics`.
    struct TestJob {
        policy: ErrorPolicy,
        hook_calls: Arc<std::sync::atomic::AtomicUsize>,
        hook_panics: bool,
    }

    impl Job for TestJob {
        fn id(&self) -> JobId {
            JobId::new("test-job")
        }
        fn name(&self) -> &str {
            "TestJob"
        }
        fn error_policy(&self) -> ErrorPolicy {
            self.policy.clone()
        }
        fn create_tasks(&self) -> Vec<Box<dyn Task>> {
            vec![]
        }
        fn on_complete(&self, _result: &JobResult, _status: JobStatus) {
            self.hook_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.hook_panics {
                panic!("a completion hook that panics");
            }
        }
    }

    /// A task that is never run: it fills `pending_tasks`.
    struct IdleTask;

    impl Task for IdleTask {
        fn name(&self) -> &str {
            "IdleTask"
        }
        fn resource_type(&self) -> super::super::ResourceType {
            super::super::ResourceType::CPU
        }
        fn execute<'a>(
            &'a self,
            _ctx: &'a mut super::super::TaskContext,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = TaskResult> + Send + 'a>> {
            Box::pin(async { TaskResult::Success })
        }
    }

    // Helper to create a mock SubmittedJob for testing
    fn create_test_submitted_job() -> SubmittedJob {
        submitted_job(TestJob {
            policy: ErrorPolicy::FailFast,
            hook_calls: Arc::default(),
            hook_panics: false,
        })
    }

    /// An active job under `policy` with `succeeded` and `failed` task
    /// results recorded.
    fn job_under(policy: ErrorPolicy, succeeded: usize, failed: usize) -> ActiveJob {
        let mut job = ActiveJob::new(submitted_job(TestJob {
            policy,
            hook_calls: Arc::default(),
            hook_panics: false,
        }));
        job.succeeded_tasks = (0..succeeded).map(|i| format!("ok-{i}")).collect();
        job.failed_tasks = (0..failed).map(|i| format!("failed-{i}")).collect();
        job
    }

    fn submitted_job(job: TestJob) -> SubmittedJob {
        let (status_tx, _status_rx) = watch::channel(JobStatus::Pending);
        let (_signal_tx, signal_rx) = mpsc::channel(16);
        let result_holder = Arc::new(tokio::sync::Mutex::new(None));

        SubmittedJob {
            job: Box::new(job),
            job_id: JobId::new("test-job"),
            name: "TestJob".to_string(),
            priority: Priority::PREFETCH,
            status_tx,
            signal_rx,
            result_holder,
            cancellation: CancellationToken::new(),
        }
    }

    #[test]
    fn test_active_job_new() {
        let submitted = create_test_submitted_job();
        let active = ActiveJob::new(submitted);

        assert_eq!(active.status, JobStatus::Pending);
        assert!(active.pending_tasks.is_empty());
        assert_eq!(active.tasks_in_flight, 0);
        assert!(active.parent_job_id.is_none());
    }

    #[test]
    fn test_active_job_with_parent() {
        let submitted = create_test_submitted_job();
        let parent_id = JobId::new("parent-job");
        let active = ActiveJob::with_parent(submitted, parent_id.clone());

        assert_eq!(active.parent_job_id, Some(parent_id));
    }

    #[test]
    fn test_active_job_status_updates() {
        let submitted = create_test_submitted_job();
        let mut active = ActiveJob::new(submitted);

        assert!(!active.should_stop());

        active.update_status(JobStatus::Running);
        assert!(!active.should_stop());

        active.update_status(JobStatus::Cancelled);
        assert!(active.should_stop());

        active.update_status(JobStatus::Failed);
        assert!(active.should_stop());
    }

    #[test]
    fn test_active_job_has_pending_work() {
        let submitted = create_test_submitted_job();
        let mut active = ActiveJob::new(submitted);

        // No work initially
        assert!(!active.has_pending_work());

        // Tasks in flight
        active.tasks_in_flight = 1;
        assert!(active.has_pending_work());
        active.tasks_in_flight = 0;

        // Queued tasks
        active.queued_tasks = 1;
        assert!(active.has_pending_work());
        active.queued_tasks = 0;

        // Child jobs
        active.child_job_ids.push(JobId::new("child"));
        assert!(active.has_pending_work());
    }

    #[test]
    fn test_active_job_build_result() {
        let submitted = create_test_submitted_job();
        let mut active = ActiveJob::new(submitted);

        active.succeeded_tasks.push("task1".to_string());
        active.failed_tasks.push("task2".to_string());

        let result = active.build_result();
        assert_eq!(result.succeeded_tasks, vec!["task1"]);
        assert_eq!(result.failed_tasks, vec!["task2"]);
    }

    /// The tile build's output says whether its tile lacks imagery the
    /// provider has (#523); the result carries it beside the tile.
    #[test]
    fn the_result_says_whether_the_tile_lacks_imagery() {
        for missing in [false, true] {
            let active = ActiveJob::new(create_test_submitted_job());
            let mut output = super::super::task::TaskOutput::new();
            output.set("dds_data", Bytes::from_static(b"DDS "));
            output.set(OUTPUT_KEY_MISSING_IMAGERY, missing);
            active
                .task_outputs
                .write()
                .unwrap()
                .insert("BuildAndCacheDds".to_string(), output);

            let result = active.build_result();

            assert!(result.output_data.is_some());
            assert_eq!(result.output_missing_imagery, missing);
        }
    }

    #[test]
    fn a_result_without_a_tile_lacks_no_imagery() {
        let active = ActiveJob::new(create_test_submitted_job());

        assert!(!active.build_result().output_missing_imagery);
    }

    /// FailFast ends the job at its first failure: the job is Failed, its
    /// token cancelled, and its next task is not enqueued. With no failure
    /// it succeeds.
    #[test]
    fn fail_fast_ends_the_job_at_its_first_failure() {
        let mut job = job_under(ErrorPolicy::FailFast, 1, 1);

        assert!(!job.apply_error_policy(), "no next task");
        assert_eq!(job.status, JobStatus::Failed);
        assert!(job.cancellation.is_cancelled());

        let clean = job_under(ErrorPolicy::FailFast, 2, 0);
        assert_eq!(clean.check_error_policy(), None);
        assert_eq!(clean.compute_final_status(), JobStatus::Succeeded);
    }

    /// ContinueOnError never ends a job early: after a failure the next task
    /// is enqueued and the job stays running, and at the end a job with a
    /// failure fails and one without succeeds.
    #[test]
    fn continue_on_error_never_ends_a_job_early_and_fails_it_at_the_end() {
        let mut job = job_under(ErrorPolicy::ContinueOnError, 1, 1);

        assert!(job.apply_error_policy(), "the next task is enqueued");
        assert!(!job.status.is_terminal());
        assert!(!job.cancellation.is_cancelled());
        assert_eq!(job.compute_final_status(), JobStatus::Failed);

        let clean = job_under(ErrorPolicy::ContinueOnError, 2, 0);
        assert_eq!(clean.compute_final_status(), JobStatus::Succeeded);
    }

    /// PartialSuccess decides by its threshold, at the end and early: a job
    /// at or above it succeeds, one below it fails, and it is never ended
    /// early while tasks are still pending.
    #[test]
    fn partial_success_decides_by_its_threshold() {
        let policy = ErrorPolicy::partial_success(0.5);

        let above = job_under(policy.clone(), 2, 1);
        assert_eq!(above.compute_final_status(), JobStatus::Succeeded);
        assert_eq!(above.check_error_policy(), None);

        let mut below = job_under(policy.clone(), 1, 2);
        assert_eq!(below.compute_final_status(), JobStatus::Failed);
        below.pending_tasks.push(Box::new(IdleTask));
        assert_eq!(below.check_error_policy(), None, "tasks still pending");
        assert!(below.apply_error_policy(), "the next task is enqueued");

        below.pending_tasks.clear();
        assert_eq!(below.check_error_policy(), Some(JobStatus::Failed));
        assert!(!below.apply_error_policy(), "nothing left to run");
        assert_eq!(below.status, JobStatus::Failed);
    }

    /// A job with no task, so no result, succeeds under every policy.
    #[test]
    fn a_job_with_no_task_succeeds_under_every_policy() {
        for policy in [
            ErrorPolicy::FailFast,
            ErrorPolicy::ContinueOnError,
            ErrorPolicy::partial_success(0.5),
        ] {
            let job = job_under(policy.clone(), 0, 0);
            assert_eq!(job.check_error_policy(), None, "{policy:?}");
            assert_eq!(
                job.compute_final_status(),
                JobStatus::Succeeded,
                "{policy:?}"
            );
        }
    }

    /// A completion hook that panics is caught: telling the job returns, and
    /// the hook ran once.
    #[test]
    fn a_panicking_completion_hook_is_caught() {
        let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let job = ActiveJob::new(submitted_job(TestJob {
            policy: ErrorPolicy::FailFast,
            hook_calls: Arc::clone(&hook_calls),
            hook_panics: true,
        }));

        job.tell_completion(&job.build_result(), JobStatus::Succeeded);

        assert_eq!(hook_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }
}
