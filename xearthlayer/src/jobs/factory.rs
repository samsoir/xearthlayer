//! DDS job factory for creating DdsGenerateJob instances.
//!
//! The factory pattern encapsulates the complex dependency wiring needed to create
//! `DdsGenerateJob` instances.
//!
//! # HTTP Concurrency
//!
//! The factory creates a **shared HTTP semaphore** that is passed to all jobs.
//! This ensures that regardless of how many tiles are downloading concurrently,
//! the total HTTP requests to the imagery provider stay within bounds.
//!
//! # Example
//!
//! ```ignore
//! use xearthlayer::jobs::{DdsJobFactory, DefaultDdsJobFactory};
//!
//! // Create factory once at startup with all dependencies
//! let factory = DefaultDdsJobFactory::with_config(
//!     provider, encoder, memory_cache, dds_disk_cache, disk_cache, executor,
//!     download_config,
//! );
//!
//! // Use factory to create jobs without knowing dependency details
//! // All jobs share the same HTTP semaphore for concurrency control
//! let job = factory.create_job(tile, Priority::PREFETCH, None);
//! ```

use crate::coord::TileCoord;
use crate::executor::{
    BlockingExecutor, ChunkProvider, DdsDiskCache, DiskCache, DownloadConfig, MemoryCache,
    TextureEncoderAsync,
};
use crate::executor::{Job, Priority};
use crate::jobs::DdsGenerateJob;
use std::sync::Arc;

/// Factory trait for creating DDS generation jobs.
///
/// This trait abstracts the creation of `DdsGenerateJob` instances, allowing
/// tasks to spawn child jobs without needing to know about the complex
/// dependencies (provider, encoder, caches, executor).
///
/// # Why Factory Pattern?
///
/// 1. **Encapsulation**: Tasks don't need to hold all DDS job dependencies
/// 2. **Testability**: Mock factories can create test jobs
/// 3. **Reusability**: Factory can be shared across multiple parent jobs
/// 4. **Single wiring point**: Dependencies are configured once at startup
pub trait DdsJobFactory: Send + Sync + 'static {
    /// Creates a new DDS generation job for the given tile.
    ///
    /// # Arguments
    ///
    /// * `tile` - The tile coordinates to generate
    /// * `priority` - Priority for the job (affects scheduling order)
    /// * `deadline` - When the requester stops waiting, for a tile X-Plane
    ///   waits for (`JobRequest::deadline`); its stalled chunk downloads
    ///   are hedged while it is ahead (#491)
    ///
    /// # Returns
    ///
    /// A boxed Job that can be submitted to the executor.
    fn create_job(
        &self,
        tile: TileCoord,
        priority: Priority,
        deadline: Option<tokio::time::Instant>,
    ) -> Box<dyn Job>;
}

/// Default factory implementation that creates `DdsGenerateJob` instances.
///
/// This factory holds all the dependencies needed to create a complete
/// DDS generation job: provider for downloads, encoder for compression,
/// caches for storage, executor for blocking operations, and the shared
/// HTTP semaphore for concurrency control.
///
/// # HTTP Concurrency Control
///
/// The factory creates a single `DownloadConfig` with a shared HTTP semaphore.
/// All jobs created by this factory share this semaphore, ensuring total
/// concurrent HTTP requests stay within bounds regardless of how many tiles
/// are being processed.
///
/// # Type Parameters
///
/// * `P` - Chunk provider for downloading satellite imagery
/// * `E` - Texture encoder for DDS compression
/// * `M` - Memory cache for storing completed tiles
/// * `D` - Disk cache for storing individual chunks
/// * `X` - Blocking executor for CPU-bound operations
pub struct DefaultDdsJobFactory<P, E, M, DD, D, X>
where
    P: ChunkProvider,
    E: TextureEncoderAsync,
    M: MemoryCache,
    DD: DdsDiskCache,
    D: DiskCache,
    X: BlockingExecutor,
{
    /// Chunk provider for downloading satellite imagery
    provider: Arc<P>,

    /// Texture encoder for DDS compression
    encoder: Arc<E>,

    /// Memory cache for storing completed DDS tiles
    memory_cache: Arc<M>,

    /// DDS disk cache for persistent tile storage
    dds_disk_cache: Arc<DD>,

    /// Disk cache for storing individual chunks
    disk_cache: Arc<D>,

    /// Executor for CPU-bound blocking operations
    executor: Arc<X>,

    /// Shared download configuration with HTTP semaphore
    download_config: DownloadConfig,

    /// Whether jobs re-check the cache when they start (prefetch lane, #296)
    probe_cache: bool,

    /// Idle CPU permits each job's build may borrow for helpers (#450)
    build_helpers: usize,
}

