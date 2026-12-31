//! Cache garbage collection job.
//!
//! [`CacheGcJob`] orchestrates garbage collection for the disk cache by:
//!
//! 1. Querying the LRU index for eviction candidates
//! 2. Splitting candidates into batches
//! 3. Creating [`CacheGcBatchTask`] for each batch
//!
//! # Priority
//!
//! Uses `Priority::HOUSEKEEPING` (-50), the lowest priority, ensuring
//! GC yields to on-demand tile generation and prefetch operations.
//!
//! # Error Policy
//!
//! Uses `ErrorPolicy::ContinueOnError` since partial cleanup is better
//! than no cleanup. Individual file deletion failures don't fail the job.
//!
//! # Batching
//!
//! Files are deleted in small batches (default 25) to allow higher-priority
//! work to preempt the GC. Each batch is a separate task with its own
//! cancellation check.
//!
//! # Completion
//!
//! The batches add every file they remove to the job's [`GcTally`]. The
//! executor runs the job's completion hook once its status is decided
//! (#533), which logs `GC completed` and reports the tally's bytes through
//! `MetricsClient::disk_cache_evicted`, the `gc_evicted_mb` of the
//! `Memory sample` line.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::cache::LruIndex;
use crate::cache::TierSizeReporter;
use crate::executor::{ErrorPolicy, Job, JobId, JobResult, JobStatus, Priority, Task};
use crate::metrics::MetricsClient;
use crate::tasks::{CacheGcBatchTask, GcTally};

/// Default batch size for GC operations.
pub const DEFAULT_BATCH_SIZE: usize = 25;

/// Default minimum age for eviction candidates (1 minute).
pub const DEFAULT_MIN_AGE_SECS: u64 = 60;

/// Job for garbage collecting disk cache entries.
///
/// This job queries the LRU index for eviction candidates (oldest entries)
/// and creates batched deletion tasks. Using batches allows the executor
/// to preempt GC for higher-priority work.
///
/// # Example
///
/// ```ignore
/// let gc_job = CacheGcJob::new(lru_index, cache_path, target_size);
/// executor.submit(gc_job).await;
/// ```
pub struct CacheGcJob {
    /// Unique job ID.
    id: JobId,

    /// LRU index for querying and updating cache state.
    lru_index: Arc<LruIndex>,

    /// Base cache directory path.
    cache_path: PathBuf,

    /// Target size to reduce cache to (bytes).
    target_size_bytes: u64,

    /// Number of files per deletion batch.
    batch_size: usize,

    /// Minimum age for eviction candidates.
    min_age: Duration,

    /// Optional metrics client for reporting evicted bytes.
    metrics: Option<MetricsClient>,

    /// Handed to each batch task to report the tier's size after it runs.
    size_reporter: Option<Arc<dyn TierSizeReporter>>,

    /// What the job's batches have deleted, reported by the completion
    /// hook (#533).
    tally: Arc<GcTally>,
}

impl CacheGcJob {
    /// Creates a new cache GC job.
    ///
    /// # Arguments
    ///
    /// * `lru_index` - LRU index for cache entries
    /// * `cache_path` - Base cache directory
    /// * `target_size_bytes` - Target size to reduce cache to
    pub fn new(lru_index: Arc<LruIndex>, cache_path: PathBuf, target_size_bytes: u64) -> Self {
        Self::with_id(JobId::auto(), lru_index, cache_path, target_size_bytes)
    }

    /// Creates a GC job with a custom job ID.
    pub fn with_id(
        id: JobId,
        lru_index: Arc<LruIndex>,
        cache_path: PathBuf,
        target_size_bytes: u64,
    ) -> Self {
        Self {
            id,
            lru_index,
            cache_path,
            target_size_bytes,
            batch_size: DEFAULT_BATCH_SIZE,
            min_age: Duration::from_secs(DEFAULT_MIN_AGE_SECS),
            metrics: None,
            size_reporter: None,
            tally: Arc::new(GcTally::default()),
        }
    }

