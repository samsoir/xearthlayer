//! Combined build and cache DDS task implementation.
//!
//! [`BuildAndCacheDdsTask`] combines the assembly, encoding, and caching stages
//! into a single sequential task for optimal performance.
//!
//! # Resource Type
//!
//! This task uses `ResourceType::CPU` since both image assembly and DDS encoding
//! are CPU-bound operations.
//!
//! # Input
//!
//! Reads `TaskOutput` key "chunks" containing `ChunkResults` from DownloadChunksTask.
//!
//! # Output
//!
//! Returns the DDS data via `TaskOutput` key "dds_data" (`Vec<u8>`), and
//! under [`OUTPUT_KEY_MISSING_IMAGERY`] whether the tile lacks imagery the
//! provider has (#523): whether it is not whole, the rule that also decides
//! its cache writes (#541).
//! Cache write is fire-and-forget (spawned async task).

use super::download_chunks::OUTPUT_KEY_CHUNKS;
use super::tile_chunks::TileChunks;
use crate::coord::TileCoord;
use crate::dds::ChunkRowSource;
use crate::executor::{
    BlockingExecutor, ChunkResults, DdsDiskCache, DiskCache, MemoryCache, ResourceType, Task,
    TaskContext, TaskError, TaskOutput, TaskResult, TextureEncoderAsync, TileBuild,
    OUTPUT_KEY_MISSING_IMAGERY,
};
use crate::metrics::{EncodeGuard, MetricsClient, OptionalMetrics};
use bytes::Bytes;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tracing::Instrument;
use tracing::{debug, warn};

/// CPU permits a demand tile's build may borrow for helper threads when its
/// lane has them idle (#450): a lone tile's build gets five threads. The
/// gain flattens after four helpers (16 chunk rows, and the copy and
/// levels 7 to 12 stay on the owner). The prefetch lane lends none.
pub const DEMAND_BUILD_HELPERS: usize = 4;

/// Task that builds a DDS texture from downloaded chunks and caches it.
///
/// This task combines two sequential operations:
/// 1. Build the DDS from the chunks a chunk row at a time through the encode port (#449)
/// 2. Spawn fire-and-forget cache writes (non-blocking)
///
/// # Whole tiles
///
/// Only a whole tile is cached ([`TileChunks::is_whole`]): every chunk the
/// provider has imagery for downloaded (or came from the chunk cache) and
/// decoded to a 256x256 image. A chunk the provider answered 404 for has no
/// imagery (#301): it is magenta in the tile, cached and served again as it
/// will always be (#541). Any other tile has magenta squares where the
/// provider has imagery; it is served to X-Plane so the sim does not stall,
/// but never remembered (#180, #388). A chunk that arrived but is not a
/// usable image is also discarded from the chunk cache, so the next request
/// downloads it (#388).
///
/// # Cancellation
///
/// A job cancelled while its encode runs (a FUSE timeout or its error
/// policy) still caches the encoded tile, then returns `Cancelled`: the work
/// is paid for, and the next request for the tile becomes a cache hit. A
/// cancel by executor shutdown caches nothing. A tile that is not whole is
/// never cached, cancelled or not (#180, #385, #541). A job's cancel lets the build
/// finish; only the executor's shutdown stops it, between chunk rows (#449).
///
/// With the GPU encoder the encode is awaited, not waited for on a blocking
/// thread (#422), and the job's token goes with the tile: a job cancelled
/// before the GPU starts its tile returns `Cancelled` at once, with its CPU
/// permit, and the tile is not encoded, as it is not paid for yet. A tile
/// the GPU has started is waited for and cached as above.
///
/// # Inputs
///
/// - Key: "chunks" (from DownloadChunksTask)
/// - Type: `ChunkResults`
///
/// # Outputs
///
/// - Key: "dds_data"
/// - Type: `Vec<u8>` - The encoded DDS data
///
/// The DDS data is returned directly to avoid cache read race conditions
/// with eventual consistency caches like moka.
pub struct BuildAndCacheDdsTask<E, M, DD, D, X>
where
    E: TextureEncoderAsync,
    M: MemoryCache,
    DD: DdsDiskCache,
    D: DiskCache,
    X: BlockingExecutor,
{
    /// Tile coordinates
    tile: TileCoord,

    /// Texture encoder for DDS compression
    encoder: Arc<E>,

    /// Memory cache for storing completed DDS tiles
    memory_cache: Arc<M>,

    /// DDS disk cache for persistent tile storage
    dds_disk_cache: Arc<DD>,

    /// Chunk disk cache, from which unusable chunks are discarded
    chunk_cache: Arc<D>,

    /// Executor for CPU-bound blocking operations
    executor: Arc<X>,

    /// Idle CPU permits this task borrows for its build's helpers (#450):
    /// `DEMAND_BUILD_HELPERS` on the demand lane, 0 on the prefetch lane.
    build_helpers: usize,
}

impl<E, M, DD, D, X> BuildAndCacheDdsTask<E, M, DD, D, X>
where
    E: TextureEncoderAsync,
    M: MemoryCache,
    DD: DdsDiskCache,
    D: DiskCache,
    X: BlockingExecutor,
{
    /// Creates a new build and cache DDS task.
    ///
    /// # Arguments
    ///
    /// * `tile` - Tile coordinates
    /// * `encoder` - Texture encoder for DDS compression
    /// * `memory_cache` - Memory cache to write completed tiles
    /// * `dds_disk_cache` - DDS disk cache for persistent storage
    /// * `chunk_cache` - Chunk disk cache, from which chunks that are not
    ///   usable images are discarded (#388)
    /// * `executor` - Executor for blocking operations (spawn_blocking)
    pub fn new(
        tile: TileCoord,
        encoder: Arc<E>,
        memory_cache: Arc<M>,
        dds_disk_cache: Arc<DD>,
        chunk_cache: Arc<D>,
        executor: Arc<X>,
    ) -> Self {
        Self {
            tile,
            encoder,
            memory_cache,
            dds_disk_cache,
            chunk_cache,
            executor,
            build_helpers: 0,
        }
    }

    /// Lets the build borrow up to `helpers` idle CPU permits of its lane
    /// for helper threads (#450).
    pub fn with_build_helpers(mut self, helpers: usize) -> Self {
        self.build_helpers = helpers;
        self
    }

    /// Spawns the fire-and-forget memory and DDS disk cache writes of an
    /// encoded tile. Each spawn clones a refcount of `dds_data`, not the
    /// tile (#237).
    fn spawn_cache_writes(&self, dds_data: &Bytes, metrics: &Option<MetricsClient>) {
        // Memory cache write. Spawned so the job's completion does not wait
        // on it, and to avoid race conditions with eventual consistency
        // caches.
        //
        // Instrumented with mem_cache_write_started/completed (mirroring
        // the DDS-disk spawn below) so this backlog is visible as
        // mem_cache_writes_active — previously this spawn emitted no
        // start/complete pair at all, only a size gauge that only moves
        // after `cache.put()` completes. See issue #209.
        let cache = Arc::clone(&self.memory_cache);
        let tile = self.tile;
        let data = dds_data.clone();
        let metrics_for_mem = metrics.clone();
        tokio::spawn(async move {
            write_tile_to_memory(&*cache, tile, data, &metrics_for_mem).await;
        });

        // DDS disk cache write. Persists the encoded DDS tile to disk so it
        // can be served without re-encoding after memory eviction.
        let dds_disk = Arc::clone(&self.dds_disk_cache);
        let data = dds_data.clone();
        let metrics_for_dds = metrics.clone();
        tokio::spawn(async move {
            write_tile_to_dds_disk(&*dds_disk, tile, data, &metrics_for_dds).await;
        });
    }

    /// Logs that a whole tile's cache writes are about to be spawned.
    fn log_cache_write(
        &self,
        job_id: &crate::executor::JobId,
        dds_size: usize,
        cancelled: bool,
        failure_count: usize,
    ) {
        debug!(
            job_id = %job_id,
            tile = ?self.tile,
            size_bytes = dds_size,
            cancelled = cancelled,
            // A whole tile's failures are all 404s.
            no_imagery_count = failure_count,
            "DDS encoding complete, spawning cache write"
        );
    }

    /// Spawns the fire-and-forget discard of `rejected` chunks from the chunk
    /// cache, so the next request for the tile downloads them (#388).
    ///
    /// Every rejected chunk is discarded, whether it was read from the chunk
    /// cache or just downloaded, so where each chunk came from need not be
    /// tracked: a downloaded chunk that passed the header check but fails to
    /// decode was written to the chunk cache too, and discarding a chunk
    /// that is not cached does nothing. A downloaded chunk's own write is
    /// spawned as well and may land after its discard; the entry is then
    /// rejected and discarded on its next read instead.
    fn spawn_chunk_discards(&self, rejected: Vec<(u8, u8)>) {
        if rejected.is_empty() {
            return;
        }
        let chunk_cache = Arc::clone(&self.chunk_cache);
        let tile = self.tile;
        tokio::spawn(async move {
            for (chunk_row, chunk_col) in rejected {
                chunk_cache
                    .discard(tile.row, tile.col, tile.zoom, chunk_row, chunk_col)
                    .await;
            }
        });
    }
}