impl<P, E, M, DD, D, X> DefaultDdsJobFactory<P, E, M, DD, D, X>
where
    P: ChunkProvider,
    E: TextureEncoderAsync,
    M: MemoryCache,
    DD: DdsDiskCache,
    D: DiskCache,
    X: BlockingExecutor,
{
    /// Creates a factory whose jobs download with `download_config`: its
    /// timeout, retries and HTTP semaphore, shared by every job.
    #[allow(clippy::too_many_arguments)]
    pub fn with_config(
        provider: Arc<P>,
        encoder: Arc<E>,
        memory_cache: Arc<M>,
        dds_disk_cache: Arc<DD>,
        disk_cache: Arc<D>,
        executor: Arc<X>,
        download_config: DownloadConfig,
    ) -> Self {
        Self {
            provider,
            encoder,
            memory_cache,
            dds_disk_cache,
            disk_cache,
            executor,
            download_config,
            probe_cache: false,
            build_helpers: 0,
        }
    }

    /// Lets every job's build borrow up to `helpers` idle CPU permits of
    /// its lane (#450). Only the demand lane does.
    pub fn with_build_helpers(mut self, helpers: usize) -> Self {
        self.build_helpers = helpers;
        self
    }

    /// The helpers each job's build may borrow.
    #[cfg(test)]
    pub(crate) fn build_helpers(&self) -> usize {
        self.build_helpers
    }

    /// Makes every job re-check the cache when it starts, so a tile cached
    /// while the job waited is skipped. Only the prefetch lane wants this.
    pub fn with_cache_probe(mut self) -> Self {
        self.probe_cache = true;
        self
    }

    /// The download configuration these jobs are built with.
    ///
    /// Exposed so the wiring from `executor.request_timeout_secs` and
    /// `executor.max_retries` down to the jobs is assertable (#249).
    pub fn download_config(&self) -> &DownloadConfig {
        &self.download_config
    }

    /// The encoder these jobs encode with.
    ///
    /// Exposed to tests so each lane's encoder is assertable: with the GPU,
    /// the prefetch lane's sends on the prefetch channel (#421).
    #[cfg(test)]
    pub(crate) fn encoder(&self) -> &Arc<E> {
        &self.encoder
    }
}

impl<P, E, M, DD, D, X> DdsJobFactory for DefaultDdsJobFactory<P, E, M, DD, D, X>
where
    P: ChunkProvider,
    E: TextureEncoderAsync,
    M: MemoryCache,
    DD: DdsDiskCache,
    D: DiskCache,
    X: BlockingExecutor,
{
    fn create_job(
        &self,
        tile: TileCoord,
        priority: Priority,
        deadline: Option<tokio::time::Instant>,
    ) -> Box<dyn Job> {
        let job = self.dds_job(tile, priority, deadline);
        if self.probe_cache {
            Box::new(job.with_cache_probe())
        } else {
            Box::new(job)
        }
    }
}