    /// Sets the reporter each batch task calls after deleting, so the tier's
    /// size gauges drop with the GC and not at the next write.
    pub fn with_size_reporter(mut self, reporter: Arc<dyn TierSizeReporter>) -> Self {
        self.size_reporter = Some(reporter);
        self
    }

    /// Sets the metrics client for eviction reporting.
    ///
    /// When set, the job's completion hook reports the bytes its batches
    /// freed via `disk_cache_evicted()`, which the `Memory sample` line
    /// reads as `gc_evicted_mb`.
    pub fn with_metrics(mut self, metrics: MetricsClient) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Sets the batch size for deletion tasks.
    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size.max(1);
        self
    }

    /// Sets the minimum age for eviction candidates.
    pub fn with_min_age(mut self, min_age: Duration) -> Self {
        self.min_age = min_age;
        self
    }

    /// Returns the target size in bytes.
    pub fn target_size_bytes(&self) -> u64 {
        self.target_size_bytes
    }

    /// Returns the current cache size in bytes.
    pub fn current_size_bytes(&self) -> u64 {
        self.lru_index.total_size()
    }

    /// Calculates how many bytes need to be freed.
    pub fn bytes_to_free(&self) -> u64 {
        self.lru_index
            .total_size()
            .saturating_sub(self.target_size_bytes)
    }

    /// The batch tasks for the entries that are candidates as of `now`
    /// (`create_tasks` with the clock given).
    pub fn tasks_at(&self, now: Instant) -> Vec<Box<dyn Task>> {
        let current_size = self.lru_index.total_size();

        // Skip if already under target
        if current_size <= self.target_size_bytes {
            tracing::debug!(
                current_mb = current_size / 1_000_000,
                target_mb = self.target_size_bytes / 1_000_000,
                "Cache already under target, skipping GC"
            );
            return vec![];
        }

        let bytes_to_free = current_size.saturating_sub(self.target_size_bytes);

        // Estimate how many files we need (assume average 20KB per file, typical DDS tile)
        // We request 2x the estimate to ensure we have enough candidates
        let estimated_files = (bytes_to_free / 20_000).max(100) as usize;
        let max_candidates = estimated_files * 2;

        // Get eviction candidates from LRU index
        let candidates =
            self.lru_index
                .get_eviction_candidates_at(self.min_age, max_candidates, now);

        if candidates.is_empty() {
            tracing::debug!(
                current_mb = current_size / 1_000_000,
                min_age_secs = self.min_age.as_secs(),
                "No eviction candidates found (all files too recent)"
            );
            return vec![];
        }

        tracing::info!(
            candidates = candidates.len(),
            bytes_to_free_mb = bytes_to_free / 1_000_000,
            batch_size = self.batch_size,
            "Creating GC tasks"
        );

        // Log sample of candidate sizes to diagnose selection issues
        if !candidates.is_empty() {
            let sample_size = candidates.len().min(5);
            let sample_sizes: Vec<_> = candidates[..sample_size]
                .iter()
                .map(|c| c.metadata.size_bytes)
                .collect();
            let zero_count = candidates
                .iter()
                .filter(|c| c.metadata.size_bytes == 0)
                .count();
            tracing::debug!(
                sample_sizes = ?sample_sizes,
                zero_size_count = zero_count,
                total_candidates = candidates.len(),
                "GC candidate size diagnostics"
            );
        }

        // Collect enough bytes to free
        let mut selected_keys = Vec::new();
        let mut selected_bytes = 0u64;

        for candidate in candidates {
            selected_keys.push(candidate.key);
            selected_bytes += candidate.metadata.size_bytes;

            // Stop once we have enough to free
            if selected_bytes >= bytes_to_free {
                break;
            }
        }

        // Split into batches
        let batches: Vec<Vec<String>> = selected_keys
            .chunks(self.batch_size)
            .map(|chunk| chunk.to_vec())
            .collect();

        tracing::debug!(
            batches = batches.len(),
            files_selected = selected_keys.len(),
            selected_bytes_mb = selected_bytes / 1_000_000,
            bytes_to_free_mb = bytes_to_free / 1_000_000,
            "GC batches created"
        );

        // Create tasks for each batch
        batches
            .into_iter()
            .map(|keys| {
                let mut task = CacheGcBatchTask::new(
                    keys,
                    Arc::clone(&self.lru_index),
                    self.cache_path.clone(),
                )
                .with_tally(Arc::clone(&self.tally));
                if let Some(reporter) = &self.size_reporter {
                    task = task.with_size_reporter(Arc::clone(reporter));
                }
                Box::new(task) as Box<dyn Task>
            })
            .collect()
    }
}

