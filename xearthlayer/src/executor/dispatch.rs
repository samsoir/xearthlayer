//! Task dispatching.
//!
//! This module handles dispatching tasks from the queue to execution,
//! respecting resource pool limits and job state.

use super::active_job::TaskCompletion;
use super::context::TaskContext;
use super::core::JobExecutor;
use super::job::JobId;
use super::resource_pool::ResourcePermit;
use super::task::{Task, TaskError, TaskResult};
use super::telemetry::TelemetryEvent;
use super::traits::ExecutorError;
use futures::FutureExt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, error};

impl JobExecutor {
    /// Dispatches pending tasks for execution.
    ///
    /// This method:
    /// 1. Checks resource availability for each queued task
    /// 2. Verifies job is still active and not paused
    /// 3. Spawns task execution with proper context
    /// 4. Respects max concurrent task limits
    pub(crate) async fn dispatch_tasks(&mut self) {
        if self.dispatched_count >= self.config.max_concurrent_tasks {
            return;
        }

        loop {
            let Some(dispatchable) = self.find_dispatchable_task().await else {
                return;
            };

            let Some(ctx) = self.prepare_task_context(&dispatchable).await else {
                continue;
            };

            self.spawn_task(dispatchable, ctx).await;

            if self.dispatched_count >= self.config.max_concurrent_tasks {
                break;
            }
        }
    }

    /// Finds a task that can be dispatched (has available resources).
    ///
    /// The acquired resource permit is stored in the returned `DispatchableTask`
    /// and moved into the spawned future, ensuring exactly one permit per task.
    async fn find_dispatchable_task(&self) -> Option<DispatchableTask> {
        let mut queue = self.task_queue.lock().await;
        let mut temp_queue = Vec::new();
        let mut found = None;

        while let Some(queued) = queue.pop() {
            if let Some(permit) = self.resource_pools.try_acquire(queued.resource_type) {
                found = Some(DispatchableTask {
                    task: queued.task,
                    job_id: queued.job_id,
                    resource_type: queued.resource_type,
                    permit,
                });
                break;
            }
            temp_queue.push(queued);
        }

        for task in temp_queue {
            queue.push(task);
        }

        found
    }

    /// Prepares the task context, checking job state.
    /// Returns None if the job is cancelled or has failed.
    async fn prepare_task_context(&self, task: &DispatchableTask) -> Option<TaskContext> {
        let jobs = self.active_jobs.lock().await;
        let job = jobs.get(&task.job_id)?;

        if job.should_stop() {
            // We can't re-queue here because we don't own the task anymore
            // The caller will handle this by continuing the loop
            debug!(job_id = %task.job_id, "Job cancelled or failed, skipping dispatch");
            return None;
        }

        let mut ctx = TaskContext::with_child_sender(
            task.job_id.clone(),
            job.cancellation.clone(),
            job.child_job_tx.clone(),
            Arc::clone(&job.task_outputs),
        )
        .with_executor_shutdown(self.shutting_down.clone())
        .with_resource_pools(Arc::clone(&self.resource_pools));

        if let Some(ref metrics) = self.metrics_client {
            ctx = ctx.with_metrics(metrics.clone());
        }

        Some(ctx)
    }

    /// Spawns a task for execution.
    ///
    /// The resource permit from `DispatchableTask` is moved into the spawned
    /// future and held via RAII until the task completes. This ensures exactly
    /// one permit acquisition per dispatched task (no double acquisition).
    async fn spawn_task(&mut self, task: DispatchableTask, ctx: TaskContext) {
        // Update job state
        {
            let mut jobs = self.active_jobs.lock().await;
            if let Some(job) = jobs.get_mut(&task.job_id) {
                job.tasks_in_flight += 1;
                if job.queued_tasks > 0 {
                    job.queued_tasks -= 1;
                }
            }
        }

        self.dispatched_count += 1;
        let task_name = task.task.name().to_string();

        debug!(
            job_id = %task.job_id,
            task_name = %task_name,
            resource_type = ?task.resource_type,
            "Task started"
        );

        self.telemetry.emit(TelemetryEvent::TaskStarted {
            job_id: task.job_id.clone(),
            task_name: task_name.clone(),
            resource_type: task.resource_type,
        });

        let completion_tx = self.completion_tx.clone();
        let work_notify = Arc::clone(&self.work_notify);
        let job_id = task.job_id;
        let task_box = task.task;
        // Move the already-acquired permit into the future (RAII release on drop)
        let _permit = task.permit;

        tokio::spawn(async move {
            let start = Instant::now();

            let mut ctx = ctx;
            let result = run_task(task_box.as_ref(), &mut ctx, &job_id, &task_name).await;

            // Permit is dropped here when the future completes
            drop(_permit);

            let _ = completion_tx.send(TaskCompletion {
                job_id,
                task_name,
                result,
                duration: start.elapsed(),
            });

            work_notify.notify_one();
        });
    }
}