impl<P, E, M, DD, D, X> DefaultDdsJobFactory<P, E, M, DD, D, X>
where
    P: ChunkProvider,
    E: TextureEncoderAsync,
    M: MemoryCache,
    DD: DdsDiskCache,
    D: DiskCache,
    X: BlockingExecutor,
{
    /// The tile's job as this factory configures it: its deadline when it
    /// has one and the build helpers it lends. `create_job` boxes it, after
    /// the cache probe when the factory has one.
    fn dds_job(
        &self,
        tile: TileCoord,
        priority: Priority,
        deadline: Option<tokio::time::Instant>,
    ) -> DdsGenerateJob<P, E, M, DD, D, X> {
        let mut job = DdsGenerateJob::new(
            tile,
            priority,
            Arc::clone(&self.provider),
            Arc::clone(&self.encoder),
            Arc::clone(&self.memory_cache),
            Arc::clone(&self.dds_disk_cache),
            Arc::clone(&self.disk_cache),
            Arc::clone(&self.executor),
            self.download_config.clone(), // Clone shares the Arc<Semaphore>
        );
        if let Some(deadline) = deadline {
            job = job.with_deadline(deadline);
        }
        job.with_build_helpers(self.build_helpers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mock factory for testing that creates minimal test jobs.
    struct MockDdsJobFactory {
        jobs_created: std::sync::atomic::AtomicUsize,
    }

    impl MockDdsJobFactory {
        fn new() -> Self {
            Self {
                jobs_created: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn jobs_created(&self) -> usize {
            self.jobs_created.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// Minimal test job that does nothing
    struct MockJob {
        id: crate::executor::JobId,
        priority: Priority,
    }

    impl Job for MockJob {
        fn id(&self) -> crate::executor::JobId {
            self.id.clone()
        }

        fn name(&self) -> &str {
            "MockDdsGenerate"
        }

        fn error_policy(&self) -> crate::executor::ErrorPolicy {
            crate::executor::ErrorPolicy::FailFast
        }

        fn priority(&self) -> Priority {
            self.priority
        }

        fn create_tasks(&self) -> Vec<Box<dyn crate::executor::Task>> {
            vec![] // No tasks - this is just for testing factory pattern
        }
    }

    impl DdsJobFactory for MockDdsJobFactory {
        fn create_job(
            &self,
            tile: TileCoord,
            priority: Priority,
            _deadline: Option<tokio::time::Instant>,
        ) -> Box<dyn Job> {
            self.jobs_created
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::new(MockJob {
                id: crate::executor::JobId::new(format!(
                    "mock-dds-{}_{}_ZL{}",
                    tile.row, tile.col, tile.zoom
                )),
                priority,
            })
        }
    }

    #[test]
    fn test_mock_factory_creates_jobs() {
        let factory = MockDdsJobFactory::new();

        let tile = TileCoord {
            row: 100,
            col: 200,
            zoom: 14,
        };

        let job = factory.create_job(tile, Priority::PREFETCH, None);

        assert_eq!(job.name(), "MockDdsGenerate");
        assert_eq!(job.priority(), Priority::PREFETCH);
        assert_eq!(factory.jobs_created(), 1);
    }

    #[test]
    fn test_mock_factory_creates_multiple_jobs() {
        let factory = MockDdsJobFactory::new();

        for i in 0..10 {
            let tile = TileCoord {
                row: i,
                col: i * 2,
                zoom: 14,
            };
            factory.create_job(tile, Priority::PREFETCH, None);
        }

        assert_eq!(factory.jobs_created(), 10);
    }

    #[test]
    fn test_job_id_contains_tile_coords() {
        let factory = MockDdsJobFactory::new();

        let tile = TileCoord {
            row: 12345,
            col: 67890,
            zoom: 16,
        };

        let job = factory.create_job(tile, Priority::ON_DEMAND, None);

        let id = job.id();
        assert!(id.as_str().contains("12345"), "Job ID should contain row");
        assert!(id.as_str().contains("67890"), "Job ID should contain col");
        assert!(id.as_str().contains("16"), "Job ID should contain zoom");
    }

    #[test]
    fn test_job_priority_propagation() {
        let factory = MockDdsJobFactory::new();

        let tile = TileCoord {
            row: 1,
            col: 1,
            zoom: 10,
        };

        let prefetch_job = factory.create_job(tile, Priority::PREFETCH, None);
        assert_eq!(prefetch_job.priority(), Priority::PREFETCH);

        let on_demand_job = factory.create_job(tile, Priority::ON_DEMAND, None);
        assert_eq!(on_demand_job.priority(), Priority::ON_DEMAND);

        let housekeeping_job = factory.create_job(tile, Priority::HOUSEKEEPING, None);
        assert_eq!(housekeeping_job.priority(), Priority::HOUSEKEEPING);
    }

    // ------------------------------------------------------------------
    // The build helpers reach the build task (#450)
    // ------------------------------------------------------------------

    use crate::executor::{
        encode_canvas, EncodedTile, ExecutorError, ResourcePoolConfig, ResourcePools, TaskContext,
        TaskOutput, TaskResult, TextureEncodeError, TileBuild,
    };
    use crate::jobs::dds_generate::tests::{
        StubDdsDisk, StubDisk, StubExecutor, StubMemory, StubProvider,
    };
    use crate::tasks::chunk_image::test_chunks::jpeg;
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    /// Records how many helpers `encode_tile` was lent, then encodes as the
    /// default does.
    struct HelperProbe {
        lent: Mutex<Option<usize>>,
    }
    impl TextureEncoderAsync for HelperProbe {
        fn encode_blocking(&self, _image: image::RgbaImage) -> Result<Vec<u8>, TextureEncodeError> {
            Ok(vec![0u8; 128])
        }
        fn uses_build_helpers(&self) -> bool {
            true
        }
        async fn encode_tile<X: BlockingExecutor>(
            self: &Arc<Self>,
            tile: TileBuild,
            cancel: &CancellationToken,
            blocking: &X,
        ) -> Result<Result<EncodedTile, TextureEncodeError>, ExecutorError> {
            *self.lent.lock().unwrap() = Some(tile.helpers.len());
            encode_canvas(self, tile, cancel, blocking).await
        }
    }

    /// Runs the build task of a job the factory made (`helpers` as given,
    /// or the factory's default when `None`) on a lane with eight idle CPU
    /// permits and returns how many helpers the encoder was lent.
    async fn helpers_lent_to_a_factory_job(helpers: Option<usize>) -> usize {
        let probe = Arc::new(HelperProbe {
            lent: Mutex::new(None),
        });
        let mut factory = DefaultDdsJobFactory::with_config(
            Arc::new(StubProvider),
            Arc::clone(&probe),
            Arc::new(StubMemory),
            Arc::new(StubDdsDisk),
            Arc::new(StubDisk),
            Arc::new(StubExecutor),
            DownloadConfig::default(),
        );
        if let Some(helpers) = helpers {
            factory = factory.with_build_helpers(helpers);
        }
        let tile = TileCoord {
            row: 100,
            col: 200,
            zoom: 15,
        };
        let job = factory.create_job(tile, Priority::ON_DEMAND, None);
        let build = job.create_tasks().pop().expect("the build task is last");
        assert_eq!(build.name(), "BuildAndCacheDds");

        let mut chunks = crate::executor::ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                chunks.add_success(row, col, jpeg());
            }
        }
        let pools = Arc::new(ResourcePools::new(ResourcePoolConfig::new(1, 1, 8)));
        let mut ctx = TaskContext::new(
            crate::executor::JobId::new("factory-test"),
            CancellationToken::new(),
        )
        .with_resource_pools(pools);
        let mut output = TaskOutput::new();
        output.set("chunks", chunks);
        ctx.add_task_output("DownloadChunks".to_string(), output);

        let result = build.execute(&mut ctx).await;
        assert!(
            matches!(result, TaskResult::SuccessWithOutput(_)),
            "got {result:?}"
        );
        let lent = probe.lent.lock().unwrap().expect("the build encoded");
        lent
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_factory_job_lends_its_build_the_configured_helpers() {
        assert_eq!(helpers_lent_to_a_factory_job(Some(3)).await, 3);
        assert_eq!(
            helpers_lent_to_a_factory_job(None).await,
            0,
            "a factory not told to lend lends none (the prefetch lane)"
        );
    }

    fn stub_factory() -> DefaultDdsJobFactory<
        StubProvider,
        HelperProbe,
        StubMemory,
        StubDdsDisk,
        StubDisk,
        StubExecutor,
    > {
        DefaultDdsJobFactory::with_config(
            Arc::new(StubProvider),
            Arc::new(HelperProbe {
                lent: Mutex::new(None),
            }),
            Arc::new(StubMemory),
            Arc::new(StubDdsDisk),
            Arc::new(StubDisk),
            Arc::new(StubExecutor),
            DownloadConfig::default(),
        )
    }

    #[test]
    fn a_factory_gives_its_jobs_the_configured_helpers() {
        let tile = TileCoord {
            row: 100,
            col: 200,
            zoom: 15,
        };

        let configured =
            stub_factory()
                .with_build_helpers(3)
                .dds_job(tile, Priority::ON_DEMAND, None);
        let unset = stub_factory().dds_job(tile, Priority::PREFETCH, None);

        assert_eq!(configured.build_helpers(), 3);
        assert_eq!(unset.build_helpers(), 0);
    }
}