impl Job for CacheGcJob {
    fn id(&self) -> JobId {
        self.id.clone()
    }

    fn name(&self) -> &str {
        "CacheGc"
    }

    fn priority(&self) -> Priority {
        Priority::HOUSEKEEPING
    }

    fn error_policy(&self) -> ErrorPolicy {
        // Partial cleanup is better than no cleanup
        ErrorPolicy::ContinueOnError
    }

    fn create_tasks(&self) -> Vec<Box<dyn Task>> {
        self.tasks_at(Instant::now())
    }

    /// Logs the outcome and reports the bytes the batches freed, whatever
    /// the status: they were freed. The figure is the job's tally, never
    /// the cache's size before and after, which tiles written while the GC
    /// runs grow (#533).
    fn on_complete(&self, result: &JobResult, status: JobStatus) {
        let files = self.tally.files();
        let freed = self.tally.bytes();
        if result.total_tasks() == 0 && files == 0 {
            // Nothing to collect: create_tasks said why, at debug.
            return;
        }

        let final_size_mb = self.lru_index.total_size() / 1_000_000;
        match status {
            JobStatus::Succeeded => tracing::info!(
                batches = result.succeeded_tasks.len(),
                files_deleted = files,
                freed_mb = freed / 1_000_000,
                final_size_mb,
                "GC completed"
            ),
            JobStatus::Failed => tracing::warn!(
                succeeded_batches = result.succeeded_tasks.len(),
                failed_batches = result.failed_tasks.len(),
                files_deleted = files,
                freed_mb = freed / 1_000_000,
                final_size_mb,
                "GC completed with failed batches"
            ),
            _ => tracing::info!(
                status = %status,
                batches = result.succeeded_tasks.len(),
                files_deleted = files,
                freed_mb = freed / 1_000_000,
                final_size_mb,
                "GC cancelled"
            ),
        }

        if freed > 0 {
            if let Some(ref metrics) = self.metrics {
                metrics.disk_cache_evicted(freed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    // ─────────────────────────────────────────────────────────────────────────
    // Helper functions
    // ─────────────────────────────────────────────────────────────────────────

    fn create_test_setup() -> (TempDir, Arc<LruIndex>) {
        let temp_dir = TempDir::new().unwrap();
        let index = Arc::new(LruIndex::new(temp_dir.path().to_path_buf()));
        (temp_dir, index)
    }

    fn write_cache_file(dir: &TempDir, key: &str, size: usize) {
        let filename = LruIndex::key_to_filename(key);
        let path = dir.path().join(&filename);
        std::fs::write(&path, vec![0u8; size]).unwrap();
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Basic tests
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn gc_job_name() {
        let (temp_dir, index) = create_test_setup();
        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 1000);

        assert_eq!(job.name(), "CacheGc");
    }

    #[test]
    fn gc_job_priority_is_housekeeping() {
        let (temp_dir, index) = create_test_setup();
        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 1000);

        assert_eq!(job.priority(), Priority::HOUSEKEEPING);
        assert!(job.priority().value() < Priority::PREFETCH.value());
        assert!(job.priority().value() < Priority::ON_DEMAND.value());
    }

    #[test]
    fn gc_job_error_policy_is_continue() {
        let (temp_dir, index) = create_test_setup();
        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 1000);

        assert_eq!(job.error_policy(), ErrorPolicy::ContinueOnError);
    }

    #[test]
    fn gc_job_bytes_to_free() {
        let (temp_dir, index) = create_test_setup();

        // Add 10KB to index
        index.record("tile:15:100:200", 5000);
        index.record("tile:15:100:201", 5000);

        // Target is 3KB - need to free 7KB
        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 3000);

        assert_eq!(job.bytes_to_free(), 7000);
        assert_eq!(job.target_size_bytes(), 3000);
        assert_eq!(job.current_size_bytes(), 10000);
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Task creation tests
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn gc_job_creates_no_tasks_when_under_target() {
        let (temp_dir, index) = create_test_setup();

        // Add 1KB to index
        index.record("tile:15:100:200", 1000);

        // Target is 10KB - no need to GC
        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 10000);
        let tasks = job.create_tasks();

        assert!(tasks.is_empty());
    }

    #[test]
    fn gc_tasks_take_entries_older_than_min_age_in_batches() {
        let (temp_dir, index) = create_test_setup();
        let recorded = Instant::now();

        // Add entries with old access times
        // We need to add files that are old enough to be eviction candidates
        for i in 0..10 {
            let key = format!("tile:15:100:{}", i);
            write_cache_file(&temp_dir, &key, 1000);
            index.record_at(&key, 1000, recorded);
        }
        let now = recorded + Duration::from_millis(100);

        // Target is 2KB with 10KB in cache - need to free 8KB
        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 2000)
            .with_min_age(Duration::from_millis(50))
            .with_batch_size(3);

        let tasks = job.tasks_at(now);

        // 8 of the 10 keys free the 8000 bytes over target: batches of 3, 3 and 2
        assert_eq!(tasks.len(), 3);
        for task in &tasks {
            assert_eq!(task.name(), "CacheGcBatch");
        }

        // Entries younger than min_age are not candidates
        let too_soon = job.tasks_at(recorded + Duration::from_millis(10));
        assert!(too_soon.is_empty());
    }