/// Runs `task` to its result, a panic included (#540).
///
/// A panic at any poll of the task's future is caught, logged at error with
/// the job and the task, and becomes the task's failure, `task panicked:`
/// and the panic's message, so the executor counts the task back in and the
/// job goes through its error policy and completes like any other failure.
/// Uncaught, the panic unwound past the task's completion report: the job
/// never completed, kept its concurrency group permit for the session and
/// was never told or published its status. A task that does not panic
/// returns its own result unchanged.
async fn run_task(
    task: &dyn Task,
    ctx: &mut TaskContext,
    job_id: &JobId,
    task_name: &str,
) -> TaskResult {
    match AssertUnwindSafe(task.execute(ctx)).catch_unwind().await {
        Ok(result) => result,
        Err(payload) => {
            let panic = crate::panic::panic_message(payload.as_ref());
            error!(
                job_id = %job_id,
                task_name = %task_name,
                panic = %panic,
                "Task panicked"
            );
            let err = ExecutorError::TaskPanicked(panic);
            TaskResult::Failed(TaskError::new(err.to_string()).with_source(err))
        }
    }
}

/// A task that is ready to be dispatched.
///
/// Carries the already-acquired resource permit so that `spawn_task()`
/// doesn't need to acquire a second one (fixing the double permit bug).
struct DispatchableTask {
    task: Box<dyn super::task::Task>,
    job_id: super::job::JobId,
    resource_type: super::resource_pool::ResourceType,
    /// The resource permit acquired during `find_dispatchable_task()`.
    permit: ResourcePermit,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::resource_pool::ResourceType;
    use std::future::Future;
    use std::pin::Pin;
    use tokio_util::sync::CancellationToken;

    /// A task that answers `Success`, or panics with a `&str` or a `String`.
    enum Behaviour {
        Succeed,
        PanicStr,
        PanicString,
        PanicAfterYield,
    }

    struct Probe(Behaviour);

    impl Task for Probe {
        fn name(&self) -> &str {
            "Probe"
        }

        fn resource_type(&self) -> ResourceType {
            ResourceType::CPU
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a mut TaskContext,
        ) -> Pin<Box<dyn Future<Output = TaskResult> + Send + 'a>> {
            Box::pin(async move {
                match self.0 {
                    Behaviour::Succeed => TaskResult::Success,
                    Behaviour::PanicStr => panic!("probe panicked"),
                    Behaviour::PanicString => panic!("probe panicked with {}", 42),
                    Behaviour::PanicAfterYield => {
                        tokio::task::yield_now().await;
                        panic!("probe panicked late");
                    }
                }
            })
        }
    }

    async fn run(behaviour: Behaviour) -> TaskResult {
        let job_id = JobId::new("job");
        let mut ctx = TaskContext::new(job_id.clone(), CancellationToken::new());
        run_task(&Probe(behaviour), &mut ctx, &job_id, "Probe").await
    }

    fn failure_message(result: TaskResult) -> String {
        match result {
            TaskResult::Failed(err) => {
                assert!(!err.is_transient(), "a panic is not retried");
                err.message().to_string()
            }
            other => panic!("expected a failure, got {:?}", other.kind()),
        }
    }

    #[tokio::test]
    async fn a_task_that_does_not_panic_keeps_its_result() {
        assert!(matches!(run(Behaviour::Succeed).await, TaskResult::Success));
    }

    #[tokio::test]
    async fn a_panic_becomes_the_tasks_failure_with_its_message() {
        assert_eq!(
            failure_message(run(Behaviour::PanicStr).await),
            "task panicked: probe panicked"
        );
        assert_eq!(
            failure_message(run(Behaviour::PanicString).await),
            "task panicked: probe panicked with 42"
        );
    }

    #[tokio::test]
    async fn a_panic_on_a_later_poll_is_caught_too() {
        assert_eq!(
            failure_message(run(Behaviour::PanicAfterYield).await),
            "task panicked: probe panicked late"
        );
    }

    #[tokio::test]
    async fn the_failure_names_its_cause() {
        let TaskResult::Failed(err) = run(Behaviour::PanicStr).await else {
            panic!("expected a failure");
        };
        let source = std::error::Error::source(&err).expect("a source");
        assert!(matches!(
            source.downcast_ref::<ExecutorError>(),
            Some(ExecutorError::TaskPanicked(message)) if message == "probe panicked"
        ));
    }
}