impl<E, M, DD, D, X> Task for BuildAndCacheDdsTask<E, M, DD, D, X>
where
    E: TextureEncoderAsync,
    M: MemoryCache,
    DD: DdsDiskCache,
    D: DiskCache,
    X: BlockingExecutor,
{
    fn name(&self) -> &str {
        "BuildAndCacheDds"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::CPU
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a mut TaskContext,
    ) -> Pin<Box<dyn Future<Output = TaskResult> + Send + 'a>> {
        let span = tracing::debug_span!(
            target: "profiling",
            "build_and_cache_dds",
            tile_row = self.tile.row,
            tile_col = self.tile.col,
            tile_zoom = self.tile.zoom,
        );
        Box::pin(
            async move {
                if crate::tasks::cached_tile_probe::tile_already_cached(ctx) {
                    return TaskResult::Success;
                }

                // Nothing is paid for yet: a job cancelled before its build
                // starts is not built.
                if ctx.is_cancelled() {
                    return TaskResult::Cancelled;
                }

                let job_id = ctx.job_id();
                let metrics = ctx.metrics_clone();

                // The chunks are taken out of the previous task's output
                // (#444); each chunk row's bodies are freed as that row is
                // decoded (#449). This task is never retried.
                let chunks: ChunkResults =
                    match ctx.take_output("DownloadChunks", OUTPUT_KEY_CHUNKS) {
                        Some(c) => c,
                        None => {
                            return TaskResult::Failed(TaskError::missing_input("chunks"));
                        }
                    };
                let success_count = chunks.success_count();
                let failure_count = chunks.failure_count();
                let source = Arc::new(TileChunks::new(chunks));

                // Idle CPU permits for helper threads (#450): never waited
                // for, and only for an encoder that puts them to work, on
                // the chunk-row build or on a GPU tile's canvas (#475).
                let helpers = if self.build_helpers > 0 && self.encoder.uses_build_helpers() {
                    ctx.try_borrow_cpu(self.build_helpers)
                } else {
                    Vec::new()
                };

                debug!(
                    job_id = %job_id,
                    tile = ?self.tile,
                    success_count = success_count,
                    failure_count = failure_count,
                    helpers = helpers.len(),
                    "Starting tile build"
                );

                // The guard ends the build in `encodes_active` on every way
                // out, and only a completed build counts as one (#385).
                let encode = EncodeGuard::start(&metrics);
                let build = TileBuild {
                    source: Arc::clone(&source) as Arc<dyn ChunkRowSource>,
                    helpers,
                    stop: ctx.shutdown_token().clone(),
                };
                // A job's cancel lets the build finish, so a complete tile
                // is cached (#385); only the executor's shutdown stops it,
                // between chunk rows (#449). A tile sent to a GPU is
                // awaited, no thread parked (#422).
                let result = self
                    .encoder
                    .encode_tile(build, ctx.cancellation_token(), self.executor.as_ref())
                    .await;

                // Unusable chunks leave the chunk cache whatever becomes of
                // this job: kept, they would rebuild the same magenta
                // squares on every request (#388).
                let rejected = source.rejected();
                let rejected_count = rejected.len();
                // Whether the tile is whole, the one statement of it
                // (`TileChunks::is_whole`): every chunk the provider has
                // imagery for downloaded and decoded. It decides both the
                // cache writes below (#180, #388, #541) and what X-Plane is
                // told (#523).
                let whole = source.is_whole();
                self.spawn_chunk_discards(rejected);

                let (answer, dds_data) = match result {
                    Ok(Ok(tile)) => {
                        metrics.assembly_completed(tile.decode.as_micros() as u64);
                        encode.completed(tile.dds.len() as u64, tile.encode.as_micros() as u64);
                        // Bytes::from adopts the encoder's allocation (O(1)),
                        // so the cache spawns clone a refcount (#237).
                        (EncodeAnswer::Encoded, Bytes::from(tile.dds))
                    }
                    Ok(Err(e)) => (EncodeAnswer::EncoderFailed(e.message), Bytes::new()),
                    Err(e) => (EncodeAnswer::ExecutorFailed(e.to_string()), Bytes::new()),
                };

                let dds_size = dds_data.len();

                // The job may have been cancelled while the encode ran: by a
                // FUSE timeout, its error policy, or the executor shutting
                // down. The job's cancel is read before the shutdown (see
                // `TaskContext::is_shutting_down`).
                let cancelled = ctx.is_cancelled();
                let state = BuildState { whole, cancelled };

                match build_end(&answer, state, || ctx.is_shutting_down()) {
                    BuildEnd::Failed(message) => TaskResult::Failed(TaskError::new(message)),
                    BuildEnd::Cancelled { cache } => {
                        if cache {
                            self.log_cache_write(job_id, dds_size, cancelled, failure_count);
                            self.spawn_cache_writes(&dds_data, &metrics);
                        } else if whole && matches!(answer, EncodeAnswer::Encoded) {
                            debug!(
                                job_id = %job_id,
                                tile = ?self.tile,
                                "Executor shutting down; encoded tile not cached"
                            );
                        }
                        TaskResult::Cancelled
                    }
                    BuildEnd::Served {
                        cache,
                        missing_imagery,
                    } => {
                        if cache {
                            self.log_cache_write(job_id, dds_size, cancelled, failure_count);
                            self.spawn_cache_writes(&dds_data, &metrics);
                        } else {
                            warn!(
                                job_id = %job_id,
                                tile = ?self.tile,
                                success_count = success_count,
                                failure_count = failure_count,
                                rejected_count = rejected_count,
                                size_bytes = dds_size,
                                "Tile incomplete; serving DDS to X-Plane but skipping cache writes"
                            );
                        }

                        debug!(
                            job_id = %job_id,
                            tile = ?self.tile,
                            size_bytes = dds_size,
                            "DDS tile complete"
                        );

                        // Return DDS data directly to avoid cache read race
                        // conditions
                        let mut output = TaskOutput::new();
                        output.set("dds_data", dds_data);
                        output.set(OUTPUT_KEY_MISSING_IMAGERY, missing_imagery);
                        TaskResult::SuccessWithOutput(output)
                    }
                }
            }
            .instrument(span),
        )
    }
}

/// Writes an encoded tile to the memory cache, reporting the write's start
/// and end, so a backlog of them shows as `mem_cache_writes_active` (#209).
async fn write_tile_to_memory<M: MemoryCache>(
    cache: &M,
    tile: TileCoord,
    data: Bytes,
    metrics: &Option<MetricsClient>,
) {
    metrics.mem_cache_write_started();

    cache.put(tile.row, tile.col, tile.zoom, data).await;

    metrics.mem_cache_write_completed();

    debug!(
        tile = ?tile,
        "Memory cache write complete (async)"
    );
}

/// Writes an encoded tile to the DDS disk cache, reporting the write's start
/// and its bytes under the cache's tier.
async fn write_tile_to_dds_disk<DD: DdsDiskCache>(
    cache: &DD,
    tile: TileCoord,
    data: Bytes,
    metrics: &Option<MetricsClient>,
) {
    let bytes = data.len() as u64;
    metrics.disk_write_started();

    cache.put(tile.row, tile.col, tile.zoom, data).await;

    metrics.disk_write_completed(bytes, DD::TIER);

    debug!(
        tile = ?tile,
        "DDS disk cache write complete (async)"
    );
}

/// How the encoder answered a tile's build, its bytes kept aside.
pub(crate) enum EncodeAnswer {
    /// The tile was encoded.
    Encoded,
    /// The encoder refused the tile, with its message.
    EncoderFailed(String),
    /// The blocking executor failed the encode (a panic, say), with its
    /// message.
    ExecutorFailed(String),
}

/// What the task knows once its encoder has answered.
#[derive(Clone, Copy)]
pub(crate) struct BuildState {
    /// The tile is whole ([`TileChunks::is_whole`]).
    pub whole: bool,
    /// The job's token is cancelled.
    pub cancelled: bool,
}

/// What the task does with a built tile and what it returns.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BuildEnd {
    /// Return the tile to X-Plane, writing it to the memory and DDS disk
    /// caches when `cache`; `missing_imagery` is what X-Plane is told.
    Served { cache: bool, missing_imagery: bool },
    /// Return `Cancelled`, writing the tile to the caches first when `cache`.
    Cancelled { cache: bool },
    /// Fail the task with this message.
    Failed(String),
}