    #[test]
    fn gc_job_respects_batch_size() {
        let (temp_dir, index) = create_test_setup();

        let recorded = Instant::now();
        for i in 0..10 {
            let key = format!("tile:15:100:{}", i);
            index.record_at(&key, 1000, recorded);
        }
        let now = recorded + Duration::from_millis(100);

        // Batch size of 2 with 10 entries over target = ~5 batches
        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 0)
            .with_min_age(Duration::from_millis(50))
            .with_batch_size(2);

        let tasks = job.tasks_at(now);

        // All 10 entries must go, two to a task
        assert_eq!(tasks.len(), 5);
    }

    #[test]
    fn gc_job_with_custom_id() {
        let (temp_dir, index) = create_test_setup();
        let custom_id = JobId::new("custom-gc-001");

        let job = CacheGcJob::with_id(
            custom_id.clone(),
            index,
            temp_dir.path().to_path_buf(),
            1000,
        );

        assert_eq!(job.id().as_str(), "custom-gc-001");
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Completion tests
    // ─────────────────────────────────────────────────────────────────────────

    /// Runs `job` through a real executor to its end and returns its
    /// status.
    async fn run_through_executor(job: CacheGcJob) -> JobStatus {
        let (executor, submitter) =
            crate::executor::JobExecutor::new(crate::executor::ExecutorConfig::default());
        let shutdown = CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));
        let mut handle = submitter.submit(job);
        tokio::time::timeout(Duration::from_secs(5), handle.wait())
            .await
            .expect("the GC job ends");
        shutdown.cancel();
        let _ = run.await;
        handle.status()
    }

    /// Writes `count` files of `size` bytes, recorded in `index`, keyed
    /// `tile:15:{row}:{i}`, and returns their keys.
    fn write_entries(
        dir: &TempDir,
        index: &LruIndex,
        row: u32,
        count: u32,
        size: usize,
    ) -> Vec<String> {
        (0..count)
            .map(|i| {
                let key = format!("tile:15:{row}:{i}");
                let path = crate::cache::key_to_full_path(dir.path(), &key);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, vec![0u8; size]).unwrap();
                index.record(&key, size as u64);
                key
            })
            .collect()
    }

    /// The bytes of `keys` no longer on disk, each `size` long.
    fn removed_bytes(dir: &TempDir, keys: &[String], size: u64) -> u64 {
        keys.iter()
            .filter(|key| !crate::cache::key_to_full_path(dir.path(), key).exists())
            .count() as u64
            * size
    }

    /// #533's acceptance test: a GC job run through the executor ends with
    /// the bytes its batches freed in the metrics that `gc_evicted_mb`
    /// reads. A tile written while the job waits for admission grows the
    /// cache, so the job's old figure (the size when it was made less the
    /// size at its end) would have under-reported, here by half.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn gc_through_the_executor_reports_the_bytes_it_freed_to_gc_evicted() {
        let temp_dir = TempDir::new().unwrap();
        let index = Arc::new(LruIndex::new(temp_dir.path().to_path_buf()));
        let old = write_entries(&temp_dir, &index, 100, 10, 1000);
        std::thread::sleep(Duration::from_millis(300));

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let daemon = MetricsDaemon::new(rx);
        let state = daemon.state_handle();
        let metrics_shutdown = CancellationToken::new();
        let metrics_run = tokio::spawn(daemon.run(metrics_shutdown.clone()));

        let job = CacheGcJob::new(Arc::clone(&index), temp_dir.path().to_path_buf(), 4000)
            .with_min_age(Duration::from_millis(200))
            .with_batch_size(3)
            .with_metrics(MetricsClient::new(tx));
        let new = write_entries(&temp_dir, &index, 200, 1, 5000);

        assert_eq!(run_through_executor(job).await, JobStatus::Succeeded);
        let freed = removed_bytes(&temp_dir, &old, 1000) + removed_bytes(&temp_dir, &new, 5000);
        assert!(freed >= 10_000, "every old entry deleted: {freed}");

        let evicted = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let evicted = state.read().unwrap().state.disk_bytes_evicted;
                if evicted > 0 {
                    return evicted;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the eviction reaches the metrics");
        assert_eq!(evicted, freed);

        metrics_shutdown.cancel();
        let _ = metrics_run.await;
    }

    /// A GC job with nothing to collect reports nothing.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn gc_under_its_target_reports_no_eviction() {
        let temp_dir = TempDir::new().unwrap();
        let index = Arc::new(LruIndex::new(temp_dir.path().to_path_buf()));
        write_entries(&temp_dir, &index, 100, 2, 1000);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let job = CacheGcJob::new(Arc::clone(&index), temp_dir.path().to_path_buf(), 10_000)
            .with_metrics(MetricsClient::new(tx));

        assert_eq!(run_through_executor(job).await, JobStatus::Succeeded);
        assert!(rx.try_recv().is_err(), "no eviction event");
    }

    /// A GC that collected nothing reports no eviction event.
    #[test]
    fn a_gc_that_collected_nothing_reports_no_eviction() {
        let temp_dir = TempDir::new().unwrap();
        let index = Arc::new(LruIndex::new(temp_dir.path().to_path_buf()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 10_000)
            .with_metrics(MetricsClient::new(tx));

        job.on_complete(&JobResult::default(), JobStatus::Succeeded);

        assert!(rx.try_recv().is_err(), "no eviction event");
    }

    /// The hook reports what was freed whatever the status: a cancelled GC
    /// (the executor shutting down) still freed the files its batches
    /// removed.
    #[test]
    fn a_cancelled_gc_still_reports_what_it_freed() {
        let temp_dir = TempDir::new().unwrap();
        let index = Arc::new(LruIndex::new(temp_dir.path().to_path_buf()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 0)
            .with_metrics(MetricsClient::new(tx));
        job.tally.record(3000);
        job.tally.record(4000);

        let result = JobResult {
            succeeded_tasks: vec!["CacheGcBatch".to_string()],
            cancelled_tasks: vec!["CacheGcBatch".to_string()],
            ..Default::default()
        };
        job.on_complete(&result, JobStatus::Cancelled);

        assert!(matches!(
            rx.try_recv(),
            Ok(MetricEvent::DiskCacheEvicted { bytes_freed: 7000 })
        ));
    }

    #[test]
    fn gc_job_builder_methods() {
        let (temp_dir, index) = create_test_setup();

        let job = CacheGcJob::new(index, temp_dir.path().to_path_buf(), 5000)
            .with_batch_size(50)
            .with_min_age(Duration::from_secs(120));

        assert_eq!(job.batch_size, 50);
        assert_eq!(job.min_age, Duration::from_secs(120));
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Size gauges after GC (flight EGSS to KMEM: the gauge stayed high until
    // the next write)
    // ─────────────────────────────────────────────────────────────────────────

    use crate::cache::{DiskCacheProvider, DiskProviderConfig, DiskTier};
    use crate::executor::{TaskContext, TaskResult};
    use crate::metrics::{MetricEvent, MetricsClient, MetricsDaemon};
    use tokio_util::sync::CancellationToken;

    /// Runs a GC job over a real tier of `tier` with ten 1000-byte files,
    /// the provider as the size reporter, and returns the events the metrics
    /// sink saw. Nothing is written after the GC.
    async fn gc_events(tier: DiskTier) -> Vec<MetricEvent> {
        let temp_dir = TempDir::new().unwrap();
        let index = Arc::new(LruIndex::new(temp_dir.path().to_path_buf()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let provider = DiskCacheProvider::start_with_index(
            DiskProviderConfig {
                directory: temp_dir.path().to_path_buf(),
                max_size_bytes: 1_000_000,
                gc_interval: Duration::from_secs(60),
                provider_name: "test".to_string(),
                metrics_client: Some(MetricsClient::new(tx)),
                tier,
            },
            Arc::clone(&index),
        )
        .await
        .unwrap();

        let recorded = Instant::now();
        for i in 0..10 {
            let key = format!("tile:15:100:{}", i);
            let path = crate::cache::key_to_full_path(temp_dir.path(), &key);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![0u8; 1000]).unwrap();
            index.record_at(&key, 1000, recorded);
        }

        let job = CacheGcJob::new(Arc::clone(&index), temp_dir.path().to_path_buf(), 4000)
            .with_min_age(Duration::from_millis(50))
            .with_batch_size(3)
            .with_size_reporter(provider);
        for task in job.tasks_at(recorded + Duration::from_millis(100)) {
            let mut ctx = TaskContext::new(JobId::new("gc"), CancellationToken::new());
            assert!(matches!(
                task.execute(&mut ctx).await,
                TaskResult::Success | TaskResult::SuccessWithOutput(_)
            ));
        }
        assert_eq!(index.total_size(), 4000);

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn gc_reports_the_dds_tier_size_without_a_later_write() {
        let events = gc_events(DiskTier::Dds).await;
        let last = events.iter().rev().find_map(|e| match e {
            MetricEvent::DdsDiskCacheSizeUpdate { bytes } => Some(*bytes),
            _ => None,
        });
        assert_eq!(last, Some(4000));
    }

    #[tokio::test]
    async fn gc_reports_the_chunk_tier_size_and_entries_without_a_later_write() {
        let events = gc_events(DiskTier::Chunk).await;
        let size = events.iter().rev().find_map(|e| match e {
            MetricEvent::DiskCacheSizeUpdate { bytes } => Some(*bytes),
            _ => None,
        });
        let entries = events.iter().rev().find_map(|e| match e {
            MetricEvent::ChunkIndexEntriesUpdate { entries } => Some(*entries),
            _ => None,
        });
        assert_eq!(size, Some(4000));
        assert_eq!(entries, Some(4));
    }

    #[tokio::test]
    async fn gc_reports_nothing_for_the_lit_tier() {
        assert!(gc_events(DiskTier::Lit).await.is_empty());
    }
}
