# Job Executor Framework Design

## Status

**Complete** - All phases implemented:
- ✅ Phase 1: Core Framework (executor, job/task traits, resource pools)
- ✅ Phase 2: DDS Integration (DdsGenerateJob, tasks)
- ✅ Phase 3: Tile prefetch via the factory pattern (the `TilePrefetchJob` child-job design was removed in #296; see Admission Gate and Lanes)
- ✅ Phase 4: Daemon Architecture (XEarthLayerRuntime, DdsClient, channel-based communication)

## Problem Statement

The pipeline this framework replaced (see [Async Pipeline Architecture](archive/async-pipeline-architecture.md)) was tightly coupled to DDS generation workflows. While it works well for its purpose, it has limitations:

1. **Opinionated structure** - Pipeline stages are DDS-specific (download, assemble, encode)
2. **Limited composability** - Cannot easily express "prefetch a tile" as a collection of DDS jobs
3. **No job-level tracking** - Cannot track progress of aggregate operations (e.g., "tile 80% complete")
4. **Rigid error handling** - Error policies are baked into the pipeline, not declarative per-job

As we implement tile-based prefetching, we need to express hierarchical work:
- A tile prefetch job spawns many DDS generation jobs
- Each DDS job has multiple tasks (download, assemble, encode)
- The tile job completes when enough child DDS jobs succeed

(Tile prefetch jobs were later removed, #296: prefetch plans single tiles.)

This requires a generalized job execution framework.

## Goals

1. **Generic execution** - Framework knows nothing about DDS, tiles, or imagery
2. **Trait-based extensibility** - New job/task types implement traits
3. **Hierarchical composition** - Jobs contain tasks; tasks can spawn child jobs
4. **Declarative policies** - Error handling, retries, completion criteria defined per-job
5. **Efficient execution** - Respect concurrency limits, support cancellation
6. **Observable** - Progress tracking, logging, metrics

## Non-Goals

- Distributed execution (single-process only)
- Persistence/recovery (jobs are in-memory)
- Scheduling/cron (jobs are submitted, not scheduled)

## Design Decisions

### Build vs Buy

**Decision**: Build our own job executor backed by Tokio primitives.

**Alternatives Considered**:

| Crate | Why Not |
|-------|---------|
| [Apalis](https://crates.io/crates/apalis) | Requires external storage (Redis, Postgres, SQLite). Our jobs are transient, in-memory. |
| [Fang](https://crates.io/crates/fang) | PostgreSQL-backed, designed for persistent job queues. |
| [task-exec-queue](https://crates.io/crates/task-exec-queue) | Simple queue without resource pools, priority, or hierarchical jobs. |

**Rationale**:

1. **In-process, transient workloads** - We don't need persistence; jobs are short-lived (seconds to minutes)
2. **Custom resource pools** - Existing crates don't support declaring "this task needs network" vs "this task needs CPU"
3. **X-Plane coalescing** - Domain-specific requirement: same DDS path → share work, not duplicate
4. **Hierarchical composition** - Jobs spawning child jobs is uncommon in job queue crates
5. **Implementation cost** - Estimated ~500-800 lines of focused code on Tokio foundation

### Tokio Primitives Used

| Primitive | Purpose |
|-----------|---------|
| `Semaphore` | Resource pool capacity limits |
| `mpsc::channel` | Task/job queues with backpressure |
| `CancellationToken` | Signal propagation (stop/kill) |
| `spawn_blocking` | CPU-bound work (encode, assemble) |
| `watch::channel` | Job status broadcast to handles |
| `select!` | Multi-source event loop |

## Design

### Core Concepts

| Concept | Description |
|---------|-------------|
| **Job** | A named unit of work with tasks, error policy, and completion criteria |
| **Task** | A single async operation that may spawn child jobs |
| **JobExecutor** | Runs jobs respecting admission, priorities and resource limits |
| **JobHandle** | Reference to a submitted job for status/cancellation |
| **TaskContext** | Execution context passed to tasks for spawning children and accessing resources |
| **ResourcePool** | Semaphore-backed capacity limit for a resource type (network, disk, CPU) |

### Resource Pools

Tasks declare which resource type they require. The scheduler only dispatches tasks when their required resource pool has capacity. This replaces job-level concurrency limits with task-level resource awareness.

```rust
/// Resource types that tasks can require.
#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
pub enum ResourceType {
    /// Network I/O (HTTP connections).
    /// Default capacity: `clamp(ceil(cpu * 1.5), 8, 64)` (`MIN_NETWORK_CAPACITY`, `MAX_NETWORK_CAPACITY`)
    Network,

    /// Disk I/O (file read/write).
    /// Default capacity: `DEFAULT_DISK_IO_CAPACITY` (64), flat; the storage profile was removed in v0.4.7
    DiskIO,

    /// CPU-bound work (encoding, assembly).
    /// Default capacity: max(num_cpus * 1.25, num_cpus + 2)
    CPU,
}

/// Pool of permits for a resource type.
pub struct ResourcePool {
    resource_type: ResourceType,
    semaphore: Arc<Semaphore>,
    capacity: usize,
}

impl ResourcePool {
    pub fn new(resource_type: ResourceType, capacity: usize) -> Self {
        Self {
            resource_type,
            semaphore: Arc::new(Semaphore::new(capacity)),
            capacity,
        }
    }

    /// Acquire a permit, waiting if none available.
    pub async fn acquire(&self) -> OwnedSemaphorePermit {
        self.semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore closed")
    }

    /// Try to acquire a permit without waiting.
    pub fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        self.semaphore.clone().try_acquire_owned().ok()
    }

    pub fn available(&self) -> usize {
        self.semaphore.available_permits()
    }
}

/// Collection of all resource pools.
pub struct ResourcePools {
    pools: HashMap<ResourceType, ResourcePool>,
}

impl ResourcePools {
    pub fn new(config: &ResourcePoolConfig) -> Self {
        let mut pools = HashMap::new();
        pools.insert(ResourceType::Network, ResourcePool::new(ResourceType::Network, config.network));
        pools.insert(ResourceType::DiskIO, ResourcePool::new(ResourceType::DiskIO, config.disk_io));
        pools.insert(ResourceType::CPU, ResourcePool::new(ResourceType::CPU, config.cpu));
        Self { pools }
    }

    pub fn get(&self, resource_type: ResourceType) -> &ResourcePool {
        self.pools.get(&resource_type).expect("pool exists")
    }
}

/// Configuration for resource pool capacities.
pub struct ResourcePoolConfig {
    pub network: usize,  // Default: clamp(ceil(cpu * 1.5), 8, 64)
    pub disk_io: usize,  // Default: 64
    pub cpu: usize,      // Default: max(ceil(cpus * 1.25), cpus + 2)
}

impl Default for ResourcePoolConfig {
    fn default() -> Self {
        let cpus = num_cpus::get();
        Self {
            network: (cpus * 16).min(256),
            disk_io: 64,  // DEFAULT_DISK_IO_CAPACITY
            cpu: cpus + 2,
        }
    }
}
```

**Design Rationale**:

- Tasks from different jobs can run concurrently if they use different resource pools
- A CPU-bound encode task doesn't block network downloads
- Prevents resource exhaustion: can't spawn 1000 HTTP requests while encoding is starved
- One permit per task, taken by the executor before dispatch and held until the task ends: no task holds one limiter while it waits for another, which is how separate limiters for sequential stages deadlocked. (The FUSE layer's own disk reads still go through `StorageConcurrencyLimiter`.)

**Borrowed CPU permits (#450)**: `TaskContext::try_borrow_cpu(n)` takes up to
`n` idle permits from the lane's CPU pool with `try_acquire`. It never waits and
never takes more than the pool holds, so a busy lane lends nothing. Only the
demand lane's build task borrows (`DEMAND_BUILD_HELPERS` = 4, through
`with_build_helpers`; the prefetch lane's factory lends none), and only when the
encoder `uses_build_helpers`: every `DdsEncoder` (the trait's default is false).
The permits are borrowed before the scheduler decides the tile's unit, and both
routes use them: the CPU route's chunk-row build and the GPU route's canvas
assembly (`CanvasAssembly`, #475), which returns them once the canvas is
assembled, before the tile waits for an upload slot. A lent permit is a
real permit, so the dashboard counts it as CPU in use, and the tokio blocking
pool, capped at one thread per CPU and disk permit plus headroom (#227), has a
thread for it. `join!` also waits for a helper closure that has not started yet,
so on a saturated blocking pool a finished tile can wait for a thread to run a
helper that then finds no row; the wait is bounded by the pool's headroom. A
helper drops its permit when it finds no chunk row left; releasing a lent permit
does not wake the dispatch loop, the owning task's completion does, milliseconds
later. Permits are lent only while idle at the moment of borrowing, so a lent
permit does not delay a task already queued, but a CPU task queued after the
loan, or one whose permit is borrowed in the moment between a task finishing and
the dispatcher handling it, may wait for a lent permit, at most until the
borrowing build ends. The executor's `shutdown_token` stops the build between
chunk rows.

### Relationship Model

```
┌─────────────────────────────────────────────────────────────────────┐
│                       Cardinality Model                              │
├─────────────────────────────────────────────────────────────────────┤
│                                                                     │
│   Job ─────── 1:n ───────► Task ─────── 1:1 ───────► Child Job      │
│    │                         │                           │          │
│    │                         │                           │          │
│    │                         │ (optional)                │          │
│    │                         │                           │          │
│    │                         └── Task may or may not     │          │
│    │                             spawn a child job       │          │
│    │                                                     │          │
│    └── Job completion depends                            │          │
│        on all tasks completing                           │          │
│        (including waiting for                            │          │
│        any spawned children)             ┌───────────────┘          │
│                                          │                          │
│                                          ▼                          │
│                                   Child Job ──── 1:n ──► Child Task │
│                                          │                          │
│                                          └── Recursive: child tasks │
│                                              can spawn grandchildren│
│                                                                     │
└─────────────────────────────────────────────────────────────────────┘
```

### Trait Definitions

#### Job Trait

```rust
/// A unit of work composed of tasks with error handling and completion criteria.
pub trait Job: Send + Sync + 'static {
    /// Unique identifier for this job instance.
    fn id(&self) -> JobId;

    /// Human-readable name for logging/display.
    fn name(&self) -> &str;

    /// Error handling policy for this job.
    fn error_policy(&self) -> ErrorPolicy {
        ErrorPolicy::FailFast
    }

    /// Priority for this job's tasks. Default: PREFETCH (0).
    fn priority(&self) -> Priority {
        Priority::PREFETCH
    }

    /// Create the tasks for this job.
    /// Called when the job is admitted and starts.
    fn create_tasks(&self) -> Vec<Box<dyn Task>>;

    /// The completion hook: told the final status once the executor has
    /// decided it, exactly once, under every error policy. Must be cheap: it
    /// runs on the executor's loop. See "Job lifecycle".
    fn on_complete(&self, _result: &JobResult, _status: JobStatus) {}
}

/// Unique job identifier.
#[derive(Clone, Hash, Eq, PartialEq, Debug)]
pub struct JobId(pub String);

impl JobId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn random() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }
}
```

#### Task Trait

```rust
/// A single async operation within a job.
pub trait Task: Send + Sync + 'static {
    /// Human-readable name for logging/display.
    fn name(&self) -> &str;

    /// Resource type required by this task.
    /// Scheduler acquires a permit from this pool before executing.
    fn resource_type(&self) -> ResourceType;

    /// Retry policy for this task.
    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::None
    }

    /// Execute the task.
    ///
    /// # Arguments
    /// * `ctx` - Context for spawning child jobs and accessing resources
    ///
    /// # Returns
    /// * `TaskResult` indicating success, failure, or retry
    fn execute(
        &self,
        ctx: &mut TaskContext,
    ) -> impl Future<Output = TaskResult> + Send;
}

/// Result of task execution.
pub enum TaskResult {
    /// Task completed successfully.
    Success,

    /// Task completed successfully with output data.
    SuccessWithOutput(TaskOutput),

    /// Task failed with error.
    Failed(TaskError),

    /// Task requests retry (respects retry policy).
    Retry(TaskError),

    /// Task was cancelled.
    Cancelled,
}

/// Arbitrary output data from a task.
pub struct TaskOutput {
    data: HashMap<String, Box<dyn Any + Send + Sync>>,
}

impl TaskOutput {
    pub fn new() -> Self {
        Self { data: HashMap::new() }
    }

    pub fn set<T: Any + Send + Sync>(&mut self, key: &str, value: T) {
        self.data.insert(key.to_string(), Box::new(value));
    }

    pub fn get<T: Any + Send + Sync>(&self, key: &str) -> Option<&T> {
        self.data.get(key).and_then(|v| v.downcast_ref())
    }
}
```

#### TaskContext

```rust
/// Execution context provided to tasks.
pub struct TaskContext {
    /// Job ID of the parent job.
    job_id: JobId,

    /// Sender for spawning child jobs.
    child_job_sender: mpsc::Sender<Box<dyn Job>>,

    /// Handles to child jobs spawned by this task.
    child_handles: Vec<JobHandle>,

    /// Output from previous tasks in this job, keyed by task name.
    task_outputs: Arc<RwLock<HashMap<String, TaskOutput>>>,

    /// Shared resources (caches, indices, etc.).
    resources: Arc<Resources>,

    /// Cancellation token.
    cancel_token: CancellationToken,
}

impl TaskContext {
    /// Spawn a child job. Returns immediately; child executes asynchronously.
    ///
    /// The parent job will not complete until all spawned children complete.
    pub fn spawn_child_job(&mut self, job: impl Job) -> JobHandle {
        let handle = JobHandle::new(job.id());
        self.child_job_sender
            .send(Box::new(job))
            .expect("executor channel closed");
        self.child_handles.push(handle.clone());
        handle
    }

    /// Get a clone of an output from a previous task in this job.
    pub fn get_output<T: Any + Send + Sync + Clone>(&self, task_name: &str, key: &str) -> Option<T> {
        let outputs = self.task_outputs.read().ok()?;
        outputs.get(task_name)?.get::<T>(key).cloned()
    }

    /// Take an output of a previous task out of the job, so it is freed when
    /// the caller drops it rather than when the job ends (#444). Only a task
    /// that is never retried may take its input: a retry would find it gone.
    pub fn take_output<T: Any + Send + Sync>(&self, task_name: &str, key: &str) -> Option<T> {
        let mut outputs = self.task_outputs.write().ok()?;
        outputs.get_mut(task_name)?.take::<T>(key)
    }

    /// Access shared resources.
    pub fn resources(&self) -> &Resources {
        &self.resources
    }

    /// Check if cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    /// Get cancellation token for async operations.
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel_token.clone()
    }
}
```

The sketch above is the original design. As built (`executor/context.rs`), a `TaskContext` carries the job's id, its cancellation token (`cancellation_token()`, `is_cancelled()`), the executor's shutdown token (`shutdown_token()`, `is_shutting_down()`), the lane's pools (`try_borrow_cpu`), earlier tasks' outputs (`get_output`, `take_output`), the child-job sender (`spawn_child_job`) and the metrics client. There is no `Resources`: tasks hold their dependencies as fields (see Resource Injection Pattern).

### Policy Types

#### Error Policy

```rust
/// How a job handles task/child failures.
#[derive(Clone, Debug)]
pub enum ErrorPolicy {
    /// Stop job immediately on first failure.
    FailFast,

    /// Continue executing remaining tasks despite failures.
    ContinueOnError,

    /// Job succeeds if at least `threshold` fraction of work succeeds.
    /// Useful for prefetching where partial success is acceptable.
    PartialSuccess {
        /// Minimum success ratio (0.0 - 1.0).
        threshold: f64,
    },
}
```

The policy alone decides a job's status. A `Custom` variant that let the job
decide through `on_complete` had no user and was removed in #533, when
`on_complete` became a hook that hears the status and cannot change it.

`ContinueOnError` and `PartialSuccess` attempt every task: after a failure the
executor enqueues the job's next task unless the policy ended the job
(`ActiveJob::apply_error_policy`). Before #533 any failure stopped the sequence,
so a job of these policies whose failing task was not its last never reached a
final status. A `Retry` result counts as a failure and goes through the same
check.

#### Retry Policy

```rust
/// How a task handles transient failures.
#[derive(Clone, Debug)]
pub enum RetryPolicy {
    /// No retries.
    None,

    /// Fixed number of retries with constant delay.
    Fixed {
        max_attempts: u32,
        delay: Duration,
    },

    /// Exponential backoff.
    ExponentialBackoff {
        max_attempts: u32,
        initial_delay: Duration,
        max_delay: Duration,
        multiplier: f64,
    },
}

impl RetryPolicy {
    /// Convenience constructor for common case.
    pub fn exponential(max_attempts: u32) -> Self {
        Self::ExponentialBackoff {
            max_attempts,
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(30),
            multiplier: 2.0,
        }
    }
}
```

#### Priority

Tasks are queued by priority, then FIFO within the same priority level. Higher values execute first.

```rust
/// Task priority (higher = more important).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Priority(pub i32);

impl Priority {
    /// On-demand requests from X-Plane FUSE layer.
    /// These must be served immediately - X-Plane is waiting.
    pub const ON_DEMAND: Priority = Priority(100);

    /// Background prefetch work.
    /// Lower priority, runs when X-Plane is idle.
    pub const PREFETCH: Priority = Priority(0);

    /// Housekeeping tasks (cache cleanup, index rebuilding).
    /// Lowest priority, runs when nothing else needs resources.
    pub const HOUSEKEEPING: Priority = Priority(-50);
}

impl Default for Priority {
    fn default() -> Self {
        Self::PREFETCH
    }
}
```

**Queue Behavior**:

1. Tasks enter queue with their job's priority
2. Scheduler pulls highest priority task first
3. Within the same priority, tasks run in the order they were queued (a sequence number `PriorityQueue` assigns)
4. A task whose resource pool has no permit is passed over: the scheduler dispatches the next task, in priority order, whose pool has one, and the tasks it passed over keep their places. A download waiting for a network permit never holds back an encode

**Design Rationale**:

- On-demand requests naturally preempt prefetch work without explicit signalling
- X-Plane's FUSE requests (Priority 100) always get served before prefetch (Priority 0)
- Prefetch tasks still make progress during quiet periods
- Housekeeping (cache eviction) runs in gaps when system is truly idle

### JobExecutor

```rust
/// Executes jobs respecting admission, resource pools, and policies.
pub struct JobExecutor {
    /// Channel for receiving new jobs (including child jobs).
    job_receiver: mpsc::Receiver<Box<dyn Job>>,

    /// Sender for submitting jobs.
    job_sender: mpsc::Sender<Box<dyn Job>>,

    /// Priority queue of ready tasks (ordered by priority, then FIFO).
    task_queue: PriorityQueue<QueuedTask>,

    /// Jobs waiting for admission (a concurrency group permit, the
    /// admission gate, the admission rate), highest priority first.
    waiting_for_permit: BinaryHeap<WaitingJob>,

    /// Jobs currently executing.
    running: HashMap<JobId, RunningJob>,

    /// Resource pools (network, disk, CPU).
    resource_pools: Arc<ResourcePools>,

    /// Shared resources for all jobs.
    resources: Arc<Resources>,

    /// Telemetry sink for emitting events.
    telemetry: Arc<dyn TelemetrySink>,
}

/// A task queued for execution with its priority.
struct QueuedTask {
    task: Box<dyn Task>,
    job_id: JobId,
    priority: Priority,
    enqueued_at: Instant,  // For FIFO ordering within same priority
}

impl JobExecutor {
    /// Create a new executor with the given configuration.
    pub fn new(
        pool_config: ResourcePoolConfig,
        resources: Resources,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Self;

    /// Submit a job for execution. Returns handle for status/cancellation.
    pub fn submit(&self, job: impl Job) -> JobHandle {
        let handle = JobHandle::new(job.id());
        self.job_sender.send(Box::new(job)).expect("executor running");
        handle
    }

    /// Run the executor (blocks until shutdown).
    pub async fn run(&mut self, shutdown: CancellationToken) -> Result<()> {
        loop {
            tokio::select! {
                // Receive new jobs (submitted or child jobs)
                Some(job) = self.job_receiver.recv() => {
                    self.enqueue_job(job);
                }

                // Dispatch ready tasks to available resource pools
                _ = self.dispatch_tasks() => {}

                // Check for completed tasks
                _ = self.poll_task_completion() => {}

                // Shutdown requested
                _ = shutdown.cancelled() => {
                    self.cancel_all_jobs().await;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Dispatch tasks from queue when their resource pool has capacity.
    async fn dispatch_tasks(&mut self) {
        // Iterate queue in priority order (highest first, then FIFO)
        while let Some(queued) = self.task_queue.peek() {
            let pool = self.resource_pools.get(queued.task.resource_type());

            // Try to acquire permit without blocking
            if let Some(permit) = pool.try_acquire() {
                let queued = self.task_queue.pop().unwrap();
                self.spawn_task(queued, permit).await;
            } else {
                // No capacity for highest-priority task; wait for completion
                break;
            }
        }
    }

    /// Spawn a task with its acquired resource permit.
    async fn spawn_task(&self, queued: QueuedTask, permit: OwnedSemaphorePermit) {
        let job_id = queued.job_id.clone();
        let task_name = queued.task.name().to_string();

        self.telemetry.emit(TelemetryEvent::TaskStarted {
            job_id: job_id.clone(),
            task_name: task_name.clone(),
        });

        let start = Instant::now();

        // Spawn task execution
        tokio::spawn(async move {
            let result = queued.task.execute(&mut ctx).await;
            drop(permit);  // Release resource permit
            // ... handle result, notify job ...
        });
    }
}
```

The sketch above is the original design. As built (`executor/core.rs` `run`),
each turn of the loop starts with `begin_turn` (marks the activity, catches up
with an admission rate or gate change, `catch_up_admission`, and gives the
instant a token is due), waits in a biased `select!` on shutdown, a submission
(`on_submission`: catch up, then `handle_job_submission`), a task completion
(`handle_task_completion`), `work_notify` (`dispatch_tasks`), a gate or rate
change and the token timer, then runs the tail, `end_turn`: `process_signals`,
`collect_child_jobs`, `dispatch_tasks`, `complete_finished_jobs`,
`update_pending_work_count`. `end_turn` is the one statement of that order; the
step harness calls it too.

The tail reads the kills before it dispatches, but the `work_notify` arm
dispatches before any tail: a job killed while held for admission and admitted
by the catch-up at the top of a turn has its first task dispatched by that
turn's `work_notify` arm before its kill is read. The task's context is
already cancelled (the kill cancels the job's token at once, #407), so a task
that reads its token ends at once; one that never reads it would run. This is
open (#554).

Dispatch is two steps (`executor/dispatch.rs`). `next_dispatch` is the
decision: the first queued task, in priority order, whose resource pool has a
permit (`find_dispatchable_task`, `try_acquire`, never waiting), with its
`TaskContext`, counted as dispatched (`mark_dispatched`: one more task of its
job in flight, one fewer queued, `TaskStarted` emitted); a task of a job that
is cancelled or has failed is discarded on the way; `None` when nothing can run
now. It returns a `Dispatched` (the task, its job, its context and its
permit). `Dispatched::run` runs the task to its `TaskCompletion`, a panic
included (`run_task`), releasing the permit as it ends. `dispatch_tasks` is the
only caller in production: it takes `next_dispatch` up to
`max_concurrent_tasks` and hands each `Dispatched` to the `start` it is given.
In `run` that is `task_spawner`, which spawns `Dispatched::run`, sends the
completion on `completion_tx` and wakes the loop through `work_notify`.

Admission decisions read the executor's admission clock (`JobExecutor::now`),
tokio's `Instant::now` in production, once per decision; tests set their own
with `with_clock` (test builds only), which also starts the admission bucket
again at the clock's time.

#### The step harness

The executor's rules are tested without its loop running
(`executor/harness_tests.rs`). The `Harness` holds a `JobExecutor` and its
`JobSubmitter` on a `TestClock` the test moves (`advance`). A test drives a
turn as `run` does, with nothing running alongside: it gives the turn's event
(one of the arms below, or `begin_turn` for the top of the turn), then calls
`tail`, which is `end_turn`, the function `run` calls. So the steps run in the
loop's order because there is one statement of it.

- `submit` sends a job and takes it from `job_receiver` with `try_recv` into
  `on_submission`, as the select arm does; `submit_undecided_change` calls
  `handle_job_submission` with no catch-up, a decision taken before a change
  was seen.
- `notified` is the `work_notify` arm when a notification is pending (one poll
  of `notified()`): `dispatch_tasks`.
- `tail` is `end_turn`. Where `run` spawns a dispatched task, the harness keeps
  it in `started`, in order; `started()` takes the next one. A task the loop
  has dispatched and the test not yet run is a running task.
- `finish` runs a `Dispatched` in one poll (`now_or_never`, so a task that
  would wait fails the test rather than hanging it) and hands its completion to
  `handle_task_completion`, the completion arm; `run_ready` runs a tail, then
  each task dispatched, each completion followed by a tail, until nothing is
  dispatched.

So a test states the executor's state (jobs submitted, tasks dispatched and
not finished, the clock), takes one step and asserts the outcome: admission,
the rate's tokens, concurrency group permits, task order and error policies,
kills, shutdown, child jobs and the completion hook. The tests that run the
real loop on a runtime (`tests/executor_integration.rs`,
`tests/job_completion_hook.rs`, `tests/task_panic.rs`) are system tests behind
the `system-tests` feature (`make test-system`, run by release CI); see
`docs/dev/design-principles.md` "Testing Strategy".

### JobHandle

```rust
/// Handle to a submitted job for status queries and signalling.
#[derive(Clone)]
pub struct JobHandle {
    job_id: JobId,
    status: watch::Receiver<JobStatus>,
    signal_sender: mpsc::Sender<Signal>,
    cancellation: CancellationToken,
}

impl JobHandle {
    /// Get current job status.
    pub fn status(&self) -> JobStatus {
        *self.status.borrow()
    }

    /// Wait for job completion.
    pub async fn wait(&mut self) -> JobResult {
        loop {
            if self.status().is_terminal() {
                break;
            }
            self.status.changed().await.ok();
        }
        // Return full result...
    }

    /// Get the job ID.
    pub fn id(&self) -> &JobId {
        &self.job_id
    }

    // --- Signalling API ---

    /// Immediate cancellation: cancels the job's token at once (#407), then
    /// sends `Signal::Kill`, which sets the status on the executor's next turn.
    pub fn kill(&self) {
        self.cancellation.cancel();
        let _ = self.signal_sender.try_send(Signal::Kill);
    }
}

/// Job execution status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobStatus {
    /// Submitted and not yet started (waiting for admission).
    Pending,

    /// Currently executing.
    Running,

    /// Completed successfully.
    Succeeded,

    /// Completed with failures.
    Failed,

    /// Cancelled before completion.
    Cancelled,
}

impl JobStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}
```

### Signalling

A job is controlled through its `JobHandle` by one signal, `Kill`. `pause`,
`resume` and a graceful `stop` (with the `Paused` and `Stopped` states) were
designed for a prefetcher that paused itself during X-Plane's bursts, never had
a production caller, and were removed in #442: prefetch is held back by the
prefetch lane's admission gate instead, and shutdown cancels.

```rust
/// Signal that can be sent to a running job.
#[derive(Clone, Copy, Debug)]
pub enum Signal {
    /// Immediate cancellation: cancel all in-flight tasks via CancellationToken.
    /// Status changes to `Cancelled`.
    Kill,
}
```

### Cancellation versus shutdown

A job's cancellation token is cancelled by three things: a `Kill` signal (the
daemon sends one when a FUSE request times out), an error policy, and
`JobExecutor::shutdown`. Tasks see the same `is_cancelled()` for all three, but
one of them must behave differently: a tile whose encode finishes while its job
is being cancelled is worth keeping after a FUSE timeout (X-Plane will ask for
it again) and not during shutdown (#385).

`JobExecutor` owns a `shutting_down` token. `shutdown()` cancels it before it
cancels any job, and dispatch hands it to every task through
`TaskContext::with_executor_shutdown`; `TaskContext::is_shutting_down()` reads
it. A task that must tell the two apart reads `is_cancelled()` first and
`is_shutting_down()` second: shutdown is marked before any job is cancelled, so
a cancel seen without it is a kill or an error policy. Contexts built outside
dispatch (`TaskContext::new`, `with_child_sender`) get a token nobody cancels.

`BuildAndCacheDdsTask` uses it: after a successful encode of a whole tile
(`TileChunks::is_whole`, #541) it starts the memory and DDS disk writes unless
the executor is shutting down, then returns `Cancelled` if the job was
cancelled. A tile that is not whole is never written (#180).

A job's token is made at submission and shared with its `JobHandle`, so
`JobHandle::kill` cancels it directly: running tasks see the kill at once,
whatever the executor is doing, and a job killed before admission starts its
tasks with that token already cancelled (#407). Its first task can still be
dispatched: the `work_notify` arm dispatches before any tail reads the kill
(see the run loop above; open, #554). The `Kill` signal it also sends sets the job's status to `Cancelled`
when the executor next runs `process_signals`, which the cancelled tasks'
completions bring about.

### Job lifecycle

A job reaches a final status, and is told it through its completion hook
(`Job::on_complete(&self, &JobResult, JobStatus)`), on exactly one of these
paths (#533):

| Path | Status | Hook |
|------|--------|------|
| Its work is done: no task pending, queued or in flight, no child running (`complete_job`) | the error policy's decision | runs |
| An error policy ends it early (`FailFast` on a failure, `PartialSuccess` below its threshold once no task is pending), once no task of it is in flight | `Failed` | runs |
| Killed through its handle while running (the FUSE timeout) | `Cancelled` | runs |
| Killed before admission (#407): admitted, its task discarded at dispatch | `Cancelled` | runs |
| A child job, on either of the paths above | its own | runs |
| Running when the executor shuts down (`shutdown`) | `Cancelled` | runs |
| Still waiting for admission, or still in the submission channel, at shutdown | none (`Pending`) | does not run: it never started |
| A task of it panics (#540): the panic is that task's failure, so one of the paths above | as for any failed task | runs |

The hook runs once the status is decided and before it is published to the
job's handle, so a caller woken by `JobHandle::wait` finds the hook's work
done. `complete_job` takes the job out of `active_jobs` first, so no lock is
held while the hook runs; `shutdown` calls it for each job it cancels. The
hook runs on the executor's loop and must be cheap (a log line, a metric); a
panic in it is caught and logged (`ActiveJob::tell_completion`), and the job
keeps its status.

Before #533 the executor called `on_complete` only under the `Custom` policy,
which no job used, so `CacheGcJob`'s hook, which logs `GC completed` and
reports the bytes freed to `gc_evicted_mb`, never ran. The GC's figure is now
the job's `GcTally`, to which each batch adds the files it removes by their
length on disk; the cache's size before less its size after under-reported,
because tiles written while the GC runs grow it.

Two counts keep a job from completing before its work has run. A job's tasks
waiting in the task queue count in `queued_tasks` until dispatched, the first
task of a job and every task of a child job included: before #533 the first
was not counted, so a job whose only task waited for a pool permit had no
pending work and was completed, as succeeded, before the task ran.

A task that panics is counted back in like any other (#540). Dispatch runs
each task's future under `catch_unwind` (`dispatch.rs` `run_task`), so a panic
at any poll of it is logged at error (`Task panicked`, with the job and the
task) and becomes `TaskResult::Failed` with the message `task panicked:` and
the panic's own (`crate::panic::panic_message`), its source an
`ExecutorError::TaskPanicked`, not transient. The completion is sent as for
any failure: `tasks_in_flight` falls, the error policy decides (under
`FailFast` the job fails, under `ContinueOnError` its next task runs) and the
job completes, releasing its concurrency group permit. Before #540 the panic
unwound past the completion, so `tasks_in_flight` never fell and the job, its
`tile_generation` permit and its status were held until shutdown; a kill could
not free it, because a job ended early completes only once no task of it is
in flight. Dispatch is the only place a `Task`'s future is run outside tests.

### Telemetry

Jobs and tasks emit telemetry events via a sink abstraction. The executor doesn't know how events are consumed—this follows the "emit, don't present" pattern.

```rust
/// Events emitted during job/task execution.
#[derive(Clone, Debug)]
pub enum TelemetryEvent {
    // --- Job Events ---
    JobSubmitted {
        job_id: JobId,
        name: String,
        priority: Priority,
    },
    JobStarted {
        job_id: JobId,
    },
    JobCompleted {
        job_id: JobId,
        status: JobStatus,
        duration: Duration,
        tasks_succeeded: usize,
        tasks_failed: usize,
    },
    JobSignalled {
        job_id: JobId,
        signal: Signal,
    },

    // --- Task Events ---
    TaskStarted {
        job_id: JobId,
        task_name: String,
        resource_type: ResourceType,
    },
    TaskCompleted {
        job_id: JobId,
        task_name: String,
        result: TaskResultKind,
        duration: Duration,
    },
    TaskRetrying {
        job_id: JobId,
        task_name: String,
        attempt: u32,
        delay: Duration,
    },

    // --- Child Job Events ---
    ChildJobSpawned {
        parent_job_id: JobId,
        child_job_id: JobId,
        task_name: String,
    },

    // --- Resource Pool Events ---
    ResourcePoolExhausted {
        resource_type: ResourceType,
        waiting_tasks: usize,
    },
    ResourcePoolAvailable {
        resource_type: ResourceType,
        available_permits: usize,
    },

    // --- Queue Events ---
    TaskEnqueued {
        job_id: JobId,
        task_name: String,
        priority: Priority,
        queue_depth: usize,
    },
    TaskDequeued {
        job_id: JobId,
        task_name: String,
        wait_time: Duration,
    },
}

/// Simplified result kind for telemetry (no error details).
#[derive(Clone, Copy, Debug)]
pub enum TaskResultKind {
    Success,
    Failed,
    Cancelled,
}

/// Sink for telemetry events.
pub trait TelemetrySink: Send + Sync {
    fn emit(&self, event: TelemetryEvent);
}

/// No-op sink for when telemetry is disabled.
pub struct NullTelemetrySink;

impl TelemetrySink for NullTelemetrySink {
    fn emit(&self, _event: TelemetryEvent) {}
}
```

**Running job count (`jobs_active`)**: the executor also reports to the metrics
system, beside the telemetry sink. Every job that enters `active_jobs` sends
`MetricEvent::JobStarted` (`start_job_with_permit`, `start_child_job`) and
`MetricEvent::JobFinished` when it leaves (`complete_job`, or `shutdown`). The
metrics daemon counts the difference as `jobs_active`: jobs running in either
lane, not queued or held by the admission gate. The daemon's own
`JobCompleted` and `JobTimedOut` are per request and never move it, because a
request can time out while its job keeps running (#368).

**Telemetry Architecture**:

```
┌─────────────────────────────────────────────────────────────────────┐
│                     Telemetry Flow                                   │
├─────────────────────────────────────────────────────────────────────┤
│                                                                     │
│   Job/Task Execution                                                │
│        │                                                            │
│        │ emit(TelemetryEvent)                                       │
│        ▼                                                            │
│   ┌─────────────────┐                                               │
│   │ TelemetrySink   │ ◄── Trait (injected at startup)               │
│   └────────┬────────┘                                               │
│            │                                                        │
│            ▼                                                        │
│   ┌─────────────────┐     ┌─────────────────┐                       │
│   │   Aggregator    │────►│    Metrics      │                       │
│   │   (Optional)    │     │  (Prometheus)   │                       │
│   └────────┬────────┘     └─────────────────┘                       │
│            │                                                        │
│            ▼                                                        │
│   ┌─────────────────┐     ┌─────────────────┐                       │
│   │   Status UI     │     │   Log Output    │                       │
│   │   (TUI widget)  │     │   (tracing)     │                       │
│   └─────────────────┘     └─────────────────┘                       │
│                                                                     │
└─────────────────────────────────────────────────────────────────────┘
```

**Design Rationale**:

- Jobs/tasks are decoupled from presentation concerns
- Same events can feed multiple consumers (TUI, logging, Prometheus)
- `NullTelemetrySink` for tests and minimal overhead when disabled
- Events are structured for efficient aggregation (job_id, durations)

### Shared Resources

Not built. Tasks take their dependencies as fields, passed in by the job factory (`jobs/factory.rs` `DdsJobFactory`); see Resource Injection Pattern. The lanes share the caches through the executor's ports (`executor/traits.rs`).

### Admission Gate and Lanes

FUSE demand and prefetch run in separate lanes (#296). Each lane is its own
`ExecutorDaemon` and `JobExecutor` with its own coalescer, request channel, job
channel, resource pools, `tile_generation` concurrency group and HTTP
semaphore. They share only the memory cache, the DDS disk cache and the chunk
disk cache. Priorities still order work inside a lane, but they no longer
mediate between FUSE and prefetch, and there is no prefetch quota inside a shared
pool (`max_prefetch_fraction` and `prefetch_in_flight` were removed).

Each lane's HTTP semaphore holds `DEFAULT_MAX_CONCURRENT_HTTP` (1024) permits at
the `network.connections` level (#367, #353): all of them at `max`, 75% at
`high`, 50% at `medium` and 25% at `low` (`NetworkLevel::percent`, rounded up). The demand lane's arrives in
`ServiceConfig::chunk_download_config`, the prefetch lane's through
`LaneSizing::at_network_level`. The level scales only connections; the CPU,
network-task and disk pools bound work on this host, not load on the user's
router, and keep their sizes.

**Permits bound requests, not sockets (#353).** Both lanes share one imagery
client, and its pool (hyper-util's legacy client) answers a request by racing a
checkout of an idle connection against opening a new one. When the checkout
wins, the connect it had started goes on in a background task, to be pooled when
it completes, and no permit covers it. While connects are quick there are few,
but once a router answers new connections late they pile up: a flight at 256
permits per lane reached 26,790 sockets in SYN-SENT in four seconds, and the
router dropped the house off the internet. So the client's connector is wrapped
in `provider::connect_limit::ConnectLimitLayer`: every connect, foreground or
background, holds one of `max_connecting(level)` permits (`DEFAULT_MAX_CONNECTING`,
1024 at `max`, scaled by the level) until it is established or has failed, and
gives up after `DEFAULT_CONNECT_TIMEOUT_SECS` (5 s), its wait for a permit
included (the permit is taken inside the call, where reqwest's
`connect_timeout` reaches it, never in `poll_ready`). A client's sockets are
then at most its requests in flight, its idle pool and its connects opening.
`tests/connection_bound.rs` holds it to that against a loopback server that
accepts slowly behind a short queue, so the kernel drops SYNs as a struggling
router does: 3,300 to 3,400 sockets in SYN-SENT without the limit, the limit
with it. It counts sockets from `/proc/net/tcp`, which the kernel writes a page
at a time, so one read can count a socket that closed early in it and its
replacement that opened late in it (270 and 283 SYN-SENT on the CI runner at a
limit of 256, #514); a peak counts only the sockets two consecutive reads both
see in the same state (`tests/support/sockets.rs` `agreed`), which were all open
at one instant.

**Requests in flight, carried on few sockets (HTTP/2).** The imagery client
(`provider/multiplexed/`) learns each host's protocol from its first answer.
HTTP/1.1 hosts keep one socket per request under the connect limit above.
HTTP/2 hosts carry up to 100 requests per connection on at most
`ceil(both lanes' permits / 100)` connections per host. A new connection opens
when every live one, still opening or connected, already carries 100 requests,
so a burst of N requests opens ceil(N / 100) connections and never one per
request; a retired connection is replaced one at a time. The HTTP permits keep
bounding requests while sockets fall by about a hundred times (at `high`, 16
per host against 1,800 to 2,200 on HTTP/1.1 in real-provider runs). Failure
handling stays with the executor's retries; the client only retires connections
that keep failing and falls back to HTTP/1.1 for a host whose HTTP/2 path is
broken.

**A stalled demand chunk is hedged (#491).** A tile X-Plane waits for is
served as the magenta placeholder after `generation.timeout`, and each chunk
request may run for `request_timeout_secs`, both 10 s by default: one stalled
request in 256 used the tile's whole budget, and its retry began after the
placeholder. So the FUSE handler computes one deadline, `now +
generation_timeout`, waits on it (`timeout_at`) and passes it down
(`DdsClient::request_dds`, `JobRequest::deadline`, `DdsJobFactory::create_job`,
`DdsGenerateJob::with_deadline`, `DownloadChunksTask::with_deadline`). Each
attempt at a chunk of such a tile asks `hedge_delay(remaining)`
(`tasks/download_chunks.rs`): with `remaining` the time to the deadline when
the attempt starts, a request still running after `remaining / 3` gets a second
request beside it, if that leaves the hedge at least `MIN_HEDGE_WINDOW` (1 s)
before the deadline. The hedge waits for an HTTP permit like any request (a
hedge that skipped when permits were taken would almost never fire during a
scene load, when stalls cost most), the first usable answer wins and the other
is dropped, and only the winner reaches the chunk cache. The first request is
never cut short, so a chunk that is slow but arriving is kept, unlike a shorter
first attempt. A hedge is not a retry: `max_retries` still caps attempts (so at
most twice as many requests), `request_timeout_secs` still caps each request,
and a killed job drops both requests (#300). Prefetch, prewarm and manual
requests carry no deadline and never hedge; past the deadline nothing hedges.

**Admission.** One decision admits a job, new or waiting (`try_admit`, #475),
the gate aside: a job with no concurrency group, or naming a group that is not
configured (logged at debug, `Job names a concurrency group that is not
configured: no limit`), is admitted; a job of a configured group needs one of
its permits; a tile job needs a token from the admission rate too (below). A job
the decision refuses is held in `waiting_for_permit` (`hold`, logged at trace,
`Job held for admission`); each pass over the waiting jobs reads the clock once
and takes them in priority order, skipping a job it cannot admit and going on
with the next.

**Admission gate.** `ExecutorConfig::admission_gate` is an optional
`watch::Receiver<bool>`. While it reads `true`, the executor admits no queued
job: new submissions go to `waiting_for_permit` and stay there. A new job is
decided on the gate as the executor last saw it, so an opening no pass has run
for yet leaves it queued, and that pass takes the waiting jobs first. Jobs already
admitted run every one of their tasks, so no job is ever parked between download
and encode (which would hold chunk data in memory). When the gate clears, the
executor retries admission. The demand lane has no gate (`None`); the prefetch
lane is gated by demand. The executor sees only a boolean and knows nothing about
FUSE. The gate's sender must outlive the executor, because a sender dropped
while paused leaves the gate paused for good.

**Admission rate.** `ExecutorConfig::admission_rate` (#475) is an optional
`watch::Receiver<Option<f64>>`, tile jobs a second, set by a prefetch
governor's driver through `AdmissionControl` (`executor/admission_rate.rs`).
While it reads `Some`, a job of the tile-generation group
(`TILE_GENERATION_GROUP`, from `Job::concurrency_group()`) is admitted only
with a token from a `TokenBucket` refilled at that rate; other jobs (cache GC)
pass. The token is looked at before the group permit is taken and taken after
it, so a job held for a token takes no permit and a job held for its permit
spends no token. The bucket holds at most one second of the rate (at least one
token), starts with none when a rate is set from open, so a cut takes hold at
once, and treats a rate that is not a positive, finite number as open. Under a
rate a new tile job queues behind the tile jobs already waiting, so a token
that comes due goes to the oldest. The executor wakes on a rate change and at
the instant the next token is due (`admission_token_due`, from
`TokenBucket::due`; none without a rate, while the gate is paused, with no
tile job waiting, or when a token was there at the last pass, the job then
waiting for its permit, whose release wakes the loop), with no polling; the
wait is rounded up to a whole nanosecond, at least one. At the top of every
loop and before a submission it catches up with a change of the rate or the
gate (`catch_up_admission`), so a job submitted in the same turn does not
overtake the jobs the change lets in.
`AdmissionControl` sends only a change, and reads `JobCounts::admitted_tiles`,
the tile jobs the executor has admitted, which is the governor's measure of
the rate prefetch runs at. The prefetch lane has one; the demand lane has none,
so demand is never limited. See
[Adaptive Prefetch Design](adaptive-prefetch-design.md#frame-rate-governor-475).

**Demand count.** `DemandTracker` (`executor/demand.rs`) counts demand jobs in
flight. The demand lane takes a `DemandGuard` for each job and the guard is
released on every exit (success, failure, cancellation by the FUSE timeout, a
failed submit), because one missed decrement would pause prefetch forever. The
tracker publishes `true` when the count goes from 0 to 1 and `false` when it
returns to 0, as latest-value state.

**Child jobs bypass admission.** Child jobs enter through `start_child_job`,
which applies neither the gate nor a group permit. No production job spawns
children (the only ones that did were deleted in #296), so nothing escapes the
gate today.

**Cache GC.** Housekeeping jobs from `cache/gc_scheduler.rs` run on the
prefetch lane and so pause with it. The disk caches can run over budget during
a long demand burst until GC resumes.

### Coalescing

X-Plane often requests the same DDS file multiple times in rapid succession (during initial load and when panning the map). The job executor integrates with coalescing to prevent duplicate work.

The sketches below are the original design. As built, each lane's `ExecutorDaemon` coalesces (`DaemonCoalescer`, `executor/daemon.rs`): one job per `TileCoord` in flight, with later requests subscribed to its result on a `broadcast` channel. FUSE calls `DdsClient::request_dds` and waits on the returned receiver until its deadline.

```rust
/// Coalescer for DDS generation jobs.
///
/// When multiple callers request the same DDS path, they share the same job
/// rather than creating duplicates.
pub struct DdsJobCoalescer {
    /// In-flight jobs by DDS path.
    in_flight: RwLock<HashMap<PathBuf, JobHandle>>,

    /// Job executor for submitting new jobs.
    executor: Arc<JobExecutor>,
}

impl DdsJobCoalescer {
    pub fn new(executor: Arc<JobExecutor>) -> Self {
        Self {
            in_flight: RwLock::new(HashMap::new()),
            executor,
        }
    }

    /// Submit a DDS generation request, coalescing with in-flight jobs.
    ///
    /// If a job for the same path is already running, returns the existing handle.
    /// Otherwise, creates a new job and returns its handle.
    pub async fn submit_or_join(&self, path: PathBuf, priority: Priority) -> JobHandle {
        // Fast path: check if already in-flight
        {
            let in_flight = self.in_flight.read().await;
            if let Some(handle) = in_flight.get(&path) {
                if !handle.status().is_terminal() {
                    return handle.clone();
                }
            }
        }

        // Slow path: acquire write lock and submit new job
        let mut in_flight = self.in_flight.write().await;

        // Double-check after acquiring write lock
        if let Some(handle) = in_flight.get(&path) {
            if !handle.status().is_terminal() {
                return handle.clone();
            }
        }

        // Create and submit new job
        let job = DdsGenerateJob::with_priority(path.clone(), priority);
        let handle = self.executor.submit(job);

        in_flight.insert(path, handle.clone());
        handle
    }

    /// Clean up completed jobs from the in-flight map.
    pub async fn cleanup(&self) {
        let mut in_flight = self.in_flight.write().await;
        in_flight.retain(|_, handle| !handle.status().is_terminal());
    }
}
```

**Integration with FUSE Layer**:

```rust
impl Fuse3OrthoUnionFS {
    async fn handle_dds_request(&self, path: &Path) -> Result<Bytes> {
        // Submit with ON_DEMAND priority (immediate)
        let handle = self.coalescer
            .submit_or_join(path.to_path_buf(), Priority::ON_DEMAND)
            .await;

        // Wait for completion
        let result = handle.wait().await;

        // ... return DDS data from cache ...
    }
}
```

**Coalescing is per lane**: the demand lane and the prefetch lane each have
their own coalescer, request channel and executor. A prefetch request never joins
a FUSE job and a FUSE request never joins a prefetch job. FUSE always starts its
own job in the demand lane (always claim), so the only duplicate work is a prefetch
job that was already running when FUSE asked for the same tile. The shared caches
make writes idempotent.

**Design Rationale**:

- The FUSE layer's own `RequestCoalescer` (`fuse/coalesce.rs`) is separate
- Multiple FUSE callers share work for the same tile
- Coalescing never crosses lanes, so priority inheritance cannot occur: a prefetch job cannot set the place of a FUSE request
- Lock granularity: read lock for check, write lock only for new jobs
- Cleanup prevents unbounded memory growth

## Example: DDS Generation Implementation

### Tile-level jobs (removed)

An earlier design had a `TilePrefetchJob` that enumerated a 1 degree tile and
spawned a `DdsGenerateJob` child per DDS file. It had no production user and was
deleted in #296. Prefetch now plans individual tiles in the coordinator.

### DdsGenerateJob

Original sketch. As built, the job holds a `TileCoord` (id `dds-{row}_{col}_ZL{zoom}`) and the task's dependencies as fields; `DownloadChunksTask` retries each chunk itself (`executor.max_retries`, hedged for demand tiles, #491) and keeps the default `RetryPolicy::None`.

```rust
/// Job to generate a single DDS file.
pub struct DdsGenerateJob {
    id: JobId,
    path: PathBuf,
    priority: Priority,
}

impl DdsGenerateJob {
    pub fn new(path: PathBuf) -> Self {
        Self::with_priority(path, Priority::PREFETCH)
    }

    pub fn with_priority(path: PathBuf, priority: Priority) -> Self {
        let id = JobId::new(format!("dds-{}", path.display()));
        Self { id, path, priority }
    }
}

impl Job for DdsGenerateJob {
    fn id(&self) -> JobId {
        self.id.clone()
    }

    fn name(&self) -> &str {
        "DdsGenerate"
    }

    fn error_policy(&self) -> ErrorPolicy {
        ErrorPolicy::FailFast
    }

    fn priority(&self) -> Priority {
        self.priority
    }

    fn create_tasks(&self) -> Vec<Box<dyn Task>> {
        let mut tasks: Vec<Box<dyn Task>> = Vec::with_capacity(3);
        if self.probe_cache {
            // Prefetch lane only: skip tiles cached since the job was queued
            tasks.push(Box::new(CachedTileProbeTask::new(..)));
        }
        tasks.push(Box::new(DownloadChunksTask::with_config(..)));
        tasks.push(Box::new(BuildAndCacheDdsTask::new(..)));
        tasks
    }
}
```

### DownloadChunksTask

```rust
/// Task to download imagery chunks for a DDS file.
pub struct DownloadChunksTask {
    path: PathBuf,
}

impl Task for DownloadChunksTask {
    fn name(&self) -> &str {
        "DownloadChunks"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::Network  // HTTP downloads
    }

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::exponential(3)
    }

    async fn execute(&self, ctx: &mut TaskContext) -> TaskResult {
        let provider = &ctx.resources().imagery_provider;
        let coords = parse_dds_coords(&self.path)?;

        // Download all 256 chunks (16x16)
        let chunks = provider
            .download_chunks(coords, ctx.cancel_token())
            .await;

        match chunks {
            Ok(data) => {
                let mut output = TaskOutput::new();
                output.set("chunks", data);
                TaskResult::SuccessWithOutput(output)
            }
            Err(e) if e.is_transient() => TaskResult::Retry(e.into()),
            Err(e) => TaskResult::Failed(e.into()),
        }
    }
}
```

### BuildAndCacheDdsTask

```rust
/// Task to build the DDS from the chunks and cache it.
pub struct BuildAndCacheDdsTask<E, M, D, X> { /* tile, encoder, caches, executor, build_helpers */ }

impl Task for BuildAndCacheDdsTask<..> {
    fn name(&self) -> &str {
        "BuildAndCacheDds"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::CPU  // JPEG decode and BC1 encoding are CPU-bound
    }

    async fn execute(&self, ctx: &mut TaskContext) -> TaskResult {
        // Taken, not cloned (#444); each chunk row's bodies are freed as it
        // is decoded (#449). This task is never retried.
        let chunks: ChunkResults = ctx
            .take_output("DownloadChunks", OUTPUT_KEY_CHUNKS)
            .ok_or_else(|| TaskError::missing_input("chunks"))?;
        let source = Arc::new(TileChunks::new(chunks));

        // Idle CPU permits of the lane, never waited for (#450); only for an
        // encoder that can use them (`uses_build_helpers`).
        let helpers = if self.build_helpers > 0 && encoder.uses_build_helpers() {
            ctx.try_borrow_cpu(self.build_helpers)
        } else {
            Vec::new()
        };

        // The encode port (TextureEncoderAsync on DdsEncoder, #446): the
        // compute scheduler picks the tile's unit (#475); the CPU route
        // decodes and compresses a chunk row at a time, the owner and the
        // helpers on blocking threads; the GPU route assembles the canvas
        // with the same helpers and is awaited (#422, #486).
        // The executor's shutdown stops the build between rows; a job's
        // cancel does not (#385).
        let build = TileBuild { source, helpers, stop: ctx.shutdown_token().clone() };
        let answer = encoder.encode_tile(build, ctx.cancellation_token(), executor).await;

        // Whole: every chunk the provider has imagery for downloaded (a 404
        // has none, #301) and decoded to 256x256 (#180, #388, #523, #541)
        let whole = source.is_whole();
        spawn_chunk_discards(source.rejected()); // off the chunk disk tier

        // `build_end` decides the rest from the answer, `whole`, the job's
        // cancel and the shutdown (read in that order): memory and DDS disk
        // cache writes only for whole tiles, not under a shutdown that
        // reached the job (#385); `missing_imagery` (#523) is `!whole`.
        match build_end(&answer, BuildState { whole, cancelled }, || ctx.is_shutting_down()) {
            Served { cache, missing_imagery } => { if cache { spawn_cache_writes(dds) } ... }
            Cancelled { cache } => { if cache { spawn_cache_writes(dds) } TaskResult::Cancelled }
            Failed(message) => TaskResult::Failed(message),
        }
    }
}
```

Assembly, encoding and caching were once three tasks (`AssembleImageTask`,
`EncodeDdsTask`, `CacheWriteTask`). They were fused into `BuildAndCacheDdsTask`
and the three were deleted in #383.

The task encodes through the executor's encode port, `TextureEncoderAsync`
(`executor/traits.rs`), which `DdsEncoder` implements in
`executor/adapters/dds_encoder.rs` (#446). Nothing sits between the task and the
encoder: the `texture/` module and its adapter were deleted in #446. See
`dds-implementation.md`, "Encoder layers". The build task calls `encode_tile`
(#449). Every encoder the service builds has the compute units (#475), whose scheduler
decides the tile's unit first (`Scheduler::decide`): the CPU route builds the
tile a chunk row at a time (`chunk-row-build-design.md`); on the GPU route a
prefetch tile first waits its turn to be assembled (at most four per GPU, #532),
then the image is assembled a chunk row at a time with the lent helpers
(`CanvasAssembly`), and `DdsEncoder::encode_on_gpu`, given the ticket's
channel (`ComputeUnits::channel`), writes level 0 into an upload slot of that GPU under the task's CPU permit (#486) and awaits the GPU,
so the wait parks no thread; a prefetch tile whose slot went to a demand tile
claims one again within the same call. An image the GPU hands back, one whose
slot is refused or cannot be written, or one the CPU is by then expected to
finish sooner (checked once the image is assembled) is encoded on the CPU
(`DdsEncoder::encode`, ISPC) on the task's blocking executor, under its CPU
permit. A prefetch tile whose GPU fails while it waits its turn is built by
chunk row instead. A tile the GPU took and then failed, or holds in a stuck
worker (#529), has lost its image: it ends `TileEnd::Rebuild`, and the port
builds it again by chunk row from the chunks it kept before the assembly
(`ChunkRowSource::keep_for_rebuild`, #531), so X-Plane never gets magenta for
it. See `compute-scheduling-design.md`. An encoder without a
scheduler (tests and measurements only) builds by chunk row.

`TileChunks` decodes each chunk through `chunk_image::decode_into` into one
reusable 256 KiB `ChunkPixels` per fill and copies it into the build's buffer
row by row, a chunk row at a time (#449); a rejected chunk is filled magenta by
row (#390). A 3-component
YCbCr or 1-component grayscale JPEG, the imagery providers' usual answer, is
decoded by `zune-jpeg` straight to RGBA, the decoder the `image` crate runs
for JPEG, with `image`'s options. Anything else goes to `chunk_image::decode`,
the reference, which decides every reject: other formats, RGB, CMYK and YCCK
JPEGs (zune's RGBA conversions for them differ from `image`'s), frames whose
component count does not fit their colour space, and any JPEG zune does not
convert whole. zune writes whole rows and every row it converts ends in an
opaque pixel, so the last alpha byte of each row is cleared before decoding and
must read 255 after; a truncated JPEG (zune fills the rest with 128, alpha
included) or one ended early by a stray marker (rows left unwritten, holding
the previous chunk) fails that check. The pixels and the rejected list are
therefore byte for byte what `decode` gives, which the tests check on a corpus
of subsampling modes, progressive, restart and arithmetic JPEGs, damaged
variants, PNGs and wrong sizes (`xearthlayer/tests/fixtures/chunks/`). On a
tile of 4:2:0 chunks assembly takes about 31 ms instead of 43 ms.

## Execution Flow

A tile is one `DdsGenerateJob` (download chunks, assemble and encode, cache).
FUSE submits it to the demand lane. The prefetch coordinator and prewarm submit
it through `PrefetchLane`, whose jobs start with a `CachedTileProbeTask`. See
[Admission Gate and Lanes](#admission-gate-and-lanes).

## Module Structure

```
xearthlayer/src/
├── executor/                   # Core executor framework
│   ├── mod.rs                  # Module exports
│   ├── job.rs                  # Job trait, JobId, JobResult
│   ├── active_job.rs           # ActiveJob, apply_error_policy, tell_completion
│   ├── admission_rate.rs       # TokenBucket, AdmissionControl (#475)
│   ├── chunk_results.rs        # Chunk download results for a tile
│   ├── concurrency.rs          # Concurrency groups (JobConcurrencyLimits)
│   ├── config.rs               # ExecutorConfig
│   ├── demand.rs               # DemandTracker, DemandGuard
│   ├── download_config.rs      # Chunk download configuration
│   ├── lane_sizing.rs          # LaneSizing (#296)
│   ├── lifecycle.rs            # try_admit, hold, start_job_with_permit, complete_job
│   ├── queue.rs                # PriorityQueue (priority, then sequence)
│   ├── resource_pool.rs        # ResourcePool(s), ResourcePoolConfig
│   ├── signals.rs              # Signal processing (kill)
│   ├── storage_limiter.rs      # Storage concurrency limiter for disk I/O
│   ├── telemetry.rs            # TelemetryEvent, TelemetrySink
│   ├── watchdog.rs             # Stall detection watchdog
│   ├── task.rs                 # Task trait, TaskResult, TaskOutput
│   ├── context.rs              # TaskContext for task execution (get_output, take_output)
│   ├── traits.rs               # The ports: ChunkProvider, TextureEncoderAsync, caches, BlockingExecutor
│   ├── adapters/               # The ports' implementations (dds_encoder.rs: TextureEncoderAsync on DdsEncoder)
│   ├── core.rs                 # JobExecutor, its run loop and admission clock
│   ├── dispatch.rs             # next_dispatch, Dispatched::run, run_task
│   ├── harness_tests.rs        # The step harness: the executor driven one step at a time
│   ├── submitter.rs            # JobSubmitter
│   ├── handle.rs               # JobHandle and JobStatus
│   ├── policy.rs               # ErrorPolicy, RetryPolicy, Priority
│   ├── client.rs               # DdsClient trait, ChannelDdsClient
│   └── daemon.rs               # ExecutorDaemon, DaemonMemoryCache
│
├── runtime/                    # Daemon orchestration
│   ├── mod.rs                  # Module exports
│   ├── orchestrator.rs         # XEarthLayerRuntime
│   ├── lane.rs                 # PrefetchLane, LocalPrefetchLane
│   ├── health.rs               # Runtime health for the dashboard
│   ├── tile_progress.rs        # Tile progress by DSF region for the dashboard
│   ├── tokio_runtime.rs        # build_service_runtime (#227)
│   └── request.rs              # JobRequest, DdsResponse, RequestOrigin
│
├── jobs/                       # Job implementations
│   ├── mod.rs
│   ├── cache_gc.rs             # CacheGcJob
│   ├── dds_generate.rs         # DdsGenerateJob
│   └── factory.rs              # DdsJobFactory trait
│
├── tasks/                      # Task implementations
│   ├── mod.rs
│   ├── download_chunks.rs      # DownloadChunksTask
│   ├── build_and_cache_dds.rs  # BuildAndCacheDdsTask (assemble, encode, cache)
│   ├── tile_chunks.rs          # TileChunks: the chunks as chunk rows (ChunkRowSource)
│   ├── chunk_image.rs          # What a usable chunk is: check_header, decode, decode_into
│   ├── cache_gc_batch.rs       # CacheGcBatchTask
│   └── cached_tile_probe.rs    # CachedTileProbeTask (prefetch lane admission re-check)
│
└── fuse/fuse3/
    └── shared.rs               # DdsRequestor trait (supports DdsClient)
```

Prefetch submits through `PrefetchLane` (`runtime/lane.rs`); the
`RadialPrefetcher` of Phase 4 is gone.

## Migration Path

### Phase 1: Core Framework ✅

1. ✅ Implement `executor/` module with traits and executor
2. ✅ Add basic job/task implementations for testing
3. ✅ Unit tests for executor logic

### Phase 2: DDS Pipeline Migration ✅

1. ✅ Implement `DdsGenerateJob` and its tasks
2. ✅ Wire up to existing pipeline infrastructure
3. ✅ Ensure feature parity with current DDS generation

### Phase 3: Tile Prefetch Integration ✅
1. ✅ Implement `DdsJobFactory` trait and `DefaultDdsJobFactory`
2. Removed in #296: `TilePrefetchJob` and `GenerateTileListTask` had no production user. Prefetch submits one `DdsGenerateJob` per tile through the prefetch lane.

### Phase 4: Daemon Architecture ✅

1. ✅ Implement `runtime/` module (XEarthLayerRuntime, JobRequest, DdsResponse)
2. ✅ Implement `DdsClient` trait and `ChannelDdsClient`
3. ✅ Implement `ExecutorDaemon` with channel-based communication
4. ✅ Update FUSE `DdsRequestor` trait with optional DdsClient support
5. ✅ Update `RadialPrefetcher` with optional DdsClient support

### Phase 5: Wire Up & Remove Legacy ✅

1. ✅ Wire up `XEarthLayerRuntime` in the service layer (`service/runtime_builder.rs`)
2. ✅ Decouple traits from pipeline module (see Technical Debt below)
3. ✅ Remove legacy pipeline stages (the `pipeline/` module is gone; the
   `DdsHandler` type alias is still exported by `fuse/support/types.rs`)
4. ✅ Integration testing with X-Plane

### Technical Debt: Pipeline Module Dependencies (resolved)

Resolved: the `pipeline/` module no longer exists. The core traits
(`ChunkProvider`, `TextureEncoderAsync`, `MemoryCache`, `DiskCache`,
`BlockingExecutor`) live in `executor/traits.rs`, `ChunkResults` in
`executor/chunk_results.rs`, `RequestCoalescer` in `fuse/coalesce.rs` (the
executor has its own `DaemonCoalescer` in `executor/daemon.rs`), and
`DiskIoProfile` was removed in v0.4.7 (#227). The record below is what the
plan was.

The executor/jobs/tasks modules depended on traits defined in `pipeline/`:

| Module | Dependencies |
|--------|--------------|
| `executor/daemon.rs` | `CoalesceResult`, `RequestCoalescer`, `MemoryCache` (blanket impl) |
| `executor/resource_pool.rs` | `DiskIoProfile` |
| `jobs/factory.rs` | `ChunkProvider`, `TextureEncoderAsync`, `MemoryCache`, `DiskCache`, `BlockingExecutor` |
| `jobs/dds_generate.rs` | Same as factory |
| `tasks/*.rs` | `ChunkProvider`, `DiskCache`, `BlockingExecutor`, `TextureEncoderAsync`, `ChunkResults`, `PipelineConfig` |
| `runtime/orchestrator.rs` | `RequestCoalescer` |

**Resolution Plan**:

1. Move core traits to `executor/traits.rs`:
   - `ChunkProvider`, `DiskCache`, `MemoryCache`, `TextureEncoderAsync`, `BlockingExecutor`
   - `ChunkResults`, `PipelineConfig` (or inline where used)

2. Move `RequestCoalescer` to `executor/coalescer.rs` or `runtime/coalescer.rs`

3. Move `DiskIoProfile` to `executor/resource_pool.rs` or a config module

4. Keep adapters (`AsyncProviderAdapter`, `ParallelDiskCache`, etc.) in standalone `adapters/` module

5. Delete remaining `pipeline/` module (stages, runner, control_plane)

**Already Decoupled**:
- The executor's caches are the `CacheLayer` bridges (`MemoryCacheBridge`, `DdsDiskCacheBridge`, `DiskCacheBridge`); `ExecutorCacheAdapter` was removed in #442

## Success Criteria

- [x] Jobs and Tasks are trait-based, allowing new implementations
- [x] Child job spawning works correctly (1:1 task→child relationship)
- [x] Error policies (FailFast, ContinueOnError, PartialSuccess) work correctly
- [x] Retry policies work with exponential backoff
- [x] Resource pools (Network, DiskIO, CPU) limit concurrent tasks by type
- [x] Priority queue orders tasks correctly (ON_DEMAND > PREFETCH > HOUSEKEEPING)
- [x] Signalling works (kill; pause, resume and stop removed in #442)
- [x] Telemetry events emitted via TelemetrySink
- [x] DDS job coalescing prevents duplicate work (`DaemonCoalescer`, per lane)
- [x] Progress can be tracked via JobHandle
- [x] Existing DDS generation works via new framework
- [x] Prefetch tiles run end-to-end through the prefetch lane (one `DdsGenerateJob` per tile; `TilePrefetchJob` removed in #296)
- [x] Daemon architecture with channel-based communication
- [x] `DdsClient` trait for producer abstraction (FUSE, the demand lane's only producer; prefetch submits through `PrefetchLane`)

## Future Considerations

1. **Prometheus metrics** - Export telemetry events to Prometheus for dashboards
2. **Job persistence** - Optional persistence for crash recovery (not in scope)
3. **Visualization** - Debug UI showing job graph and status (TUI widget)
4. **Adaptive pools** - Auto-tune resource pool capacities based on observed performance
5. **Work stealing** - Balance load across resource pools when one is idle

## Implementation Notes

This section captures key decisions made during implementation.

### Phase 2: Direct Implementation vs Wrapping (January 2026)

**Decision**: Tasks directly implement business logic rather than wrapping existing pipeline stages.

**Context**: The original plan called for tasks to wrap existing pipeline stage functions (e.g., `download_stage_with_limiter`) to minimize regression risk. During implementation, we discovered this created unnecessary indirection:

```rust
// REJECTED: Wrapper approach
// Task delegates to stage, bypassing most functionality (limiters, metrics)
let result = encode_stage(job_id, image, encoder, executor, None, None, false).await;

// IMPLEMENTED: Direct approach
// Task contains the actual business logic
let dds_data = executor.execute_blocking(move || encoder.encode(&image)).await;
```

**Rationale**:
- Wrapping created double abstraction (Task → Stage → Work)
- Stage parameters for limiters/metrics were always `None` (dead code paths)
- Direct implementation makes the job executor the replacement, not a wrapper
- Business logic is preserved through "lift and shift" from battle-tested stages

### Resource Injection Pattern (January 2026)

**Decision**: Use hybrid injection pattern - explicit dependencies for leaf tasks, factory pattern for spawning tasks.

**Leaf Tasks (Phase 2)**:
```rust
// Explicit Arc<T> fields - clear contracts, easy testing
pub struct DownloadChunksTask<P, D> {
    provider: Arc<P>,
    disk_cache: Arc<D>,
}
```

**Spawning tasks**: the executor supports tasks that spawn child jobs, but
no production job does. The only users, `TilePrefetchJob` and
`GenerateTileListTask`, were deleted in #296. Child jobs enter through
`start_child_job`, which bypasses the admission gate and the group permit, so a
job that spawned children would not be held by a paused gate. Gate that path
before using it for work that must respect admission.

### TaskOutput Ownership (January 2026)

**Decision**: Add `Clone` derive to `ChunkResults` to enable ownership transfer between tasks.

**Context**: `TaskOutput::get()` returns `Option<&T>` (borrowed), but CPU-bound work requires `'static` closures for `spawn_blocking`. Solution:

```rust
// ChunkResults now derives Clone (pipeline/error.rs)
#[derive(Debug, Clone)]
pub struct ChunkResults { ... }

// In AssembleImageTask (now BuildAndCacheDdsTask; until #449 through
// `assemble_chunks`)
let chunks = ctx.get_output::<ChunkResults>("DownloadChunks", "chunks")?.clone();
executor.execute_blocking(move || assemble_chunks(chunks)).await
```

While cloning ~16MB of chunk data isn't free, it's a one-time cost per tile and maintains clean API boundaries.

**Since #444** the build task takes the chunks instead (`TaskContext::take_output`): the job's copy is moved out, so the chunk bytes are freed when assembly returns rather than when the job ends, and nothing is cloned. The rule that comes with it: only a task that is never retried may take its input, as a retry would find it gone. No production task returns `TaskResult::Retry`. `get_output` still clones, for tasks that only read.

### Phase 4: Daemon Architecture (January 2026)

Written before the code. As built: `JobSubmitter`/`ChannelJobSubmitter` became `DdsClient`/`ChannelDdsClient` (`executor/client.rs`), `JobResponse` became `DdsResponse`, `JobExecutorDaemon` became `ExecutorDaemon`, and `runtime/runtime.rs` became `runtime/orchestrator.rs`. The `JobSubmitter` in `executor/submitter.rs` is the executor's own submission handle, not this trait.

**Decision**: FUSE Handler and Job Executor are peer daemons communicating via channels, not hierarchically coupled.

**Context**: The original integration plan embedded the Job Executor inside the FUSE handler's request path via a `DdsHandler` function pointer. This created implicit ownership and tight coupling. Analysis revealed that:

- FUSE Handler is a **daemon** providing X-Plane with a filesystem interface
- Job Executor is a **daemon** managing all DDS generation work
- Prefetcher is a **daemon** proactively warming the cache
- Prewarmer is a **one-shot context** that runs to completion

These are independent processes that should exist in isolation with minimal knowledge of each other.

**Architecture**:

```
┌─────────────────────────────────────────────────────────────────┐
│                      CLI / XEarthLayerRuntime                    │
│                                                                  │
│  ┌──────────────┐  ┌──────────────┐  ┌──────────────┐           │
│  │ FUSE Daemon  │  │  Prefetch    │  │  Prewarm     │           │
│  │              │  │  Daemon      │  │  Context     │           │
│  │ (on-demand)  │  │ (continuous) │  │ (one-shot)   │           │
│  └──────┬───────┘  └──────┬───────┘  └──────┬───────┘           │
│         │                 │                 │                    │
│         │    Job Producers (submit work)    │                    │
│         ▼                 ▼                 ▼                    │
│  ┌─────────────────────────────────────────────────────────┐    │
│  │              JobRequest Channel (mpsc)                   │    │
│  │              Owned by CLI, bounded                       │    │
│  └─────────────────────────┬───────────────────────────────┘    │
│                            │                                     │
│                            │    Job Consumer                     │
│                            ▼                                     │
│                 ┌──────────────────────┐                        │
│                 │  Job Executor Daemon │                        │
│                 │                      │                        │
│                 │  • Receives requests │                        │
│                 │  • Schedules jobs    │                        │
│                 │  • Manages resources │                        │
│                 │  • Sends responses   │                        │
│                 └──────────────────────┘                        │
└─────────────────────────────────────────────────────────────────┘
```

**Key Design Principles**:

| Principle | Implementation |
|-----------|----------------|
| **Channel as Mediator** | Use bounded `mpsc` channel instead of Mediator object. Producers send to channel, consumer receives. Neither knows about the other. |
| **Trait-Based Producer API** | Producers receive `Arc<dyn JobSubmitter>`, not raw channel sender. Enables mocking and hides implementation. |
| **Optional Response Channels** | FUSE includes `oneshot::Sender` in request (must wait). Prefetch omits it (fire-and-forget). |
| **Peer Daemons** | Neither daemon owns the other. CLI creates, starts, and shuts down all daemons. Independent lifecycles. |

**Message Types**:

```rust
/// Request to generate a DDS tile
pub struct JobRequest {
    pub tile: TileCoord,
    pub priority: Priority,
    pub cancellation: CancellationToken,
    pub response_tx: Option<oneshot::Sender<JobResponse>>,  // FUSE needs this
    pub origin: RequestOrigin,  // Fuse, Prefetch, Prewarm, Manual
}

/// Response from job completion
pub struct JobResponse {
    pub data: Bytes,
    pub cache_hit: bool,
    pub duration: Duration,
}
```

**Producer Trait**:

```rust
/// Trait for submitting job requests to the executor
pub trait JobSubmitter: Send + Sync + 'static {
    fn submit(&self, request: JobRequest) -> Result<(), JobSubmitError>;
    fn submit_with_response(&self, tile: TileCoord, priority: Priority, ...)
        -> oneshot::Receiver<JobResponse>;
    fn is_connected(&self) -> bool;
}

/// Implementation wraps channel sender
pub struct ChannelJobSubmitter {
    tx: mpsc::Sender<JobRequest>,
}
```

**SOLID Analysis**:

| Principle | How It's Satisfied |
|-----------|-------------------|
| **Single Responsibility** | FUSE handles filesystem, Executor handles jobs, Channel handles transport |
| **Open/Closed** | New producers (e.g., CLI commands) can submit without modifying executor |
| **Liskov Substitution** | Any `JobSubmitter` implementation is interchangeable |
| **Interface Segregation** | Producers only know `JobSubmitter` trait, not executor internals |
| **Dependency Inversion** | All components depend on abstractions (traits, channels), not concrete types |

**Rationale**:

1. **Maximum decoupling** - Producers don't know how jobs are executed, executor doesn't know who's asking
2. **Testable in isolation** - Mock the trait for FUSE tests, no executor needed
3. **Independent lifecycles** - Each daemon can be started/stopped independently
4. **Natural backpressure** - Bounded channel prevents overwhelming the executor
5. **Clean shutdown** - CLI coordinates graceful shutdown of all daemons

**Comparison with Original Design**:

| Aspect | Original (Embedded) | New (Peer Daemons) |
|--------|---------------------|-------------------|
| FUSE-Executor relationship | FUSE owns `DdsHandler` function | FUSE holds `JobSubmitter` client |
| Coupling | FUSE embeds pipeline logic | FUSE only knows request/response |
| Testing | Need executor for FUSE tests | Mock `JobSubmitter` trait |
| Lifecycle | Tied together | Independent |
| Adding producers | Modify DdsHandler signature | Clone channel sender |

**Files to Create (Phase 4)**:

```
xearthlayer/src/
├── executor/
│   ├── daemon.rs     # JobExecutorDaemon - receives from channel, runs jobs
│   └── client.rs     # JobSubmitter trait + ChannelJobSubmitter
│
└── runtime/
    ├── mod.rs        # Module exports
    ├── runtime.rs    # XEarthLayerRuntime - owns channel & daemons
    └── request.rs    # JobRequest, JobResponse, RequestOrigin
```

## References

- [Adaptive Prefetch Design](adaptive-prefetch-design.md) - The prefetch lane and its coordinator, consumers of this framework
- [Async Pipeline Architecture](archive/async-pipeline-architecture.md) - Legacy pipeline (superseded by this framework)