/// What the task writes and returns once its encoder has answered
/// (#180, #385, #388, #446, #523, #541).
///
/// Only a whole tile is cached: a tile built with a chunk that failed for a
/// reason that may clear (a timeout, a 5xx, the transport) or did not decode
/// has magenta squares where the provider has imagery, indistinguishable
/// from a good tile once persisted, and would never be fetched again. It is
/// still served to X-Plane, so the sim does not stall (#180, #388). A chunk
/// the provider answered 404 for has no imagery to fetch (#301): a tile
/// missing only such chunks is as whole as it will ever be, and is cached
/// like a complete one (#541).
///
/// A job cancelled while its encode ran (a FUSE timeout, its error policy)
/// still caches a whole tile before the cancel is honoured: it is paid for,
/// and the next request for it is a cache hit (#385). Not when the cancel is
/// the executor's shutdown. A shutdown that has not yet reached the job's
/// token does not stop the writes.
///
/// An encode that failed under a cancel or a shutdown is a cancel, never a
/// failure: a shutdown stops the build before it cancels the job. Otherwise
/// the failure carries one prefix (#446).
///
/// `shutting_down` (whether the executor is shutting down) is read only
/// where it decides: a whole tile whose job is cancelled, and an encode
/// that failed with its job not cancelled.
pub(crate) fn build_end(
    answer: &EncodeAnswer,
    state: BuildState,
    shutting_down: impl Fn() -> bool,
) -> BuildEnd {
    match answer {
        EncodeAnswer::Encoded if state.cancelled => BuildEnd::Cancelled {
            cache: state.whole && !shutting_down(),
        },
        EncodeAnswer::Encoded => BuildEnd::Served {
            cache: state.whole,
            missing_imagery: !state.whole,
        },
        _ if state.cancelled || shutting_down() => BuildEnd::Cancelled { cache: false },
        EncodeAnswer::EncoderFailed(message) => {
            BuildEnd::Failed(format!("Encoding failed: {message}"))
        }
        EncodeAnswer::ExecutorFailed(message) => {
            BuildEnd::Failed(format!("Encode task failed: {message}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::{ExecutorError, JobId, TextureEncodeError};
    use crate::tasks::chunk_image::test_chunks::{encoded, error_page, jpeg};
    use image::ImageFormat;
    use image::RgbaImage;
    use std::time::Duration;
    use std::time::Instant;
    use tokio::sync::mpsc::error::TryRecvError;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
    use tokio_util::sync::CancellationToken;

    use crate::dds::{DdsEncoder, DdsFormat};
    use crate::tasks::tile_chunks::reference::{corpus_chunks, reference_canvas};

    /// The DDS the old path made: the reference assembly, then the encoder.
    fn whole_image_dds(chunks: &ChunkResults) -> Vec<u8> {
        DdsEncoder::new(DdsFormat::BC1)
            .encode(reference_canvas(chunks).0)
            .unwrap()
    }

    fn dds_of(result: TaskResult) -> Bytes {
        let TaskResult::SuccessWithOutput(output) = result else {
            panic!("the build did not succeed");
        };
        output.get::<Bytes>("dds_data").cloned().expect("dds_data")
    }

    /// The corpus tile (usable, damaged and wrong-sized chunks, failed
    /// downloads): the old path's bytes, its rejects discarded in order.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn the_build_writes_the_old_paths_bytes() {
        let chunks = corpus_chunks();
        let want = whole_image_dds(&chunks);
        let (_, want_rejected) = reference_canvas(&chunks);
        let (task, _mem, _disk, mut discards, mut ctx) = make_task_with_discards(
            chunks,
            DdsEncoder::new(DdsFormat::BC1),
            InlineBlockingExecutor,
            CancellationToken::new(),
        );
        let dds = dds_of(task.execute(&mut ctx).await);
        assert!(
            dds.as_ref() == want.as_slice(),
            "bytes differ from the old path"
        );
        assert_eq!(discards_within(&mut discards).await, want_rejected);
    }

    #[tokio::test]
    async fn an_all_magenta_tile_is_built_served_and_not_cached() {
        let mut chunks = ChunkResults::new();
        for index in 0..256u32 {
            chunks.add_failure((index / 16) as u8, (index % 16) as u8, 3, "network".into());
        }
        let want = whole_image_dds(&chunks);
        let (task, mem, disk, mut ctx) = make_task(
            chunks,
            DdsEncoder::new(DdsFormat::BC1),
            InlineBlockingExecutor,
            CancellationToken::new(),
        );
        let dds = dds_of(task.execute(&mut ctx).await);
        assert!(dds.as_ref() == want.as_slice());
        assert_nothing_written(task, mem, disk);
    }

    /// The executor's shutdown stops the build before the job's own token
    /// is cancelled: the task reports Cancelled, never Failed, and caches
    /// nothing (#449).
    #[tokio::test]
    async fn a_shutdown_stops_the_build_and_caches_nothing() {
        let (task, mem, disk, ctx) = make_task(
            complete_chunks(),
            DdsEncoder::new(DdsFormat::BC1),
            InlineBlockingExecutor,
            CancellationToken::new(),
        );
        let shutdown = CancellationToken::new();
        let mut ctx = ctx.with_executor_shutdown(shutdown.clone());
        shutdown.cancel();
        assert!(matches!(
            task.execute(&mut ctx).await,
            TaskResult::Cancelled
        ));
        assert_nothing_written(task, mem, disk);
    }

    #[test]
    fn test_task_name() {
        let (task, _mem_rx, _disk_rx, _ctx) = make_task_with_chunks(ChunkResults::new());
        assert_eq!(task.name(), "BuildAndCacheDds");
    }

    // ------------------------------------------------------------------
    // How a build ends once its encoder has answered (#180, #385, #541)
    // ------------------------------------------------------------------

    /// A tile `whole` or not, its job `cancelled` or not, the executor
    /// `shutting_down` or not.
    fn state(whole: bool, cancelled: bool, shutting_down: bool) -> (BuildState, bool) {
        (BuildState { whole, cancelled }, shutting_down)
    }

    fn end(answer: &EncodeAnswer, (state, shutting_down): (BuildState, bool)) -> BuildEnd {
        build_end(answer, state, || shutting_down)
    }

    /// Whether the executor is shutting down is read only where it decides:
    /// not for a tile that is not whole and whose job is cancelled, not for
    /// a tile whose job is not cancelled, not for a failure under a cancel.
    #[test]
    fn the_shutdown_is_read_only_where_it_decides() {
        let unread = || -> bool { panic!("the shutdown is not read here") };
        let failed = EncodeAnswer::EncoderFailed("x".into());
        for (answer, whole, cancelled) in [
            (&EncodeAnswer::Encoded, false, true),
            (&EncodeAnswer::Encoded, true, false),
            (&EncodeAnswer::Encoded, false, false),
            (&failed, true, true),
        ] {
            build_end(answer, BuildState { whole, cancelled }, unread);
        }
    }

    #[test]
    fn a_tile_not_whole_is_served_and_never_cached() {
        assert_eq!(
            end(&EncodeAnswer::Encoded, state(false, false, false)),
            BuildEnd::Served {
                cache: false,
                missing_imagery: true
            }
        );
    }

    #[test]
    fn a_whole_tile_is_served_and_cached() {
        assert_eq!(
            end(&EncodeAnswer::Encoded, state(true, false, false)),
            BuildEnd::Served {
                cache: true,
                missing_imagery: false
            }
        );
    }

    #[test]
    fn a_whole_tile_whose_job_is_cancelled_is_cached_then_cancelled() {
        assert_eq!(
            end(&EncodeAnswer::Encoded, state(true, true, false)),
            BuildEnd::Cancelled { cache: true }
        );
    }

    #[test]
    fn a_tile_not_whole_whose_job_is_cancelled_is_not_cached() {
        assert_eq!(
            end(&EncodeAnswer::Encoded, state(false, true, false)),
            BuildEnd::Cancelled { cache: false }
        );
    }

    #[test]
    fn a_shutdown_caches_nothing() {
        for whole in [true, false] {
            assert_eq!(
                end(&EncodeAnswer::Encoded, state(whole, true, true)),
                BuildEnd::Cancelled { cache: false },
                "whole: {whole}"
            );
        }
    }

    /// The executor's shutdown cancels its own token before the job's
    /// (`JobExecutor::shutdown`). In between, a whole tile is cached and
    /// served: today's order, pinned as it is.
    #[test]
    fn a_shutdown_that_has_not_reached_the_job_still_caches_a_whole_tile() {
        assert_eq!(
            end(&EncodeAnswer::Encoded, state(true, false, true)),
            BuildEnd::Served {
                cache: true,
                missing_imagery: false
            }
        );
    }

    #[test]
    fn an_encode_error_under_a_cancel_or_a_shutdown_is_a_cancel() {
        for whole in [true, false] {
            assert_eq!(
                end(
                    &EncodeAnswer::EncoderFailed("x".into()),
                    state(whole, true, false)
                ),
                BuildEnd::Cancelled { cache: false },
                "encoder, job cancelled, whole: {whole}"
            );
            assert_eq!(
                end(
                    &EncodeAnswer::ExecutorFailed("x".into()),
                    state(whole, false, true)
                ),
                BuildEnd::Cancelled { cache: false },
                "executor, shutting down, whole: {whole}"
            );
        }
    }

    #[test]
    fn an_encode_error_otherwise_fails_with_one_prefix() {
        for whole in [true, false] {
            assert_eq!(
                end(
                    &EncodeAnswer::EncoderFailed("encoder refused the image".into()),
                    state(whole, false, false)
                ),
                BuildEnd::Failed("Encoding failed: encoder refused the image".into())
            );
            assert_eq!(
                end(
                    &EncodeAnswer::ExecutorFailed("task panicked: p".into()),
                    state(whole, false, false)
                ),
                BuildEnd::Failed("Encode task failed: task panicked: p".into())
            );
        }
    }

    // ------------------------------------------------------------------
    // Cache-poisoning regression tests (#180)
    // ------------------------------------------------------------------

    /// 128 bytes is enough to satisfy "non-empty" checks; the magic header
    /// isn't validated at this layer.
    fn stub_dds() -> Vec<u8> {
        vec![b'D', b'D', b'S', b' ']
            .into_iter()
            .chain(vec![0u8; 124])
            .collect()
    }

    struct StubEncoder;
    impl TextureEncoderAsync for StubEncoder {
        fn encode_blocking(&self, _image: image::RgbaImage) -> Result<Vec<u8>, TextureEncodeError> {
            Ok(stub_dds())
        }
    }

    /// Encodes successfully, cancelling the tokens it holds while it runs:
    /// the job's alone for a FUSE timeout, the executor's first and then the
    /// job's for a shutdown (the order `JobExecutor::shutdown` cancels them).
    struct CancellingEncoder {
        executor_shutdown: Option<CancellationToken>,
        job: CancellationToken,
    }
    impl TextureEncoderAsync for CancellingEncoder {
        fn encode_blocking(&self, _image: image::RgbaImage) -> Result<Vec<u8>, TextureEncodeError> {
            if let Some(shutdown) = &self.executor_shutdown {
                shutdown.cancel();
            }
            self.job.cancel();
            Ok(stub_dds())
        }
    }

    struct FailingEncoder;
    impl TextureEncoderAsync for FailingEncoder {
        fn encode_blocking(&self, _image: image::RgbaImage) -> Result<Vec<u8>, TextureEncodeError> {
            Err(TextureEncodeError::new("encoder refused the image"))
        }
    }

    /// A blocking executor whose closure panicked: it answers as
    /// `TokioExecutor` does then, with `ExecutorError::TaskPanicked`.
    struct PanickedExecutor;
    impl BlockingExecutor for PanickedExecutor {
        fn execute_blocking<F, R>(
            &self,
            _f: F,
        ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            Box::pin(async {
                Err(ExecutorError::TaskPanicked(
                    "encoder panicked (test)".into(),
                ))
            })
        }
    }

    struct InlineBlockingExecutor;
    impl BlockingExecutor for InlineBlockingExecutor {
        fn execute_blocking<F, R>(
            &self,
            f: F,
        ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            Box::pin(async move { Ok(f()) })
        }
    }

    struct CountingMemoryCache {
        tx: UnboundedSender<(u32, u32, u8)>,
    }
    impl MemoryCache for CountingMemoryCache {
        fn get(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
        ) -> impl Future<Output = Option<Bytes>> + Send {
            async { None }
        }
        fn put(
            &self,
            row: u32,
            col: u32,
            zoom: u8,
            _data: Bytes,
        ) -> impl Future<Output = ()> + Send {
            let tx = self.tx.clone();
            async move {
                let _ = tx.send((row, col, zoom));
            }
        }
        fn size_bytes(&self) -> usize {
            0
        }
        fn entry_count(&self) -> usize {
            0
        }
    }

    struct CountingDdsDiskCache {
        tx: UnboundedSender<(u32, u32, u8)>,
    }
    impl DdsDiskCache for CountingDdsDiskCache {
        fn get(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
        ) -> impl Future<Output = Option<Bytes>> + Send {
            async { None }
        }
        fn put(
            &self,
            row: u32,
            col: u32,
            zoom: u8,
            _data: Bytes,
        ) -> impl Future<Output = ()> + Send {
            let tx = self.tx.clone();
            async move {
                let _ = tx.send((row, col, zoom));
            }
        }
        fn contains(&self, _row: u32, _col: u32, _zoom: u8) -> impl Future<Output = bool> + Send {
            async { false }
        }
    }

    /// A chunk cache that reports every discard as its `(row, col)`.
    struct RecordingChunkCache {
        discards: UnboundedSender<(u8, u8)>,
    }
    impl DiskCache for RecordingChunkCache {
        fn get(
            &self,
            _tr: u32,
            _tc: u32,
            _z: u8,
            _cr: u8,
            _cc: u8,
        ) -> impl Future<Output = Option<Bytes>> + Send {
            async { None }
        }
        fn put(
            &self,
            _tr: u32,
            _tc: u32,
            _z: u8,
            _cr: u8,
            _cc: u8,
            _d: Bytes,
        ) -> impl Future<Output = Result<(), std::io::Error>> + Send {
            async { Ok(()) }
        }
        fn discard(
            &self,
            tile_row: u32,
            tile_col: u32,
            zoom: u8,
            chunk_row: u8,
            chunk_col: u8,
        ) -> impl Future<Output = ()> + Send {
            assert_eq!(
                (tile_row, tile_col, zoom),
                (100, 200, 15),
                "the task's tile"
            );
            let _ = self.discards.send((chunk_row, chunk_col));
            async {}
        }
    }

    #[tokio::test]
    async fn the_build_takes_the_chunks_out_of_the_jobs_outputs() {
        let (task, _mem_rx, _disk_rx, mut ctx) =
            make_task_with_chunks(chunks_failing([((0, 0), false)]));
        assert!(matches!(
            task.execute(&mut ctx).await,
            TaskResult::SuccessWithOutput(_)
        ));
        // Freed when assembly returns, not held until the job ends (#444).
        assert!(ctx
            .get_output::<ChunkResults>("DownloadChunks", OUTPUT_KEY_CHUNKS)
            .is_none());
    }

    type TestTask<E, X> =
        BuildAndCacheDdsTask<E, CountingMemoryCache, CountingDdsDiskCache, RecordingChunkCache, X>;

    fn make_task_with_chunks(
        chunks: ChunkResults,
    ) -> (
        TestTask<StubEncoder, InlineBlockingExecutor>,
        UnboundedReceiver<(u32, u32, u8)>,
        UnboundedReceiver<(u32, u32, u8)>,
        TaskContext,
    ) {
        make_task(
            chunks,
            StubEncoder,
            InlineBlockingExecutor,
            CancellationToken::new(),
        )
    }

    /// Builds the task with `encoder` and `executor`, and a context on the
    /// job token `job` holding `chunks` as DownloadChunks' output.
    fn make_task<E: TextureEncoderAsync, X: BlockingExecutor>(
        chunks: ChunkResults,
        encoder: E,
        executor: X,
        job: CancellationToken,
    ) -> (
        TestTask<E, X>,
        UnboundedReceiver<(u32, u32, u8)>,
        UnboundedReceiver<(u32, u32, u8)>,
        TaskContext,
    ) {
        let (task, mem_rx, disk_rx, _discards, ctx) =
            make_task_with_discards(chunks, encoder, executor, job);
        (task, mem_rx, disk_rx, ctx)
    }

    /// [`make_task`], also returning the chunk cache's discards.
    fn make_task_with_discards<E: TextureEncoderAsync, X: BlockingExecutor>(
        chunks: ChunkResults,
        encoder: E,
        executor: X,
        job: CancellationToken,
    ) -> (
        TestTask<E, X>,
        UnboundedReceiver<(u32, u32, u8)>,
        UnboundedReceiver<(u32, u32, u8)>,
        UnboundedReceiver<(u8, u8)>,
        TaskContext,
    ) {
        let (mem_tx, mem_rx) = unbounded_channel();
        let (disk_tx, disk_rx) = unbounded_channel();
        let (discard_tx, discard_rx) = unbounded_channel();

        let task = BuildAndCacheDdsTask::new(
            TileCoord {
                row: 100,
                col: 200,
                zoom: 15,
            },
            Arc::new(encoder),
            Arc::new(CountingMemoryCache { tx: mem_tx }),
            Arc::new(CountingDdsDiskCache { tx: disk_tx }),
            Arc::new(RecordingChunkCache {
                discards: discard_tx,
            }),
            Arc::new(executor),
        );

        let ctx = TaskContext::new(JobId::new("test-job"), job);
        let mut output = TaskOutput::new();
        output.set("chunks", chunks);
        ctx.add_task_output("DownloadChunks".to_string(), output);

        (task, mem_rx, disk_rx, discard_rx, ctx)
    }

    /// 256 usable chunks: real 256x256 JPEGs.
    fn complete_chunks() -> ChunkResults {
        let chunks = chunks_with([]);
        assert_eq!(chunks.success_count(), 256);
        chunks
    }

    /// 256 downloaded chunks: usable JPEGs except the bodies given by
    /// position. Every chunk downloaded, so only a body that does not
    /// decode can keep the tile from being whole.
    fn chunks_with<const N: usize>(bodies: [((u8, u8), Bytes); N]) -> ChunkResults {
        let mut chunks = ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                let body = bodies
                    .iter()
                    .find(|(at, _)| *at == (row, col))
                    .map_or_else(jpeg, |(_, body)| body.clone());
                chunks.add_success(row, col, body);
            }
        }
        chunks
    }

    fn incomplete_chunks() -> ChunkResults {
        let mut chunks = ChunkResults::new();
        chunks.add_failure(0, 0, 3, "network".to_string());
        assert!(!chunks.has_all_available_imagery());
        chunks
    }

    /// Asserts a finished task spawned no cache write. Once the task is
    /// dropped no sender is left: a spawned write would hold one, and would
    /// leave its channel open (not run yet) or holding its put (run).
    fn assert_nothing_written<E: TextureEncoderAsync, X: BlockingExecutor>(
        task: TestTask<E, X>,
        mut mem_rx: UnboundedReceiver<(u32, u32, u8)>,
        mut disk_rx: UnboundedReceiver<(u32, u32, u8)>,
    ) {
        drop(task);
        assert_eq!(
            mem_rx.try_recv(),
            Err(TryRecvError::Disconnected),
            "memory cache"
        );
        assert_eq!(
            disk_rx.try_recv(),
            Err(TryRecvError::Disconnected),
            "DDS disk cache"
        );
    }

    #[tokio::test]
    async fn cached_tile_probe_hit_skips_the_build() {
        // No DownloadChunks output is seeded: reaching the build would fail
        // with missing_input, so Success proves the short-circuit.
        let (task, _mem_rx, _disk_rx, mut ctx) = make_task_with_chunks(ChunkResults::new());
        let mut probe = TaskOutput::new();
        probe.set(crate::tasks::TILE_CACHED_KEY, true);
        ctx.add_task_output(crate::tasks::CACHED_TILE_PROBE_TASK.to_string(), probe);

        assert!(matches!(task.execute(&mut ctx).await, TaskResult::Success));
    }

    #[tokio::test]
    async fn incomplete_tile_does_not_write_to_caches() {
        // Construct chunks with one failure - tile is incomplete.
        let mut chunks = ChunkResults::new();
        chunks.add_failure(0, 0, 3, "network".to_string());
        assert!(!chunks.has_all_available_imagery());

        let (task, mem_rx, disk_rx, mut ctx) = make_task_with_chunks(chunks);

        let result = task.execute(&mut ctx).await;

        // X-Plane still gets a tile.
        match result {
            TaskResult::SuccessWithOutput(out) => {
                let dds: Option<Bytes> = out.get::<Bytes>("dds_data").cloned();
                assert!(
                    dds.is_some(),
                    "task must return DDS data even when incomplete"
                );
                assert!(!dds.unwrap().is_empty(), "DDS data must not be empty");
            }
            other => panic!("expected SuccessWithOutput, got {other:?}"),
        }

        // Neither cache receives a put.
        assert_nothing_written(task, mem_rx, disk_rx);
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn complete_tile_writes_to_both_caches() {
        // 256 downloaded chunks that are all 256x256 images: the tile is
        // complete. Before #388 this test fed 256 empty bodies, every one of
        // which failed to decode, and asserted that the resulting all-magenta
        // tile was cached.
        let (task, mut mem_rx, mut disk_rx, mut ctx) = make_task_with_chunks(complete_chunks());

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::SuccessWithOutput(_)));

        let mem_put = tokio::time::timeout(Duration::from_secs(1), mem_rx.recv())
            .await
            .expect("memory cache put must fire within 1s for complete tile")
            .expect("memory cache channel closed unexpectedly");
        assert_eq!(mem_put, (100, 200, 15));

        let disk_put = tokio::time::timeout(Duration::from_secs(1), disk_rx.recv())
            .await
            .expect("DDS disk cache put must fire within 1s for complete tile")
            .expect("DDS disk cache channel closed unexpectedly");
        assert_eq!(disk_put, (100, 200, 15));
    }

    /// Which tiers a finished task wrote: the memory cache, then the DDS
    /// disk cache. Read once every sender is gone (the task's, dropped
    /// here, and those of the writes it spawned), so no wait decides it.
    async fn tiers_written<E: TextureEncoderAsync, X: BlockingExecutor>(
        task: TestTask<E, X>,
        mut mem_rx: UnboundedReceiver<(u32, u32, u8)>,
        mut disk_rx: UnboundedReceiver<(u32, u32, u8)>,
    ) -> (bool, bool) {
        drop(task);
        (
            unless_hung("the memory writes end", mem_rx.recv())
                .await
                .is_some(),
            unless_hung("the DDS disk writes end", disk_rx.recv())
                .await
                .is_some(),
        )
    }

    /// Awaits `event`, failing only if it never comes: the bound catches a
    /// hang and is far above any wait under load, so no test here passes
    /// or fails by how long the machine takes (#539).
    async fn unless_hung<T>(event: &str, future: impl Future<Output = T>) -> T {
        const HANG: Duration = Duration::from_secs(300);
        tokio::time::timeout(HANG, future)
            .await
            .unwrap_or_else(|_| panic!("{event}: no answer in {HANG:?}, hung"))
    }

    /// Runs a task over `chunks` and returns what X-Plane is told of the
    /// tile (whether it lacks imagery the provider has) and which tiers it
    /// reached, after asserting X-Plane gets a tile.
    async fn build_served(chunks: ChunkResults) -> (bool, (bool, bool)) {
        let (task, mem_rx, disk_rx, mut ctx) = make_task_with_chunks(chunks);
        let missing_imagery = served_missing_imagery(&task, &mut ctx).await;
        (missing_imagery, tiers_written(task, mem_rx, disk_rx).await)
    }

    /// Runs `task` and returns what X-Plane is told of the tile (whether it
    /// lacks imagery the provider has), after asserting X-Plane gets a tile.
    async fn served_missing_imagery<E: TextureEncoderAsync, X: BlockingExecutor>(
        task: &TestTask<E, X>,
        ctx: &mut TaskContext,
    ) -> bool {
        match task.execute(ctx).await {
            TaskResult::SuccessWithOutput(out) => {
                let dds = out.get::<Bytes>("dds_data").cloned();
                assert!(
                    dds.is_some_and(|dds| !dds.is_empty()),
                    "X-Plane gets a tile"
                );
                *out.get::<bool>(crate::executor::OUTPUT_KEY_MISSING_IMAGERY)
                    .expect("the build says whether imagery is missing")
            }
            other => panic!("expected SuccessWithOutput, got {other:?}"),
        }
    }

    /// Runs a task over `chunks` and asserts X-Plane gets a tile but
    /// neither cache does.
    async fn assert_served_but_not_cached(chunks: ChunkResults) {
        let (_, written) = build_served(chunks).await;
        assert_eq!(written, (false, false), "(memory, DDS disk) written");
    }

    /// #388: every chunk downloaded, so the tile has all the provider's
    /// imagery, but one is not an image. The tile has a magenta square and
    /// must not be remembered.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn undecodable_chunk_leaves_both_caches_unwritten() {
        let chunks = chunks_with([((4, 11), error_page())]);
        assert!(chunks.has_all_available_imagery());

        assert_served_but_not_cached(chunks).await;
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn wrong_sized_chunk_leaves_both_caches_unwritten() {
        let chunks = chunks_with([((0, 0), encoded(512, 512, ImageFormat::Jpeg))]);
        assert!(chunks.has_all_available_imagery());

        assert_served_but_not_cached(chunks).await;
    }

    // ------------------------------------------------------------------
    // Imagery missing from a served tile (#523)
    // ------------------------------------------------------------------

    /// Builds `chunks` and returns whether the tile's output says it lacks
    /// imagery the provider has.
    async fn missing_imagery_after_build(chunks: ChunkResults) -> bool {
        let (task, _mem_rx, _disk_rx, mut ctx) = make_task_with_chunks(chunks);
        match task.execute(&mut ctx).await {
            TaskResult::SuccessWithOutput(out) => *out
                .get::<bool>(crate::executor::OUTPUT_KEY_MISSING_IMAGERY)
                .expect("the build says whether imagery is missing"),
            other => panic!("expected SuccessWithOutput, got {other:?}"),
        }
    }

    /// 256 chunks: usable JPEGs except those given, which failed with no
    /// imagery (`true`) or for a reason that may clear (`false`).
    fn chunks_failing<const N: usize>(failed: [((u8, u8), bool); N]) -> ChunkResults {
        let mut chunks = ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                match failed.iter().find(|(at, _)| *at == (row, col)) {
                    Some((_, true)) => chunks.add_no_imagery(row, col, 1, "HTTP 404".into()),
                    Some((_, false)) => chunks.add_failure(row, col, 3, "timeout".into()),
                    None => chunks.add_success(row, col, jpeg()),
                }
            }
        }
        chunks
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_complete_tile_lacks_no_imagery() {
        assert!(!missing_imagery_after_build(complete_chunks()).await);
    }

    /// `chunks`, with the downloaded body at `at` replaced by `body`.
    fn with_body(mut chunks: ChunkResults, at: (u8, u8), body: Bytes) -> ChunkResults {
        let chunk = chunks
            .successes
            .iter_mut()
            .find(|chunk| (chunk.row, chunk.col) == at)
            .expect("a downloaded chunk there");
        chunk.data = body;
        chunks
    }

    // ------------------------------------------------------------------
    // A tile missing only chunks the provider has no imagery for (#541)
    // ------------------------------------------------------------------

    /// Sam's ruling on water (#523, #541): a chunk the provider has no
    /// imagery for can never be served, so its tile is whole, told so and
    /// cached like a complete tile. Before #541 it was built again, its
    /// 404 chunks asked again, on every read.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_missing_only_no_imagery_chunks_is_whole_and_cached() {
        let chunks = chunks_failing([((0, 0), true), ((9, 2), true)]);

        assert_eq!(build_served(chunks).await, (false, (true, true)));
    }

    /// A tile over open water: every chunk a 404. All the imagery there is,
    /// so it is cached too, and the next read is a cache hit instead of
    /// 256 requests the provider answers 404.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_of_only_no_imagery_chunks_is_whole_and_cached() {
        let mut water = ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                water.add_no_imagery(row, col, 1, "HTTP 404".into());
            }
        }

        assert_eq!(build_served(water).await, (false, (true, true)));
    }

    /// A 404 beside a chunk failed for a reason that may clear (a timeout
    /// here): the tile lacks imagery the provider has, so it is not cached
    /// (#180).
    #[tokio::test]
    async fn a_no_imagery_chunk_and_one_that_may_clear_leave_the_tile_uncached() {
        let chunks = chunks_failing([((0, 0), true), ((9, 2), false)]);
        let (task, mem_rx, disk_rx, mut ctx) = make_task_with_chunks(chunks);

        assert!(served_missing_imagery(&task, &mut ctx).await);
        assert_nothing_written(task, mem_rx, disk_rx);
    }

    /// A 404 beside a chunk that arrived but did not decode: the tile
    /// lacks imagery the provider has, so it is not cached (#388).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_no_imagery_chunk_and_a_rejected_one_leave_the_tile_uncached() {
        let chunks = with_body(chunks_failing([((0, 0), true)]), (4, 11), error_page());

        assert_eq!(build_served(chunks).await, (true, (false, false)));
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_complete_tile_is_whole_and_cached() {
        assert_eq!(build_served(complete_chunks()).await, (false, (true, true)));
    }

    #[tokio::test]
    async fn one_chunk_that_may_clear_leaves_imagery_missing() {
        let chunks = chunks_failing([((0, 0), true), ((9, 2), false)]);

        assert!(missing_imagery_after_build(chunks).await);
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn one_rejected_chunk_leaves_imagery_missing() {
        let chunks = chunks_with([((4, 11), error_page())]);

        assert!(missing_imagery_after_build(chunks).await);
    }

    /// The discards that reach the chunk cache within a short wait, sorted.
    async fn discards_within(rx: &mut UnboundedReceiver<(u8, u8)>) -> Vec<(u8, u8)> {
        let mut discards = Vec::new();
        while let Ok(Some(discard)) =
            tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
        {
            discards.push(discard);
        }
        discards.sort_unstable();
        discards
    }

    /// #388: a chunk that does not decode, or is not 256x256, is removed
    /// from the chunk cache so the next request downloads it, instead of
    /// rebuilding the same magenta square from it forever.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn unusable_chunks_are_discarded_from_the_chunk_cache() {
        let chunks = chunks_with([
            ((2, 3), error_page()),
            ((7, 9), encoded(128, 128, ImageFormat::Jpeg)),
        ]);
        let (task, _mem_rx, _disk_rx, mut discard_rx, mut ctx) = make_task_with_discards(
            chunks,
            StubEncoder,
            InlineBlockingExecutor,
            CancellationToken::new(),
        );

        task.execute(&mut ctx).await;

        assert_eq!(
            discards_within(&mut discard_rx).await,
            vec![(2, 3), (7, 9)],
            "exactly the unusable chunks"
        );
    }

    #[tokio::test]
    async fn usable_chunks_and_failed_downloads_are_not_discarded() {
        let mut chunks = ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                if (row, col) == (5, 5) {
                    chunks.add_failure(row, col, 3, "timeout".to_string());
                } else {
                    chunks.add_success(row, col, jpeg());
                }
            }
        }
        let (task, _mem_rx, _disk_rx, mut discard_rx, mut ctx) = make_task_with_discards(
            chunks,
            StubEncoder,
            InlineBlockingExecutor,
            CancellationToken::new(),
        );

        task.execute(&mut ctx).await;

        // No discard was spawned: none holds the chunk cache's sender.
        drop(task);
        assert_eq!(discard_rx.try_recv(), Err(TryRecvError::Disconnected));
    }

    // ------------------------------------------------------------------
    // mem_cache_writes_active instrumentation (#209 fix wave)
    //
    // Regression guard for the diagnosis hole: before this fix, the
    // memory-cache spawn emitted no start/complete metrics pair at all, so a
    // backlog concentrated there was invisible to `mem_cache_writes_active`
    // and would misread as allocator retention. This asserts the production
    // spawn actually emits the pair, not just that the daemon can count it.
    // ------------------------------------------------------------------

    const TILE: TileCoord = TileCoord {
        row: 100,
        col: 200,
        zoom: 15,
    };

    /// The metric events sent so far.
    fn events_sent(
        rx: &mut UnboundedReceiver<crate::metrics::MetricEvent>,
    ) -> Vec<crate::metrics::MetricEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn the_memory_write_reports_its_start_then_its_end() {
        use crate::metrics::MetricEvent;
        let (tx, mut puts) = unbounded_channel();
        let (metrics_tx, mut metrics_rx) = unbounded_channel();

        write_tile_to_memory(
            &CountingMemoryCache { tx },
            TILE,
            Bytes::from(stub_dds()),
            &Some(MetricsClient::new(metrics_tx)),
        )
        .await;

        let events = events_sent(&mut metrics_rx);
        assert!(
            matches!(
                events.as_slice(),
                [
                    MetricEvent::MemCacheWriteStarted,
                    MetricEvent::MemCacheWriteCompleted
                ]
            ),
            "events: {events:?}"
        );
        assert_eq!(puts.try_recv(), Ok((100, 200, 15)));
    }

    #[tokio::test]
    async fn the_dds_disk_write_reports_its_bytes_and_tier() {
        use crate::metrics::MetricEvent;
        let (tx, mut puts) = unbounded_channel();
        let (metrics_tx, mut metrics_rx) = unbounded_channel();

        write_tile_to_dds_disk(
            &CountingDdsDiskCache { tx },
            TILE,
            Bytes::from(stub_dds()),
            &Some(MetricsClient::new(metrics_tx)),
        )
        .await;

        let events = events_sent(&mut metrics_rx);
        let bytes = stub_dds().len() as u64;
        assert!(
            matches!(
                events.as_slice(),
                [
                    MetricEvent::DiskWriteStarted,
                    MetricEvent::DiskWriteCompleted { bytes: b, tier }
                ] if *b == bytes && *tier == CountingDdsDiskCache::TIER
            ),
            "events: {events:?}"
        );
        assert_eq!(puts.try_recv(), Ok((100, 200, 15)));
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn complete_tile_reports_mem_cache_write_started_and_completed() {
        use crate::metrics::MetricEvent;
        use crate::metrics::MetricsClient;

        let (task, _mem_rx, _disk_rx, ctx) = make_task_with_chunks(complete_chunks());

        let (metrics_tx, mut metrics_rx) = unbounded_channel();
        let mut ctx = ctx.with_metrics(MetricsClient::new(metrics_tx));

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::SuccessWithOutput(_)));

        // The memory-cache spawn and the DDS-disk spawn run concurrently and
        // share this channel, so interleave with other event types (encode,
        // disk write, ...) is expected. Filter to just the mem-cache pair;
        // sends from a single spawned task preserve their own call order.
        let mut mem_write_events = Vec::new();
        let deadline = Duration::from_secs(2);
        while mem_write_events.len() < 2 {
            match tokio::time::timeout(deadline, metrics_rx.recv()).await {
                Ok(Some(MetricEvent::MemCacheWriteStarted)) => {
                    mem_write_events.push("started");
                }
                Ok(Some(MetricEvent::MemCacheWriteCompleted)) => {
                    mem_write_events.push("completed");
                }
                Ok(Some(_)) => {} // other events (encode/assembly/disk) are irrelevant here
                Ok(None) | Err(_) => break,
            }
        }

        assert_eq!(
            mem_write_events,
            vec!["started", "completed"],
            "memory cache spawn must emit MemCacheWriteStarted then MemCacheWriteCompleted"
        );
    }

    // ------------------------------------------------------------------
    // Encode gauge and encodes finished under cancellation (#385)
    // ------------------------------------------------------------------

    /// Runs `task` with a metrics client and returns its result and the
    /// metric events sent by the time it returned. The encode events are
    /// sent from `execute` itself, so none can arrive later.
    async fn execute_with_metrics<E: TextureEncoderAsync, X: BlockingExecutor>(
        task: &TestTask<E, X>,
        ctx: TaskContext,
    ) -> (TaskResult, Vec<crate::metrics::MetricEvent>) {
        let (metrics_tx, mut metrics_rx) = unbounded_channel();
        let mut ctx = ctx.with_metrics(crate::metrics::MetricsClient::new(metrics_tx));
        let result = task.execute(&mut ctx).await;
        let mut events = Vec::new();
        while let Ok(event) = metrics_rx.try_recv() {
            events.push(event);
        }
        (result, events)
    }

    /// `encodes_active` as the metrics daemon moves it for these events.
    fn encodes_active(events: &[crate::metrics::MetricEvent]) -> i64 {
        use crate::metrics::MetricEvent;
        events
            .iter()
            .map(|event| match event {
                MetricEvent::EncodeStarted => 1,
                MetricEvent::EncodeCompleted { .. } | MetricEvent::EncodeFailed => -1,
                _ => 0,
            })
            .sum()
    }

    /// The `EncodeCompleted` events, as `bytes`.
    fn encodes_completed(events: &[crate::metrics::MetricEvent]) -> Vec<u64> {
        use crate::metrics::MetricEvent;
        events
            .iter()
            .filter_map(|event| match event {
                MetricEvent::EncodeCompleted { bytes, .. } => Some(*bytes),
                _ => None,
            })
            .collect()
    }

    fn cancelled_mid_encode(
        chunks: ChunkResults,
    ) -> (
        TestTask<CancellingEncoder, InlineBlockingExecutor>,
        UnboundedReceiver<(u32, u32, u8)>,
        UnboundedReceiver<(u32, u32, u8)>,
        TaskContext,
    ) {
        let job = CancellationToken::new();
        let encoder = CancellingEncoder {
            executor_shutdown: None,
            job: job.clone(),
        };
        make_task(chunks, encoder, InlineBlockingExecutor, job)
    }

    #[tokio::test]
    async fn successful_encode_counts_once_as_completed() {
        let (task, _mem_rx, _disk_rx, ctx) =
            make_task_with_chunks(chunks_failing([((0, 0), false)]));

        let (result, events) = execute_with_metrics(&task, ctx).await;

        assert!(matches!(result, TaskResult::SuccessWithOutput(_)));
        assert_eq!(encodes_active(&events), 0);
        assert_eq!(encodes_completed(&events), vec![stub_dds().len() as u64]);
    }

    #[tokio::test]
    async fn encode_cancelled_while_running_leaves_the_gauge_where_it_started() {
        let (task, _mem_rx, _disk_rx, ctx) =
            cancelled_mid_encode(chunks_failing([((0, 0), false)]));

        let (result, events) = execute_with_metrics(&task, ctx).await;

        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_eq!(encodes_active(&events), 0, "events: {events:?}");
        // The encode itself finished: it is a completed encode.
        assert_eq!(encodes_completed(&events), vec![stub_dds().len() as u64]);
    }

    #[tokio::test]
    async fn failed_encode_leaves_the_gauge_where_it_started_and_is_not_completed() {
        let (task, _mem_rx, _disk_rx, ctx) = make_task(
            complete_chunks(),
            FailingEncoder,
            InlineBlockingExecutor,
            CancellationToken::new(),
        );

        let (result, events) = execute_with_metrics(&task, ctx).await;

        let TaskResult::Failed(error) = &result else {
            panic!("got {result:?}");
        };
        // One prefix, not "Encoding failed: Encoding failed: ..." (#446).
        assert_eq!(
            error.to_string(),
            "Encoding failed: encoder refused the image"
        );
        assert_eq!(encodes_active(&events), 0, "events: {events:?}");
        assert!(encodes_completed(&events).is_empty(), "events: {events:?}");
    }

    #[tokio::test]
    async fn panicking_encode_leaves_the_gauge_where_it_started_and_is_not_completed() {
        let (task, _mem_rx, _disk_rx, ctx) = make_task(
            complete_chunks(),
            StubEncoder,
            PanickedExecutor,
            CancellationToken::new(),
        );

        let (result, events) = execute_with_metrics(&task, ctx).await;

        assert!(matches!(result, TaskResult::Failed(_)), "got {result:?}");
        assert_eq!(encodes_active(&events), 0, "events: {events:?}");
        assert!(encodes_completed(&events).is_empty(), "events: {events:?}");
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn complete_tile_cancelled_mid_encode_reaches_both_caches() {
        let (task, mut mem_rx, mut disk_rx, mut ctx) = cancelled_mid_encode(complete_chunks());

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");

        let mem_put = tokio::time::timeout(Duration::from_secs(1), mem_rx.recv())
            .await
            .expect("memory cache put must fire for a complete tile encoded under cancellation")
            .expect("memory cache channel closed unexpectedly");
        assert_eq!(mem_put, (100, 200, 15));

        let disk_put = tokio::time::timeout(Duration::from_secs(1), disk_rx.recv())
            .await
            .expect("DDS disk cache put must fire for a complete tile encoded under cancellation")
            .expect("DDS disk cache channel closed unexpectedly");
        assert_eq!(disk_put, (100, 200, 15));
    }

    /// Cancels the job's token when its first closure starts, then runs it
    /// inline: the job is killed while the chunk-row build is running.
    struct CancelOnFirstClosure {
        job: CancellationToken,
    }
    impl BlockingExecutor for CancelOnFirstClosure {
        fn execute_blocking<F, R>(
            &self,
            f: F,
        ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            let job = self.job.clone();
            Box::pin(async move {
                job.cancel();
                Ok(f())
            })
        }
    }

    /// The real encoder's chunk-row build does not read the job's cancel
    /// (#385): a job killed mid-build still finishes the tile, which is
    /// complete and so reaches both caches.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn chunk_row_build_ignores_a_job_cancel_and_the_tile_is_cached() {
        let job = CancellationToken::new();
        let (task, mut mem_rx, mut disk_rx, mut ctx) = make_task(
            complete_chunks(),
            DdsEncoder::new(DdsFormat::BC1),
            CancelOnFirstClosure { job: job.clone() },
            job.clone(),
        );

        let result = task.execute(&mut ctx).await;
        assert!(job.is_cancelled(), "the cancel happened during the build");
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");

        let mem_put = tokio::time::timeout(Duration::from_secs(1), mem_rx.recv())
            .await
            .expect("memory cache put must fire for a tile built under a job cancel")
            .expect("memory cache channel closed unexpectedly");
        assert_eq!(mem_put, (100, 200, 15));
        let disk_put = tokio::time::timeout(Duration::from_secs(1), disk_rx.recv())
            .await
            .expect("DDS disk cache put must fire for a tile built under a job cancel")
            .expect("DDS disk cache channel closed unexpectedly");
        assert_eq!(disk_put, (100, 200, 15));
    }

    /// The real encoder's chunk-row build does not read the job's cancel
    /// (#385): a job killed mid-build still finishes its tile, counted as a
    /// completed encode. What is cached then is `build_end`'s rule; this
    /// tile is not whole, so nothing is.
    #[tokio::test]
    async fn the_chunk_row_build_finishes_a_tile_whose_job_is_cancelled() {
        let job = CancellationToken::new();
        let (task, mem_rx, disk_rx, ctx) = make_task(
            chunks_failing([((0, 0), false)]),
            DdsEncoder::new(DdsFormat::BC1),
            CancelOnFirstClosure { job: job.clone() },
            job.clone(),
        );

        let (result, events) = execute_with_metrics(&task, ctx).await;

        assert!(job.is_cancelled(), "the cancel happened during the build");
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_eq!(
            encodes_completed(&events).len(),
            1,
            "the build finished under the cancel"
        );
        assert_nothing_written(task, mem_rx, disk_rx);
    }

    /// Like [`cancelled_mid_encode`], but the cancel comes from the
    /// executor shutting down.
    fn cancelled_by_shutdown_mid_encode(
        chunks: ChunkResults,
    ) -> (
        TestTask<CancellingEncoder, InlineBlockingExecutor>,
        UnboundedReceiver<(u32, u32, u8)>,
        UnboundedReceiver<(u32, u32, u8)>,
        TaskContext,
    ) {
        let job = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let encoder = CancellingEncoder {
            executor_shutdown: Some(shutdown.clone()),
            job: job.clone(),
        };
        let (task, mem_rx, disk_rx, ctx) = make_task(chunks, encoder, InlineBlockingExecutor, job);
        (task, mem_rx, disk_rx, ctx.with_executor_shutdown(shutdown))
    }

    #[tokio::test]
    async fn complete_tile_cancelled_by_shutdown_mid_encode_reaches_neither_cache() {
        let (task, mem_rx, disk_rx, mut ctx) = cancelled_by_shutdown_mid_encode(complete_chunks());

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_nothing_written(task, mem_rx, disk_rx);
    }

    /// A redundancy check, not a test of the shutdown rule: an incomplete
    /// tile is never cached (#180), so this passes with or without it. The
    /// rule itself is pinned by
    /// `complete_tile_cancelled_by_shutdown_mid_encode_reaches_neither_cache`.
    #[tokio::test]
    async fn incomplete_tile_cancelled_by_shutdown_mid_encode_reaches_neither_cache() {
        let (task, mem_rx, disk_rx, mut ctx) =
            cancelled_by_shutdown_mid_encode(incomplete_chunks());

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_nothing_written(task, mem_rx, disk_rx);
    }

    #[tokio::test]
    async fn encode_cancelled_by_shutdown_leaves_the_gauge_where_it_started() {
        let (task, _mem_rx, _disk_rx, ctx) = cancelled_by_shutdown_mid_encode(complete_chunks());

        let (result, events) = execute_with_metrics(&task, ctx).await;

        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_eq!(encodes_active(&events), 0, "events: {events:?}");
    }

    #[tokio::test]
    async fn incomplete_tile_cancelled_mid_encode_reaches_neither_cache() {
        let (task, mem_rx, disk_rx, mut ctx) = cancelled_mid_encode(incomplete_chunks());

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_nothing_written(task, mem_rx, disk_rx);
    }

    /// The cancelled-mid-encode path keeps what the build keeps (#385,
    /// #541): a tile missing only 404 chunks is whole, so it is cached
    /// before the cancel is honoured.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_no_imagery_tile_cancelled_mid_encode_reaches_both_caches() {
        let (task, mem_rx, disk_rx, mut ctx) =
            cancelled_mid_encode(chunks_failing([((0, 0), true), ((9, 2), true)]));

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_eq!(tiers_written(task, mem_rx, disk_rx).await, (true, true));
    }

    #[tokio::test]
    async fn a_no_imagery_tile_with_a_chunk_that_may_clear_cancelled_mid_encode_reaches_neither_cache(
    ) {
        let (task, mem_rx, disk_rx, mut ctx) =
            cancelled_mid_encode(chunks_failing([((0, 0), true), ((9, 2), false)]));

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_nothing_written(task, mem_rx, disk_rx);
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_no_imagery_tile_with_a_rejected_chunk_cancelled_mid_encode_reaches_neither_cache() {
        let chunks = with_body(chunks_failing([((0, 0), true)]), (4, 11), error_page());
        let (task, mem_rx, disk_rx, mut ctx) = cancelled_mid_encode(chunks);

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_eq!(tiers_written(task, mem_rx, disk_rx).await, (false, false));
    }

    /// A shutdown caches nothing, whole tile or not (#385).
    #[tokio::test]
    async fn a_no_imagery_tile_cancelled_by_shutdown_mid_encode_reaches_neither_cache() {
        let (task, mem_rx, disk_rx, mut ctx) =
            cancelled_by_shutdown_mid_encode(chunks_failing([((0, 0), true)]));

        let result = task.execute(&mut ctx).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_nothing_written(task, mem_rx, disk_rx);
    }

    // ------------------------------------------------------------------
    // The GPU encoder, awaited, and a job cancelled before its tile starts
    // (#422)
    // ------------------------------------------------------------------

    use crate::dds::compute::{GpuUnitLoad, RouteMode};
    use crate::dds::gpu_channel::{
        spawn_tile_worker_with_clock, Clock, GpuEncodeReply, GpuEncodeRequest, GpuEncoderChannel,
        GpuEncoderChannels, GpuLane, GpuTileTiming, GpuUnit, HangRule, TileProcessor,
        CHANNEL_CAPACITY,
    };
    use crate::dds::gpu_health::SharedGpuHealth;
    use crate::dds::units::ComputeUnits;
    use crate::dds::DdsError;

    type GpuEncoder = DdsEncoder;

    /// A fake GPU: reports each tile's width as it starts, then waits for
    /// one release per tile.
    struct Gated {
        starts: UnboundedSender<u32>,
        release: std::sync::mpsc::Receiver<()>,
        /// Fails each tile once released, in time (#531).
        fails: bool,
    }

    impl TileProcessor for Gated {
        fn process(
            &mut self,
            image: RgbaImage,
            _format: DdsFormat,
            _levels: usize,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError> {
            let _ = self.starts.send(image.width());
            self.release.recv().unwrap();
            if self.fails {
                return Err(DdsError::CompressionFailed("the GPU failed (test)".into()));
            }
            // A complete chain, as far as the encoder can tell.
            payload.fill(0xA5);
            Ok(())
        }
    }

    /// A clock that never moves: no request waits and no tile takes any
    /// time, however slow the machine, so the hang rule never fires.
    struct Frozen(Instant);

    impl Clock for Frozen {
        fn now(&self) -> Instant {
            self.0
        }
    }

    /// The real worker loop around [`Gated`], the encoder the service
    /// builds on a scheduler that sends every tile to that worker's unit,
    /// and the demand channel's raw sender, to queue tiles the task did not
    /// send.
    struct GpuRig {
        encoder: GpuEncoder,
        raw: tokio::sync::mpsc::Sender<GpuEncodeRequest>,
        starts: UnboundedReceiver<u32>,
        release: std::sync::mpsc::Sender<()>,
    }

    fn gpu_rig() -> GpuRig {
        gpu_rig_failing(false)
    }

    /// [`gpu_rig`], its GPU failing every tile it takes when `fails`.
    fn gpu_rig_failing(fails: bool) -> GpuRig {
        let (tx, rx) = tokio::sync::mpsc::channel(CHANNEL_CAPACITY);
        let (starts_tx, starts) = unbounded_channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let health = SharedGpuHealth::new();
        let clock: Arc<dyn Clock> = Arc::new(Frozen(Instant::now()));
        spawn_tile_worker_with_clock(
            Gated {
                starts: starts_tx,
                release: release_rx,
                fails,
            },
            rx,
            CancellationToken::new(),
            health.clone(),
            HangRule::default(),
            Arc::clone(&clock),
        );
        // The unit, put together by hand so that the test keeps a sender on
        // its demand channel. Its prefetch channel is closed: nothing here
        // is a prefetch tile.
        let on_clock = |sender| {
            GpuEncoderChannel::new(sender, health.clone(), CancellationToken::new())
                .with_clock(Arc::clone(&clock))
        };
        let (no_prefetch, _) = tokio::sync::mpsc::channel(1);
        let unit = GpuUnit {
            adapter: crate::system::GpuAdapter {
                name: "Test GPU".to_string(),
                kind: crate::system::GpuKind::Integrated,
                backend: "vulkan".to_string(),
                pci_bus: String::new(),
            },
            channels: GpuEncoderChannels {
                demand: on_clock(tx.clone()),
                prefetch: on_clock(no_prefetch).on_lane(GpuLane::Prefetch),
            },
            load: Arc::new(GpuUnitLoad::new()),
        };
        let units = Arc::new(ComputeUnits::new(RouteMode::Forced, vec![unit]));
        let encoder = DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(crate::dds::IspcCompressor))
            .with_scheduler(units, GpuLane::Demand);
        GpuRig {
            encoder,
            raw: tx,
            starts,
            release,
        }
    }

    /// Queues a 4-wide tile the task did not send, and its reply.
    fn queue_raw(
        raw: &tokio::sync::mpsc::Sender<GpuEncodeRequest>,
        width: u32,
    ) -> tokio::sync::oneshot::Receiver<GpuEncodeReply> {
        let (request, reply) = GpuEncodeRequest::new(
            RgbaImage::new(width, 4),
            DdsFormat::BC1,
            1,
            vec![0; crate::dds::layout::file_len(width, 4, 1, DdsFormat::BC1)],
            Instant::now(),
            CancellationToken::new(),
        );
        raw.try_send(request).expect("room in the channel");
        reply
    }

    /// How long the GPU tests wait for an event before they fail: a guard
    /// against a hang, never a measure. Before its tile reaches the GPU the
    /// task decodes 256 JPEGs and puts a 4096 tile together on the test's
    /// one thread, which took 1.4 to 2.9 s in a debug build on an idle
    /// 32-thread machine and up to 8 s with every core busy, so a 5 s
    /// guard failed under load with nothing wrong (#539).
    const GPU_GUARD: Duration = Duration::from_secs(60);

    async fn next_start(starts: &mut UnboundedReceiver<u32>) -> u32 {
        tokio::time::timeout(GPU_GUARD, starts.recv())
            .await
            .expect("a tile starts")
            .expect("the worker is alive")
    }

    /// Yields until `raw`'s channel holds `n` requests: the task runs on
    /// this thread, and sends on its first poll after assembly.
    async fn queued(raw: &tokio::sync::mpsc::Sender<GpuEncodeRequest>, n: usize) {
        for _ in 0..10_000 {
            if raw.max_capacity() - raw.capacity() == n {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("{n} requests were never queued");
    }

    /// Whether the cache behind `rx` was written, once every sender is
    /// gone: the task's, and those of the writes it spawned.
    async fn written(rx: &mut UnboundedReceiver<(u32, u32, u8)>) -> bool {
        tokio::time::timeout(GPU_GUARD, rx.recv())
            .await
            .expect("the writes end")
            .is_some()
    }

    /// The task executed on its own tokio task, as the executor runs it.
    fn run(
        task: TestTask<GpuEncoder, InlineBlockingExecutor>,
        mut ctx: TaskContext,
    ) -> tokio::task::JoinHandle<TaskResult> {
        tokio::spawn(async move { task.execute(&mut ctx).await })
    }

    async fn result_of(handle: tokio::task::JoinHandle<TaskResult>) -> TaskResult {
        tokio::time::timeout(GPU_GUARD, handle)
            .await
            .expect("the task returns")
            .unwrap()
    }

    /// A job cancelled while its tile waits behind a busy GPU returns
    /// `Cancelled` at once, without waiting for the worker; the worker
    /// never starts that tile; nothing is cached.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn gpu_job_cancelled_while_queued_returns_at_once_and_is_never_encoded() {
        let mut rig = gpu_rig();
        let busy = queue_raw(&rig.raw, 4);
        assert_eq!(next_start(&mut rig.starts).await, 4);
        let job = CancellationToken::new();
        let (task, mut mem_rx, mut disk_rx, ctx) = make_task(
            complete_chunks(),
            rig.encoder,
            InlineBlockingExecutor,
            job.clone(),
        );

        let handle = run(task, ctx);
        queued(&rig.raw, 1).await;
        job.cancel();
        let result = result_of(handle).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert!(!written(&mut mem_rx).await && !written(&mut disk_rx).await);

        // The worker, released, goes past the cancelled tile.
        rig.release.send(()).unwrap();
        busy.await.unwrap();
        let after = queue_raw(&rig.raw, 12);
        assert_eq!(next_start(&mut rig.starts).await, 12, "not the task's 4096");
        rig.release.send(()).unwrap();
        after.await.unwrap();
    }

    /// A job cancelled while the GPU encodes its tile still caches the
    /// complete tile (#385): it is paid for.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn gpu_job_cancelled_while_its_tile_is_encoded_caches_it() {
        let mut rig = gpu_rig();
        let job = CancellationToken::new();
        let (task, mut mem_rx, mut disk_rx, ctx) = make_task(
            complete_chunks(),
            rig.encoder,
            InlineBlockingExecutor,
            job.clone(),
        );

        let handle = run(task, ctx);
        assert_eq!(next_start(&mut rig.starts).await, 4096);
        job.cancel();
        rig.release.send(()).unwrap();
        let result = result_of(handle).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert!(written(&mut mem_rx).await, "memory cache");
        assert!(written(&mut disk_rx).await, "DDS disk cache");
    }

    /// A shutdown while the GPU encodes the tile caches nothing (#385).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn gpu_job_cancelled_by_shutdown_while_encoded_caches_nothing() {
        let mut rig = gpu_rig();
        let job = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let (task, mut mem_rx, mut disk_rx, ctx) = make_task(
            complete_chunks(),
            rig.encoder,
            InlineBlockingExecutor,
            job.clone(),
        );

        let handle = run(task, ctx.with_executor_shutdown(shutdown.clone()));
        assert_eq!(next_start(&mut rig.starts).await, 4096);
        shutdown.cancel();
        job.cancel();
        rig.release.send(()).unwrap();
        let result = result_of(handle).await;
        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert!(!written(&mut mem_rx).await && !written(&mut disk_rx).await);
    }

    /// What became of a tile sent to the GPU: its bytes, whether X-Plane
    /// is told it lacks imagery, and which tiers it reached.
    struct GpuTileEnd {
        dds: Bytes,
        missing_imagery: bool,
        written: (bool, bool),
    }

    /// The GPU route keeps what the CPU route keeps (#541): its canvas is
    /// assembled from the same chunk rows, which record the rejects. Runs a
    /// tile over `chunks` through the GPU, failing it in time when
    /// `gpu_fails` so it is built again on the CPU (#531).
    async fn gpu_tile_end(chunks: ChunkResults, gpu_fails: bool) -> GpuTileEnd {
        let mut rig = gpu_rig_failing(gpu_fails);
        let (task, mut mem_rx, mut disk_rx, ctx) = make_task(
            chunks,
            rig.encoder,
            InlineBlockingExecutor,
            CancellationToken::new(),
        );

        // Waits on events only: the shared helpers' 5 s limits fail
        // under load while the tile is still being assembled (#539).
        let handle = run(task, ctx);
        let started = unless_hung("the tile starts on the GPU", rig.starts.recv()).await;
        assert_eq!(started, Some(4096));
        rig.release.send(()).unwrap();
        let result = unless_hung("the task returns", handle).await.unwrap();
        let TaskResult::SuccessWithOutput(output) = result else {
            panic!("got {result:?}");
        };
        GpuTileEnd {
            dds: output.get::<Bytes>("dds_data").cloned().expect("dds_data"),
            missing_imagery: *output
                .get::<bool>(crate::executor::OUTPUT_KEY_MISSING_IMAGERY)
                .expect("the build says whether imagery is missing"),
            written: (
                unless_hung("the memory writes end", mem_rx.recv())
                    .await
                    .is_some(),
                unless_hung("the DDS disk writes end", disk_rx.recv())
                    .await
                    .is_some(),
            ),
        }
    }

    async fn gpu_tiers_written(chunks: ChunkResults) -> (bool, bool) {
        gpu_tile_end(chunks, false).await.written
    }

    /// A tile the GPU fails is built again on the CPU from its kept
    /// chunks (#531), filling every chunk row a second time: its rejects are
    /// recorded once more, the same set, so the cache rule (#541) answers
    /// for the rebuilt tile as for any other. Missing only 404 chunks, it is
    /// whole and cached; with a chunk that may clear, or a rejected one, it
    /// is not. The bytes are ISPC's chunk-row build, not the GPU's.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_the_gpu_fails_is_rebuilt_and_cached_by_the_same_rule() {
        let cases = [
            (
                "404s only",
                chunks_failing([((0, 0), true), ((9, 2), true)]),
                true,
            ),
            (
                "a 404 and a timeout",
                chunks_failing([((0, 0), true), ((9, 2), false)]),
                false,
            ),
            (
                "a 404 and a rejected chunk",
                with_body(chunks_failing([((0, 0), true)]), (4, 11), error_page()),
                false,
            ),
        ];
        for (case, chunks, whole) in cases {
            let want = DdsEncoder::new(DdsFormat::BC1)
                .with_compressor(Arc::new(crate::dds::IspcCompressor))
                .encode(reference_canvas(&chunks).0)
                .unwrap();
            let end = gpu_tile_end(chunks, true).await;
            assert!(
                end.dds.as_ref() == want.as_slice(),
                "{case}: rebuilt on the CPU"
            );
            assert_eq!(end.missing_imagery, !whole, "{case}: what X-Plane is told");
            assert_eq!(
                end.written,
                (whole, whole),
                "{case}: (memory, DDS disk) written"
            );
        }
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn gpu_no_imagery_tile_is_cached() {
        let chunks = chunks_failing([((0, 0), true), ((9, 2), true)]);

        assert_eq!(gpu_tiers_written(chunks).await, (true, true));
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn gpu_no_imagery_tile_with_a_rejected_chunk_is_not_cached() {
        let chunks = with_body(chunks_failing([((0, 0), true)]), (4, 11), error_page());

        assert_eq!(gpu_tiers_written(chunks).await, (false, false));
    }

    // ------------------------------------------------------------------
    // Helpers borrowed from the lane's idle CPU permits (#450)
    // ------------------------------------------------------------------

    use crate::executor::{
        encode_canvas, EncodedTile, ResourcePoolConfig, ResourcePools, ResourceType, TileBuild,
        TokioExecutor,
    };
    use std::sync::Mutex;

    /// Records how many helpers it was lent, then encodes as the default.
    struct HelperProbe {
        uses: bool,
        lent: Mutex<Option<usize>>,
    }
    impl TextureEncoderAsync for HelperProbe {
        fn encode_blocking(&self, _image: image::RgbaImage) -> Result<Vec<u8>, TextureEncodeError> {
            Ok(stub_dds())
        }
        fn uses_build_helpers(&self) -> bool {
            self.uses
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

    /// Lent to an encoder that uses them: the idle permits, at most the
    /// task's helpers, returned when the build ends.
    async fn helpers_lent(uses: bool, task_helpers: usize, cpu: usize, held: usize) -> usize {
        let pools = Arc::new(ResourcePools::new(ResourcePoolConfig::new(1, 1, cpu)));
        let _held: Vec<_> = (0..held)
            .map(|_| pools.try_acquire(ResourceType::CPU).unwrap())
            .collect();
        let (task, _mem, _disk, ctx) = make_task(
            chunks_failing([((0, 0), false)]),
            HelperProbe {
                uses,
                lent: Mutex::new(None),
            },
            InlineBlockingExecutor,
            CancellationToken::new(),
        );
        let task = task.with_build_helpers(task_helpers);
        let mut ctx = ctx.with_resource_pools(Arc::clone(&pools));
        assert!(matches!(
            task.execute(&mut ctx).await,
            TaskResult::SuccessWithOutput(_)
        ));
        assert_eq!(
            pools.in_flight(ResourceType::CPU),
            held,
            "lent permits are returned"
        );
        let lent = task.encoder.lent.lock().unwrap().unwrap();
        lent
    }

    #[tokio::test]
    async fn a_build_borrows_idle_cpu_permits_for_its_helpers() {
        assert_eq!(helpers_lent(true, 4, 8, 0).await, 4);
        assert_eq!(helpers_lent(true, 4, 6, 5).await, 1, "only the idle one");
        assert_eq!(
            helpers_lent(true, 4, 6, 6).await,
            0,
            "a busy lane lends nothing"
        );
        assert_eq!(
            helpers_lent(true, 0, 8, 0).await,
            0,
            "the prefetch lane's tasks"
        );
        assert_eq!(
            helpers_lent(false, 4, 8, 0).await,
            0,
            "an encoder that would not use them"
        );
    }

    /// With real helpers on real threads, the old path's bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn helpers_leave_the_bytes_unchanged() {
        let chunks = corpus_chunks();
        let want = whole_image_dds(&chunks);
        let pools = Arc::new(ResourcePools::new(ResourcePoolConfig::new(1, 1, 8)));
        for helpers in [0, 1, 2, 4] {
            let (task, _mem, _disk, ctx) = make_task(
                chunks.clone(),
                DdsEncoder::new(DdsFormat::BC1),
                TokioExecutor::new(),
                CancellationToken::new(),
            );
            let task = task.with_build_helpers(helpers);
            let mut ctx = ctx.with_resource_pools(Arc::clone(&pools));
            let dds = dds_of(task.execute(&mut ctx).await);
            assert!(dds.as_ref() == want.as_slice(), "{helpers} helpers");
            assert_eq!(pools.in_flight(ResourceType::CPU), 0);
        }
    }
}
