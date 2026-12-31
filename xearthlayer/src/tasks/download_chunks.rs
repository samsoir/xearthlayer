//! Download chunks task implementation.
//!
//! [`DownloadChunksTask`] downloads all 256 chunks (16×16) for a tile from the
//! imagery provider, with disk cache integration and retry logic.
//!
//! # Resource Type
//!
//! This task uses `ResourceType::Network` since it performs HTTP downloads.
//!
//! # HTTP Concurrency
//!
//! This task uses a **shared semaphore** from [`DownloadConfig`] to limit
//! concurrent HTTP requests across all tiles. This prevents the multiplicative
//! effect where N concurrent tiles × 256 chunks = overwhelming HTTP load.
//!
//! # Hedged requests (#491)
//!
//! A tile X-Plane is waiting for carries the moment X-Plane stops waiting
//! (its deadline). A chunk of such a tile whose request is still running a
//! third of the way to that deadline gets a second request beside it, and
//! the first usable answer wins: one stalled request in 256 no longer costs
//! the tile its whole budget. See [`hedge_delay`].
//!
//! # Output
//!
//! Produces `TaskOutput` with key "chunks" containing `ChunkResults`.

use super::chunk_image;
use crate::coord::TileCoord;
use crate::executor::{
    ChunkDownloadError, ChunkProvider, ChunkResults, DiskCache, DownloadConfig, ResourceType, Task,
    TaskContext, TaskOutput, TaskResult,
};
use crate::metrics::{MetricsClient, OptionalMetrics};
use bytes::Bytes;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn, Instrument};

/// Task that downloads all chunks for a tile.
///
/// This task performs parallel downloads of 256 chunks (16×16 grid), checking
/// the disk cache first and retrying failed downloads with exponential backoff.
///
/// # Outputs
///
/// - Key: "chunks"
/// - Type: `ChunkResults` (256 chunks with successes and failures)
pub struct DownloadChunksTask<P, D>
where
    P: ChunkProvider,
    D: DiskCache,
{
    /// Tile coordinates to download
    tile: TileCoord,

    /// Chunk provider for downloading satellite imagery
    provider: Arc<P>,

    /// Disk cache for storing individual chunks
    disk_cache: Arc<D>,

    /// Download configuration (timeout, retries)
    config: DownloadConfig,

    /// When X-Plane stops waiting for the tile, for a demand tile; its
    /// stalled chunks are hedged. `None` off the demand lane.
    deadline: Option<Instant>,
}

impl<P, D> DownloadChunksTask<P, D>
where
    P: ChunkProvider,
    D: DiskCache,
{
    /// Creates a new download chunks task.
    ///
    /// # Arguments
    ///
    /// * `tile` - Tile coordinates to download
    /// * `provider` - Chunk provider for downloads
    /// * `disk_cache` - Disk cache for chunks
    pub fn new(tile: TileCoord, provider: Arc<P>, disk_cache: Arc<D>) -> Self {
        Self {
            tile,
            provider,
            disk_cache,
            config: DownloadConfig::default(),
            deadline: None,
        }
    }

    /// Creates a new download chunks task with custom configuration.
    pub fn with_config(
        tile: TileCoord,
        provider: Arc<P>,
        disk_cache: Arc<D>,
        config: DownloadConfig,
    ) -> Self {
        Self {
            tile,
            provider,
            disk_cache,
            config,
            deadline: None,
        }
    }

    /// Hedges the chunks that stall before `deadline`, when X-Plane stops
    /// waiting for the tile (#491).
    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }
}

impl<P, D> Task for DownloadChunksTask<P, D>
where
    P: ChunkProvider,
    D: DiskCache,
{
    fn name(&self) -> &str {
        "DownloadChunks"
    }

    fn resource_type(&self) -> ResourceType {
        ResourceType::Network
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a mut TaskContext,
    ) -> Pin<Box<dyn Future<Output = TaskResult> + Send + 'a>> {
        let span = tracing::debug_span!(
            target: "profiling",
            "task_download",
            tile_row = self.tile.row,
            tile_col = self.tile.col,
        );
        Box::pin(
            async move {
                if crate::tasks::cached_tile_probe::tile_already_cached(ctx) {
                    return TaskResult::Success;
                }

                // Check for cancellation before starting
                if ctx.is_cancelled() {
                    return TaskResult::Cancelled;
                }

                let job_id = ctx.job_id();
                let metrics = ctx.metrics_clone();
                debug!(
                    job_id = %job_id,
                    tile = ?self.tile,
                    "Starting chunk downloads"
                );

                // Download all chunks with metrics tracking. The token is
                // threaded through so a killed job stops downloading at once
                // (#300) instead of when its last chunk request completes.
                let chunks = download_all_chunks(
                    self.tile,
                    Arc::clone(&self.provider),
                    Arc::clone(&self.disk_cache),
                    &self.config,
                    self.deadline,
                    metrics,
                    ctx.cancellation_token().clone(),
                )
                .await;

                let cancelled = ctx.is_cancelled();
                if !cancelled {
                    debug!(
                        job_id = %job_id,
                        success_count = chunks.success_count(),
                        failure_count = chunks.failure_count(),
                        "Chunk downloads complete"
                    );
                }
                downloads_end(cancelled, chunks)
            }
            .instrument(span),
        )
    }
}

/// Output key under which [`DownloadChunksTask`] stores its `ChunkResults`
/// and [`super::BuildAndCacheDdsTask`] reads them.
pub(crate) const OUTPUT_KEY_CHUNKS: &str = "chunks";

// ============================================================================
// Internal implementation - lifted from pipeline/stages/download
// ============================================================================

/// The share of the time left to a tile's deadline after which a request
/// still running gets a hedge: a third (#491).
const HEDGE_DIVISOR: u32 = 3;

/// The least time a hedge must have before the tile's deadline to be worth
/// sending.
const MIN_HEDGE_WINDOW: Duration = Duration::from_secs(1);

/// How long an attempt's request may run before a hedge goes out beside it,
/// given the time `remaining` to the tile's deadline when the attempt
/// starts: a third of it, as long as the hedge then still has
/// [`MIN_HEDGE_WINDOW`] before the deadline. `None` means no hedge.
///
/// At the defaults (`generation.timeout` 10 s) a first attempt hedges about
/// 3.2 s in and leaves its hedge about 6 s; a healthy request answers long
/// before. The original request keeps running, so a chunk that is slow but
/// arriving is never thrown away.
fn hedge_delay(remaining: Duration) -> Option<Duration> {
    let delay = remaining / HEDGE_DIVISOR;
    (remaining - delay >= MIN_HEDGE_WINDOW).then_some(delay)
}

/// How each attempt at one chunk is made.
struct AttemptPolicy {
    /// The cap on one request (`executor.request_timeout_secs`).
    timeout: Duration,
    /// The cap on attempts (`executor.max_retries`).
    max_retries: u32,
    /// When X-Plane stops waiting for the tile; `None` off the demand lane.
    deadline: Option<Instant>,
    /// The HTTP permits every request holds; a hedge waits for one too.
    permits: Arc<Semaphore>,
}

impl AttemptPolicy {
    /// [`hedge_delay`] for an attempt starting now.
    fn hedge_delay_now(&self) -> Option<Duration> {
        self.hedge_delay_at(Instant::now())
    }

    /// [`hedge_delay`] for an attempt starting at `now`: none without a
    /// deadline.
    fn hedge_delay_at(&self, now: Instant) -> Option<Duration> {
        let deadline = self.deadline?;
        hedge_delay(deadline.saturating_duration_since(now))
    }
}

/// Why one request for a chunk did not give a usable chunk.
enum RequestError {
    Timeout,
    Failed(ChunkDownloadError),
}

/// What a failed attempt at a chunk says about the chunk.
#[derive(Debug, PartialEq)]
struct FailedAttempt {
    /// Why it failed, the chunk's error if it is the last attempt.
    message: String,
    /// The provider has no imagery there (HTTP 404, #523).
    no_imagery: bool,
    /// Another attempt may succeed.
    retryable: bool,
}

/// What a failed attempt says: a timeout may clear and is not "no imagery";
/// a failed request says itself.
fn failed_attempt(error: RequestError) -> FailedAttempt {
    match error {
        RequestError::Timeout => FailedAttempt {
            message: "timeout".to_string(),
            no_imagery: false,
            retryable: true,
        },
        RequestError::Failed(e) => FailedAttempt {
            message: e.message,
            no_imagery: e.no_imagery,
            retryable: e.is_retryable,
        },
    }
}

/// What follows a failed attempt.
#[derive(Debug, PartialEq)]
enum AfterFailure {
    /// Wait `backoff`, then make the next attempt.
    Retry { backoff: Duration },
    /// The chunk has failed.
    GiveUp,
}

/// After failed attempt `attempt` of `max_retries`: retry with exponential
/// backoff (200 ms, then 400 ms, ...) while attempts and retryability last
/// (#388, #523).
fn after_failure(attempt: u32, max_retries: u32, failed: &FailedAttempt) -> AfterFailure {
    if failed.retryable && attempt < max_retries {
        AfterFailure::Retry {
            backoff: Duration::from_millis(100 * (1 << attempt)),
        }
    } else {
        AfterFailure::GiveUp
    }
}

/// Result of a successful chunk download.
struct ChunkData {
    row: u8,
    col: u8,
    data: Bytes,
    /// Downloaded, not read from the chunk cache: the caller writes it there.
    downloaded: bool,
}

/// Result of a failed chunk download.
struct ChunkError {
    row: u8,
    col: u8,
    attempts: u32,
    error: String,
    /// The last attempt's answer was "no imagery here" (HTTP 404, #523).
    no_imagery: bool,
}

/// Downloads all 256 chunks for a tile with controlled concurrency.
///
/// Uses the **shared semaphore** from [`DownloadConfig`] to limit concurrent
/// HTTP requests across ALL tiles being downloaded. This prevents the
/// multiplicative effect where N tiles × 256 chunks overwhelms the provider.
///
/// # Cancellation
///
/// When `cancellation` fires, every download still in flight is aborted and
/// awaited before this returns, so their network and HTTP permits are back in
/// the pool by the time the task reports `Cancelled`. Chunks that had already
/// completed keep their cache writes (those are spawned independently), so a
/// retry of the same tile reuses them. The partial results returned on
/// cancellation are not meant to be served.
async fn download_all_chunks<P, D>(
    tile: TileCoord,
    provider: Arc<P>,
    disk_cache: Arc<D>,
    config: &DownloadConfig,
    deadline: Option<Instant>,
    metrics: Option<MetricsClient>,
    cancellation: CancellationToken,
) -> ChunkResults
where
    P: ChunkProvider,
    D: DiskCache,
{
    let mut results = ChunkResults::new();
    let mut downloads = JoinSet::new();

    // Use the SHARED semaphore from config - this limits HTTP requests across
    // ALL concurrent tile downloads, not just within this single tile.
    let policy = Arc::new(AttemptPolicy {
        timeout: config.request_timeout,
        max_retries: config.max_retries,
        deadline,
        permits: Arc::clone(&config.http_semaphore),
    });

    // Spawn download tasks for all 256 chunks
    for chunk in tile.chunks() {
        let provider = Arc::clone(&provider);
        let disk_cache = Arc::clone(&disk_cache);
        let policy = Arc::clone(&policy);
        let chunk_metrics = metrics.clone();

        downloads.spawn(async move {
            // Acquire semaphore permit before starting download
            let _permit = policy
                .permits
                .acquire()
                .await
                .expect("semaphore closed unexpectedly");

            let downloaded = download_chunk_with_cache(
                tile,
                chunk.chunk_row,
                chunk.chunk_col,
                provider,
                Arc::clone(&disk_cache),
                &policy,
                chunk_metrics.clone(),
            )
            .await;

            // Cache a downloaded chunk (fire and forget, with metrics)
            if let Ok(chunk) = &downloaded {
                if chunk.downloaded {
                    spawn_cache_write(
                        disk_cache,
                        tile,
                        chunk.row,
                        chunk.col,
                        chunk.data.clone(),
                        chunk_metrics,
                    );
                }
            }
            downloaded
        });
    }

    // Collect results as they complete, or stop the moment the job is killed
    loop {
        let result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                debug!(
                    tile = ?tile,
                    in_flight = downloads.len(),
                    "Job cancelled, aborting in-flight chunk downloads"
                );
                downloads.shutdown().await;
                break;
            }
            next = downloads.join_next() => match next {
                Some(result) => result,
                None => break,
            },
        };
        match result {
            Ok(outcome) => record_chunk(&mut results, outcome),
            Err(join_err) => {
                warn!(error = %join_err, "Download task panicked");
            }
        }
    }

    results
}

/// How a download task ends once its chunks are in: `Cancelled` when its
/// job was cancelled meanwhile (a kill, a timeout or the shutdown, which
/// also aborted the downloads still in flight, so the chunks are partial),
/// else the chunks as the task's output for the build task.
fn downloads_end(cancelled: bool, chunks: ChunkResults) -> TaskResult {
    if cancelled {
        return TaskResult::Cancelled;
    }
    let mut output = TaskOutput::new();
    output.set(OUTPUT_KEY_CHUNKS, chunks);
    TaskResult::SuccessWithOutput(output)
}

/// Records one chunk's outcome in its tile's results: its body, or its
/// failure, told apart as "no imagery here" when the provider said so
/// (#523).
fn record_chunk(results: &mut ChunkResults, outcome: Result<ChunkData, ChunkError>) {
    match outcome {
        Ok(chunk_data) => {
            results.add_success(chunk_data.row, chunk_data.col, chunk_data.data);
        }
        Err(chunk_err) => {
            warn!(
                chunk_row = chunk_err.row,
                chunk_col = chunk_err.col,
                error = %chunk_err.error,
                no_imagery = chunk_err.no_imagery,
                "Chunk download failed"
            );
            let ChunkError {
                row,
                col,
                attempts,
                error,
                no_imagery,
            } = chunk_err;
            if no_imagery {
                results.add_no_imagery(row, col, attempts, error);
            } else {
                results.add_failure(row, col, attempts, error);
            }
        }
    }
}

/// Downloads a single chunk, checking disk cache first.
///
/// A downloaded body counts as a download, marked `downloaded` for the
/// caller to write to the chunk cache, only if [`require_chunk_image`]
/// passes it; otherwise the attempt failed and is retried like a transport
/// error (#388). Nothing is spawned here.
///
/// Emits metrics events for:
/// - Disk cache hit/miss
/// - Download started/completed/failed
/// - Download retries
///
/// Each attempt may be hedged ([`attempt`]); a hedge is not a retry.
async fn download_chunk_with_cache<P, D>(
    tile: TileCoord,
    chunk_row: u8,
    chunk_col: u8,
    provider: Arc<P>,
    disk_cache: Arc<D>,
    policy: &AttemptPolicy,
    metrics: Option<MetricsClient>,
) -> Result<ChunkData, ChunkError>
where
    P: ChunkProvider,
    D: DiskCache,
{
    // Check disk cache first
    if let Some(cached) = disk_cache
        .get(tile.row, tile.col, tile.zoom, chunk_row, chunk_col)
        .await
    {
        trace!(
            tile_row = tile.row,
            tile_col = tile.col,
            chunk_row = chunk_row,
            chunk_col = chunk_col,
            "Chunk cache hit"
        );
        // Emit chunk disk cache hit metric
        metrics.chunk_disk_cache_hit(cached.len() as u64);
        return Ok(ChunkData {
            row: chunk_row,
            col: chunk_col,
            data: cached,
            downloaded: false,
        });
    }

    // Emit chunk disk cache miss metric
    metrics.chunk_disk_cache_miss();

    // Calculate global coordinates for the provider
    let global_row = tile.row * crate::coord::CHUNKS_PER_TILE_SIDE + chunk_row as u32;
    let global_col = tile.col * crate::coord::CHUNKS_PER_TILE_SIDE + chunk_col as u32;
    let chunk_zoom = tile.zoom + crate::coord::CHUNK_ZOOM_OFFSET;

    trace!(
        tile = ?tile,
        chunk_row = chunk_row,
        chunk_col = chunk_col,
        global_row = global_row,
        global_col = global_col,
        chunk_zoom = chunk_zoom,
        provider = provider.name(),
        "Starting chunk download"
    );

    // Track download started
    metrics.download_started();

    // Try downloading with retries
    let download_start = Instant::now();
    let mut last_error = String::new();
    let mut no_imagery = false;
    let max_retries = policy.max_retries;
    for attempt in 1..=max_retries {
        debug!(
            provider = provider.name(),
            global_row = global_row,
            global_col = global_col,
            zoom = chunk_zoom,
            attempt = attempt,
            "HTTP download attempt"
        );

        match attempt_once(
            provider.as_ref(),
            (global_row, global_col, chunk_zoom),
            policy,
        )
        .await
        {
            Ok(data) => {
                let duration_us = download_start.elapsed().as_micros() as u64;
                let bytes = data.len() as u64;

                debug!(
                    provider = provider.name(),
                    global_row = global_row,
                    global_col = global_col,
                    zoom = chunk_zoom,
                    bytes = bytes,
                    attempt = attempt,
                    "Chunk download success"
                );

                // Emit download completed metric
                metrics.download_completed(bytes, duration_us);

                return Ok(ChunkData {
                    row: chunk_row,
                    col: chunk_col,
                    data,
                    downloaded: true,
                });
            }
            Err(error) => {
                match &error {
                    RequestError::Failed(e) => warn!(
                        provider = provider.name(),
                        global_row = global_row,
                        global_col = global_col,
                        zoom = chunk_zoom,
                        attempt = attempt,
                        error = %e.message,
                        retryable = e.is_retryable,
                        "Chunk download error"
                    ),
                    RequestError::Timeout => warn!(
                        provider = provider.name(),
                        global_row = global_row,
                        global_col = global_col,
                        zoom = chunk_zoom,
                        attempt = attempt,
                        timeout_secs = policy.timeout.as_secs(),
                        "Chunk download timeout"
                    ),
                }
                let failed = failed_attempt(error);
                let next = after_failure(attempt, max_retries, &failed);
                last_error = failed.message;
                no_imagery = failed.no_imagery;
                match next {
                    AfterFailure::Retry { backoff } => {
                        metrics.download_retried();
                        trace!(backoff_ms = backoff.as_millis(), "Backoff before retry");
                        tokio::time::sleep(backoff).await;
                    }
                    AfterFailure::GiveUp => break,
                }
            }
        }
    }

    // Emit download failed metric
    metrics.download_failed();

    Err(ChunkError {
        row: chunk_row,
        col: chunk_col,
        attempts: max_retries,
        error: last_error,
        no_imagery,
    })
}

/// One attempt at a chunk: one request, and a hedge beside it when the
/// request is still running at [`AttemptPolicy::hedge_delay_now`] and an
/// HTTP permit comes free before it answers. The first usable answer wins
/// and the other request is dropped; when one fails the other is awaited,
/// and when both fail the later failure is the attempt's.
async fn attempt_once<P: ChunkProvider>(
    provider: &P,
    (row, col, zoom): (u32, u32, u8),
    policy: &AttemptPolicy,
) -> Result<Bytes, RequestError> {
    let first = request_once(provider, (row, col, zoom), policy.timeout);
    tokio::pin!(first);
    let Some(delay) = policy.hedge_delay_now() else {
        return first.await;
    };
    tokio::select! {
        biased;
        answer = &mut first => return answer,
        _ = tokio::time::sleep(delay) => {}
    }
    let _permit = tokio::select! {
        biased;
        answer = &mut first => return answer,
        permit = policy.permits.acquire() => permit.expect("semaphore closed unexpectedly"),
    };
    debug!(
        provider = provider.name(),
        global_row = row,
        global_col = col,
        zoom = zoom,
        after_ms = delay.as_millis(),
        "Chunk download hedged"
    );
    let hedge = request_once(provider, (row, col, zoom), policy.timeout);
    tokio::pin!(hedge);
    let hedge_won = |answer: Result<Bytes, RequestError>| {
        if answer.is_ok() {
            debug!(
                provider = provider.name(),
                global_row = row,
                global_col = col,
                zoom = zoom,
                "Chunk download won by its hedge"
            );
        }
        answer
    };
    tokio::select! {
        biased;
        answer = &mut first => match answer {
            Ok(data) => Ok(data),
            Err(_) => hedge_won(hedge.await),
        },
        answer = &mut hedge => match answer {
            Ok(data) => hedge_won(Ok(data)),
            Err(_) => first.await,
        },
    }
}

/// One request for a chunk, capped at `timeout`; a body that is not a
/// usable chunk is a failed request ([`require_chunk_image`]).
async fn request_once<P: ChunkProvider>(
    provider: &P,
    (row, col, zoom): (u32, u32, u8),
    timeout: Duration,
) -> Result<Bytes, RequestError> {
    match tokio::time::timeout(timeout, provider.download_chunk(row, col, zoom)).await {
        Ok(Ok(body)) => require_chunk_image(body).map_err(RequestError::Failed),
        Ok(Err(e)) => Err(RequestError::Failed(e)),
        Err(_) => Err(RequestError::Timeout),
    }
}

/// Passes a downloaded body that is a usable chunk (an image `image` can
/// read, 256x256, judged from its header) and fails any other (#388).
///
/// A successful HTTP response whose body is not such an image (an error page
/// from a proxy, a CDN or a captive portal) is a failed download, retryable
/// like a transport error: a transient one gets its retries, and a
/// persistent one ends as a failed chunk, painted magenta in a tile that is
/// not cached. Either way it never reaches the chunk disk cache, where it
/// would be a hit on every later request. Pixel data is not read here, so a
/// body with a good header and bad data passes, and is caught when its tile
/// is assembled.
fn require_chunk_image(body: Bytes) -> Result<Bytes, ChunkDownloadError> {
    match chunk_image::check_header(&body) {
        Ok(()) => Ok(body),
        Err(reason) => Err(ChunkDownloadError::retryable(format!(
            "response is not a usable chunk: {reason}"
        ))),
    }
}

/// Spawns a fire-and-forget task to write chunk data to disk cache.
///
/// Emits `disk_write_started` when beginning and `disk_write_completed`
/// with byte count when finished.
fn spawn_cache_write<D>(
    disk_cache: Arc<D>,
    tile: TileCoord,
    chunk_row: u8,
    chunk_col: u8,
    data: Bytes,
    metrics: Option<MetricsClient>,
) where
    D: DiskCache,
{
    let bytes = data.len() as u64;
    tokio::spawn(async move {
        // Track disk write started
        metrics.disk_write_started();

        let _ = disk_cache
            .put(tile.row, tile.col, tile.zoom, chunk_row, chunk_col, data)
            .await;

        // Track disk write completed
        metrics.disk_write_completed(bytes, D::TIER);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::chunk_image::test_chunks::{encoded, error_page, jpeg};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::task::Poll;

    #[test]
    fn test_task_name() {
        let task = DownloadChunksTask::new(
            TILE,
            Arc::new(PanickingProvider),
            Arc::new(PanickingDiskCache),
        );
        assert_eq!(task.name(), "DownloadChunks");
    }

    struct PanickingProvider;
    impl ChunkProvider for PanickingProvider {
        fn download_chunk(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
        ) -> impl Future<Output = Result<Bytes, crate::executor::ChunkDownloadError>> + Send
        {
            async { panic!("provider must not be called for a cached tile") }
        }
        fn name(&self) -> &str {
            "panicking"
        }
    }

    struct PanickingDiskCache;
    impl DiskCache for PanickingDiskCache {
        fn get(
            &self,
            _tr: u32,
            _tc: u32,
            _z: u8,
            _cr: u8,
            _cc: u8,
        ) -> impl Future<Output = Option<Bytes>> + Send {
            async { panic!("chunk cache must not be read for a cached tile") }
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
            async { panic!("chunk cache must not be written for a cached tile") }
        }
        fn discard(
            &self,
            _tr: u32,
            _tc: u32,
            _z: u8,
            _cr: u8,
            _cc: u8,
        ) -> impl Future<Output = ()> + Send {
            async { panic!("chunk cache must not be discarded from for a cached tile") }
        }
    }

    #[tokio::test]
    async fn cached_tile_probe_hit_skips_the_download() {
        use crate::executor::JobId;
        use tokio_util::sync::CancellationToken;

        let task = DownloadChunksTask::new(
            TileCoord {
                row: 100,
                col: 200,
                zoom: 15,
            },
            Arc::new(PanickingProvider),
            Arc::new(PanickingDiskCache),
        );
        let mut ctx = TaskContext::new(JobId::new("test-job"), CancellationToken::new());
        let mut probe = TaskOutput::new();
        probe.set(crate::tasks::TILE_CACHED_KEY, true);
        ctx.add_task_output(crate::tasks::CACHED_TILE_PROBE_TASK.to_string(), probe);

        assert!(matches!(task.execute(&mut ctx).await, TaskResult::Success));
    }

    /// A job cancelled before its downloads start reports Cancelled and
    /// neither calls the provider nor reads the chunk cache.
    #[tokio::test]
    async fn a_job_cancelled_before_its_downloads_downloads_nothing() {
        use crate::executor::JobId;
        use tokio_util::sync::CancellationToken;

        let task = DownloadChunksTask::new(
            TILE,
            Arc::new(PanickingProvider),
            Arc::new(PanickingDiskCache),
        );
        let token = CancellationToken::new();
        token.cancel();
        let mut ctx = TaskContext::new(JobId::new("test-job"), token);

        assert!(matches!(
            task.execute(&mut ctx).await,
            TaskResult::Cancelled
        ));
    }

    /// A chunk cache with nothing in it that accepts every write.
    struct EmptyDiskCache;
    impl DiskCache for EmptyDiskCache {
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
            _tr: u32,
            _tc: u32,
            _z: u8,
            _cr: u8,
            _cc: u8,
        ) -> impl Future<Output = ()> + Send {
            async {}
        }
    }

    // ------------------------------------------------------------------
    // A body that is not a 256x256 image is a failed download (#388)
    // ------------------------------------------------------------------

    /// Answers each download with the next of its bodies, then repeats the
    /// last one, counting the calls.
    struct ScriptedProvider {
        bodies: Mutex<Vec<Bytes>>,
        calls: AtomicUsize,
    }
    impl ScriptedProvider {
        fn new(bodies: impl IntoIterator<Item = Bytes>) -> Self {
            let mut bodies: Vec<Bytes> = bodies.into_iter().collect();
            bodies.reverse();
            Self {
                bodies: Mutex::new(bodies),
                calls: AtomicUsize::new(0),
            }
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }
    impl ChunkProvider for ScriptedProvider {
        fn download_chunk(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
        ) -> impl Future<Output = Result<Bytes, crate::executor::ChunkDownloadError>> + Send
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut bodies = self.bodies.lock().unwrap();
            let body = if bodies.len() > 1 {
                bodies.pop().unwrap()
            } else {
                bodies[0].clone()
            };
            async move { Ok(body) }
        }
        fn name(&self) -> &str {
            "scripted"
        }
    }

    const TILE: TileCoord = TileCoord {
        row: 100,
        col: 200,
        zoom: 15,
    };

    /// Downloads chunk (3, 4) of [`TILE`] with three attempts, from an
    /// empty chunk cache.
    fn download_one(
        provider: &Arc<ScriptedProvider>,
    ) -> impl Future<Output = Result<ChunkData, ChunkError>> {
        let provider = Arc::clone(provider);
        async move {
            download_chunk_with_cache(
                TILE,
                3,
                4,
                provider,
                Arc::new(EmptyDiskCache),
                &policy(3, None, 1),
                None,
            )
            .await
        }
    }

    /// Attempts of 10 s, `max_retries` of them, with `permits` HTTP permits
    /// free for a hedge.
    fn policy(max_retries: u32, deadline: Option<Instant>, permits: usize) -> AttemptPolicy {
        AttemptPolicy {
            timeout: Duration::from_secs(10),
            max_retries,
            deadline,
            permits: Arc::new(tokio::sync::Semaphore::new(permits)),
        }
    }

    /// A download the test polls itself, on the paused clock it moves
    /// itself: nothing runs between polls, and time passes only when the
    /// test moves it. Tokio fires a timer on the first whole millisecond at
    /// or after its deadline.
    struct Driven<F: Future> {
        download: Pin<Box<F>>,
        start: Instant,
    }
    impl<F: Future> Driven<F> {
        fn new(download: F) -> Self {
            Self {
                download: Box::pin(download),
                start: Instant::now(),
            }
        }

        /// Polls the download once, at the time the clock shows.
        async fn poll(&mut self) -> Poll<F::Output> {
            futures::poll!(self.download.as_mut())
        }

        /// Moves the clock to `at` after the start, then polls once.
        async fn poll_at(&mut self, at: Duration) -> Poll<F::Output> {
            let to = self.start + at;
            assert!(to >= Instant::now(), "the clock only moves forward");
            tokio::time::advance(to - Instant::now()).await;
            self.poll().await
        }
    }

    /// The download's answer, which it must have given.
    fn answered<T>(poll: Poll<T>) -> T {
        match poll {
            Poll::Ready(answer) => answer,
            Poll::Pending => panic!("the download has not answered"),
        }
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// A chunk cache that holds every chunk as a usable JPEG.
    struct FullDiskCache;
    impl DiskCache for FullDiskCache {
        fn get(
            &self,
            _tr: u32,
            _tc: u32,
            _z: u8,
            _cr: u8,
            _cc: u8,
        ) -> impl Future<Output = Option<Bytes>> + Send {
            async { Some(jpeg()) }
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
            _tr: u32,
            _tc: u32,
            _z: u8,
            _cr: u8,
            _cc: u8,
        ) -> impl Future<Output = ()> + Send {
            async {}
        }
    }

    /// Reads chunk (3, 4) of [`TILE`] where the chunk cache holds it.
    async fn read_cached() -> Result<ChunkData, ChunkError> {
        download_chunk_with_cache(
            TILE,
            3,
            4,
            Arc::new(PanickingProvider),
            Arc::new(FullDiskCache),
            &policy(3, None, 1),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn a_cached_chunk_is_read_not_downloaded() {
        let chunk = read_cached().await.ok().unwrap();

        assert_eq!((chunk.row, chunk.col), (3, 4));
        assert_eq!(chunk.data, jpeg());
    }

    /// The caller writes a chunk to the chunk cache when it was downloaded,
    /// not when it was read from there.
    #[tokio::test]
    async fn a_downloaded_chunk_is_marked_for_the_cache_and_a_cached_one_is_not() {
        let provider = Arc::new(ScriptedProvider::new([jpeg()]));

        let downloaded = download_one(&provider).await.ok().unwrap();
        let cached = read_cached().await.ok().unwrap();

        assert!(downloaded.downloaded);
        assert!(!cached.downloaded);
    }

    /// A usable body is the chunk, marked downloaded, which its caller
    /// writes to the chunk cache.
    #[tokio::test]
    async fn a_usable_chunk_is_cached() {
        let provider = Arc::new(ScriptedProvider::new([jpeg()]));

        let chunk = download_one(&provider).await.ok().unwrap();

        assert_eq!(chunk.data, jpeg());
        assert!(chunk.downloaded);
        assert_eq!(provider.calls(), 1);
    }

    /// An error page is retried after the backoff, and only the retry's
    /// image is the chunk, the one the caller writes to the chunk cache.
    #[tokio::test(start_paused = true)]
    async fn a_non_image_body_is_retried_and_never_cached() {
        let provider = Arc::new(ScriptedProvider::new([error_page(), jpeg()]));
        let mut download = Driven::new(download_one(&provider));

        assert!(download.poll().await.is_pending(), "backing off");
        assert_eq!(provider.calls(), 1);
        let chunk = answered(download.poll_at(ms(200)).await).ok().unwrap();

        assert_eq!(chunk.data, jpeg(), "the retry's image is the chunk");
        assert!(chunk.downloaded);
        assert_eq!(provider.calls(), 2, "the error page is retried");
    }

    /// A chunk that fails carries no body, so nothing reaches the chunk
    /// cache.
    #[tokio::test(start_paused = true)]
    async fn a_persistent_non_image_body_fails_the_chunk_after_its_retries() {
        let provider = Arc::new(ScriptedProvider::new([error_page()]));
        let mut download = Driven::new(download_one(&provider));

        assert!(download.poll().await.is_pending());
        assert!(download.poll_at(ms(200)).await.is_pending());
        let error = answered(download.poll_at(ms(600)).await).err().unwrap();

        assert_eq!(provider.calls(), 3, "every attempt is spent");
        assert_eq!(error.attempts, 3);
        assert!(
            error.error.contains("not an image"),
            "the failure says why: {}",
            error.error
        );
    }

    #[test]
    fn a_body_that_is_not_a_chunk_is_a_retryable_failure() {
        assert_eq!(require_chunk_image(jpeg()).ok(), Some(jpeg()));

        let error = require_chunk_image(error_page()).unwrap_err();
        assert!(error.is_retryable);
        assert!(!error.no_imagery);
        assert!(
            error.message.contains("not a usable chunk") && error.message.contains("not an image"),
            "{}",
            error.message
        );
    }

    // ------------------------------------------------------------------
    // What follows a failed attempt (#388, #523)
    // ------------------------------------------------------------------

    fn failed(error: crate::executor::ChunkDownloadError) -> FailedAttempt {
        failed_attempt(RequestError::Failed(error))
    }

    #[test]
    fn a_retryable_failure_before_the_last_attempt_is_retried() {
        let unavailable = failed(crate::executor::ChunkDownloadError::retryable("HTTP 503"));
        assert_eq!(
            after_failure(1, 3, &unavailable),
            AfterFailure::Retry { backoff: ms(200) }
        );
        assert_eq!(
            after_failure(2, 3, &unavailable),
            AfterFailure::Retry { backoff: ms(400) }
        );
        assert_eq!(
            after_failure(1, 3, &failed_attempt(RequestError::Timeout)),
            AfterFailure::Retry { backoff: ms(200) }
        );
    }

    #[test]
    fn the_last_attempt_gives_up() {
        let unavailable = failed(crate::executor::ChunkDownloadError::retryable("HTTP 503"));
        assert_eq!(after_failure(3, 3, &unavailable), AfterFailure::GiveUp);

        let timeout = failed_attempt(RequestError::Timeout);
        assert_eq!(after_failure(3, 3, &timeout), AfterFailure::GiveUp);
        assert_eq!(
            timeout,
            FailedAttempt {
                message: "timeout".into(),
                no_imagery: false,
                retryable: true,
            }
        );
    }

    #[test]
    fn a_failure_that_will_not_clear_gives_up_at_once() {
        let no_imagery = failed(crate::executor::ChunkDownloadError::no_imagery("HTTP 404"));
        assert_eq!(after_failure(1, 3, &no_imagery), AfterFailure::GiveUp);
        assert!(no_imagery.no_imagery);
        assert_eq!(no_imagery.message, "HTTP 404");

        let invalid = failed(crate::executor::ChunkDownloadError::permanent(
            "invalid response",
        ));
        assert_eq!(after_failure(1, 3, &invalid), AfterFailure::GiveUp);
        assert!(!invalid.no_imagery);
    }

    // ------------------------------------------------------------------
    // A chunk with no imagery is told apart from one that may clear (#523)
    // ------------------------------------------------------------------

    /// Answers every download with the same error, counting the calls.
    struct FailingProvider {
        error: crate::executor::ChunkDownloadError,
        calls: AtomicUsize,
    }
    impl FailingProvider {
        fn new(error: crate::executor::ChunkDownloadError) -> Arc<Self> {
            Arc::new(Self {
                error,
                calls: AtomicUsize::new(0),
            })
        }
    }
    impl ChunkProvider for FailingProvider {
        fn download_chunk(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
        ) -> impl Future<Output = Result<Bytes, crate::executor::ChunkDownloadError>> + Send
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let error = self.error.clone();
            async move { Err(error) }
        }
        fn name(&self) -> &str {
            "failing"
        }
    }

    /// Downloads chunk (3, 4) of [`TILE`] with three attempts, from an
    /// empty chunk cache.
    fn download_failing(
        provider: &Arc<FailingProvider>,
    ) -> impl Future<Output = Result<ChunkData, ChunkError>> {
        let provider = Arc::clone(provider);
        async move {
            download_chunk_with_cache(
                TILE,
                3,
                4,
                provider,
                Arc::new(EmptyDiskCache),
                &policy(3, None, 1),
                None,
            )
            .await
        }
    }

    #[tokio::test]
    async fn a_chunk_with_no_imagery_fails_at_once_as_no_imagery() {
        let provider =
            FailingProvider::new(crate::executor::ChunkDownloadError::no_imagery("HTTP 404"));

        let error = download_failing(&provider).await.err().unwrap();

        assert!(error.no_imagery);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1, "never retried");
    }

    #[tokio::test(start_paused = true)]
    async fn a_chunk_failing_for_a_reason_that_may_clear_is_not_no_imagery() {
        let retryable =
            FailingProvider::new(crate::executor::ChunkDownloadError::retryable("HTTP 503"));
        let mut download = Driven::new(download_failing(&retryable));
        assert!(download.poll().await.is_pending());
        assert!(download.poll_at(ms(200)).await.is_pending());
        let error = answered(download.poll_at(ms(600)).await).err().unwrap();
        assert!(!error.no_imagery, "retried to the end");
        assert_eq!(retryable.calls.load(Ordering::SeqCst), 3);

        let permanent = FailingProvider::new(crate::executor::ChunkDownloadError::permanent(
            "invalid response",
        ));
        let error = answered(Driven::new(download_failing(&permanent)).poll().await)
            .err()
            .unwrap();
        assert!(!error.no_imagery, "given up at once");
        assert_eq!(permanent.calls.load(Ordering::SeqCst), 1);
    }

    fn chunk_error(no_imagery: bool) -> ChunkError {
        ChunkError {
            row: 3,
            col: 4,
            attempts: 1,
            error: "HTTP 404".into(),
            no_imagery,
        }
    }

    /// A tile's results with every chunk but (3, 4) downloaded.
    fn all_but_one_downloaded() -> ChunkResults {
        let mut results = ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                if (row, col) != (3, 4) {
                    results.add_success(row, col, jpeg());
                }
            }
        }
        results
    }

    /// A tile has all its imagery when every chunk is accounted for and
    /// each failure is "no imagery", so the 255 other chunks are there.
    #[test]
    fn a_chunk_error_with_no_imagery_is_recorded_as_no_imagery() {
        let mut water = all_but_one_downloaded();
        record_chunk(&mut water, Err(chunk_error(true)));
        assert_eq!(water.failure_count(), 1);
        assert!(water.has_all_available_imagery());

        let mut failed = all_but_one_downloaded();
        record_chunk(&mut failed, Err(chunk_error(false)));
        assert_eq!(failed.failure_count(), 1);
        assert!(!failed.has_all_available_imagery());
    }

    /// A job cancelled while its chunks downloaded ends `Cancelled`, never
    /// as a success carrying the chunks it got; otherwise the chunks go to
    /// the next task.
    #[test]
    fn a_download_ends_cancelled_when_its_job_was_cancelled_and_with_its_chunks_otherwise() {
        assert!(matches!(
            downloads_end(true, all_but_one_downloaded()),
            TaskResult::Cancelled
        ));

        let TaskResult::SuccessWithOutput(output) = downloads_end(false, all_but_one_downloaded())
        else {
            panic!("a download not cancelled succeeds with its chunks");
        };
        let chunks: &ChunkResults = output.get(OUTPUT_KEY_CHUNKS).unwrap();
        assert_eq!(chunks.success_count(), 255);
        assert_eq!(chunks.failure_count(), 0);
        assert_eq!(chunks.get(0, 0), Some(&jpeg()[..]));
    }

    #[test]
    fn a_chunk_is_recorded_with_its_body() {
        let mut results = ChunkResults::new();
        record_chunk(
            &mut results,
            Ok(ChunkData {
                row: 3,
                col: 4,
                data: jpeg(),
                downloaded: true,
            }),
        );

        assert_eq!(results.success_count(), 1);
        assert_eq!(results.failure_count(), 0);
        let chunk = &results.successes[0];
        assert_eq!((chunk.row, chunk.col), (3, 4));
        assert_eq!(chunk.data, jpeg());
    }

    /// The tile's results say which failures had no imagery, so a tile over
    /// open water has all the imagery there is.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_of_no_imagery_chunks_has_all_available_imagery() {
        let provider =
            FailingProvider::new(crate::executor::ChunkDownloadError::no_imagery("HTTP 404"));
        let config = DownloadConfig {
            max_retries: 3,
            ..DownloadConfig::default()
        };

        let results = download_all_chunks(
            TILE,
            provider,
            Arc::new(EmptyDiskCache),
            &config,
            None,
            None,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;

        assert_eq!(results.failure_count(), 256);
        assert!(results.has_all_available_imagery());
    }

    /// A chunk that fails carries no body, so nothing reaches the chunk
    /// cache.
    #[tokio::test(start_paused = true)]
    async fn a_wrong_sized_image_is_retried_and_never_cached() {
        let big = encoded(512, 512, image::ImageFormat::Jpeg);
        let provider = Arc::new(ScriptedProvider::new([big]));
        let mut download = Driven::new(download_one(&provider));

        assert!(download.poll().await.is_pending());
        assert!(download.poll_at(ms(200)).await.is_pending());
        let error = answered(download.poll_at(ms(600)).await).err().unwrap();

        assert_eq!(provider.calls(), 3);
        assert!(error.error.contains("512x512"), "{}", error.error);
    }

    /// Counts downloads in flight: incremented when a download starts and
    /// decremented when its future is dropped, however that happens.
    struct InFlightGuard(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A provider whose downloads never complete, like a stalled network.
    struct StallingProvider {
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl ChunkProvider for StallingProvider {
        fn download_chunk(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
        ) -> impl Future<Output = Result<Bytes, crate::executor::ChunkDownloadError>> + Send
        {
            self.in_flight
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let guard = InFlightGuard(Arc::clone(&self.in_flight));
            async move {
                let _guard = guard;
                std::future::pending::<()>().await;
                unreachable!()
            }
        }
        fn name(&self) -> &str {
            "stalling"
        }
    }

    /// Issue #300: a killed job must stop downloading. Cancelling the job's
    /// token while chunk downloads are in flight must end the task promptly
    /// and drop every download, not wait for the last one to finish.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn cancellation_aborts_in_flight_chunk_downloads() {
        use crate::executor::JobId;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_util::sync::CancellationToken;

        let in_flight = Arc::new(AtomicUsize::new(0));
        let task = DownloadChunksTask::with_config(
            TileCoord {
                row: 100,
                col: 200,
                zoom: 15,
            },
            Arc::new(StallingProvider {
                in_flight: Arc::clone(&in_flight),
            }),
            Arc::new(EmptyDiskCache),
            DownloadConfig {
                // Longer than the test's own deadline, so only cancellation
                // can end the downloads.
                request_timeout: Duration::from_secs(60),
                ..DownloadConfig::default()
            },
        );
        let token = CancellationToken::new();
        let mut ctx = TaskContext::new(JobId::new("test-job"), token.clone());

        // Kill the job once the downloads are under way.
        let killer = {
            let in_flight = Arc::clone(&in_flight);
            tokio::spawn(async move {
                while in_flight.load(Ordering::SeqCst) < 256 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                token.cancel();
            })
        };

        let result = tokio::time::timeout(Duration::from_secs(5), task.execute(&mut ctx))
            .await
            .expect("a cancelled task must return promptly, not wait for its downloads");
        killer.await.unwrap();

        assert!(
            matches!(result, TaskResult::Cancelled),
            "expected Cancelled, got {result:?}"
        );
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            0,
            "every chunk download must be dropped when the task is cancelled"
        );
    }

    // ------------------------------------------------------------------
    // Hedged demand chunks (#491)
    // ------------------------------------------------------------------

    #[test]
    fn a_hedge_goes_out_a_third_of_the_way_to_the_deadline() {
        let ms = Duration::from_millis;
        for (remaining, expected) in [
            (ms(10_000), Some(ms(10_000) / 3)),
            (ms(9_500), Some(ms(9_500) / 3)),
            // The hedge has exactly MIN_HEDGE_WINDOW left: still sent.
            (ms(1_500), Some(ms(500))),
            // Too close to the deadline for a hedge to answer in time.
            (ms(1_400), None),
            (ms(0), None),
        ] {
            assert_eq!(hedge_delay(remaining), expected, "remaining {remaining:?}");
        }
    }

    #[test]
    fn a_hedge_needs_a_deadline_far_enough_away() {
        let t0 = Instant::now();
        assert_eq!(policy(3, None, 1).hedge_delay_at(t0), None, "no deadline");
        assert_eq!(
            policy(3, Some(t0 + ms(10_000)), 1).hedge_delay_at(t0),
            Some(ms(10_000) / 3)
        );
        assert_eq!(
            policy(3, Some(t0 + ms(1_400)), 1).hedge_delay_at(t0),
            None,
            "too close to the deadline"
        );
        assert_eq!(
            policy(3, Some(t0), 1).hedge_delay_at(t0 + ms(1_000)),
            None,
            "past the deadline"
        );
    }

    /// One step of a [`PlannedProvider`]'s plan.
    #[derive(Clone)]
    enum Step {
        /// Never answers, like a stalled connection.
        Stall,
        /// Answers with this body after this long.
        After(Duration, Bytes),
    }

    /// Answers each download with the next step of its plan, then repeats
    /// the last one, counting calls and downloads still in flight.
    struct PlannedProvider {
        plan: Mutex<Vec<Step>>,
        calls: AtomicUsize,
        in_flight: Arc<AtomicUsize>,
    }
    impl PlannedProvider {
        fn new(plan: impl IntoIterator<Item = Step>) -> Arc<Self> {
            let mut plan: Vec<Step> = plan.into_iter().collect();
            plan.reverse();
            Arc::new(Self {
                plan: Mutex::new(plan),
                calls: AtomicUsize::new(0),
                in_flight: Arc::new(AtomicUsize::new(0)),
            })
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }
    impl ChunkProvider for PlannedProvider {
        fn download_chunk(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
        ) -> impl Future<Output = Result<Bytes, crate::executor::ChunkDownloadError>> + Send
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            let guard = InFlightGuard(Arc::clone(&self.in_flight));
            let step = {
                let mut plan = self.plan.lock().unwrap();
                if plan.len() > 1 {
                    plan.pop().unwrap()
                } else {
                    plan[0].clone()
                }
            };
            async move {
                let _guard = guard;
                match step {
                    Step::Stall => std::future::pending().await,
                    Step::After(delay, body) => {
                        tokio::time::sleep(delay).await;
                        Ok(body)
                    }
                }
            }
        }
        fn name(&self) -> &str {
            "planned"
        }
    }

    fn at_once() -> Step {
        Step::After(Duration::ZERO, jpeg())
    }

    /// Downloads chunk (3, 4) of [`TILE`] under `policy`, from an empty
    /// chunk cache.
    fn download_planned<'a>(
        provider: &Arc<PlannedProvider>,
        policy: &'a AttemptPolicy,
    ) -> impl Future<Output = Result<ChunkData, ChunkError>> + 'a {
        download_chunk_with_cache(
            TILE,
            3,
            4,
            Arc::clone(provider),
            Arc::new(EmptyDiskCache),
            policy,
            None,
        )
    }

    fn deadline_in(secs: f64) -> Option<Instant> {
        Some(Instant::now() + Duration::from_secs_f64(secs))
    }

    /// Past the hedge delay of a 10 s budget (10 s / 3), on tokio's
    /// millisecond timer.
    const HEDGED_AT: Duration = Duration::from_millis(3_334);

    #[tokio::test(start_paused = true)]
    async fn a_stalled_demand_chunk_is_rescued_by_a_hedge() {
        let provider = PlannedProvider::new([Step::Stall, at_once()]);
        let policy = policy(3, deadline_in(10.0), 1);
        let mut download = Driven::new(download_planned(&provider, &policy));

        assert!(download.poll().await.is_pending());
        assert_eq!(provider.calls(), 1, "no hedge before a third of the budget");
        let chunk = answered(download.poll_at(HEDGED_AT).await).ok().unwrap();

        assert_eq!(chunk.data, jpeg(), "served by the hedge");
        assert_eq!(provider.calls(), 2, "the stalled request and its hedge");
        assert_eq!(
            provider.in_flight.load(Ordering::SeqCst),
            0,
            "the loser is dropped"
        );
        assert!(chunk.downloaded, "one write, by the caller");
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_deadline_a_stalled_chunk_waits_out_its_timeout() {
        let provider = PlannedProvider::new([Step::Stall, at_once()]);
        let policy = policy(3, None, 1);
        let mut download = Driven::new(download_planned(&provider, &policy));

        assert!(download.poll().await.is_pending());
        assert!(download.poll_at(HEDGED_AT).await.is_pending());
        assert_eq!(provider.calls(), 1, "no hedge without a deadline");
        assert!(
            download.poll_at(ms(10_000)).await.is_pending(),
            "timed out, backing off"
        );
        let result = answered(download.poll_at(ms(10_200)).await);

        assert!(result.is_ok(), "the retry answers");
        assert_eq!(provider.calls(), 2, "the timed out attempt and its retry");
    }

    #[tokio::test(start_paused = true)]
    async fn a_chunk_that_answers_before_the_hedge_delay_is_not_hedged() {
        let provider = PlannedProvider::new([Step::After(ms(1_000), jpeg()), at_once()]);
        let policy = policy(3, deadline_in(10.0), 1);
        let mut download = Driven::new(download_planned(&provider, &policy));

        assert!(download.poll().await.is_pending());
        let result = answered(download.poll_at(ms(1_000)).await);

        assert!(result.is_ok());
        assert_eq!(provider.calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_first_request_that_answers_first_is_kept() {
        let provider = PlannedProvider::new([Step::After(ms(4_000), jpeg()), Step::Stall]);
        let policy = policy(3, deadline_in(10.0), 1);
        let mut download = Driven::new(download_planned(&provider, &policy));

        assert!(download.poll().await.is_pending());
        assert!(download.poll_at(HEDGED_AT).await.is_pending());
        assert_eq!(provider.calls(), 2, "a hedge went out beside it");
        let chunk = answered(download.poll_at(ms(4_000)).await).ok().unwrap();

        assert_eq!(chunk.data, jpeg(), "the first request's answer");
        assert_eq!(
            provider.in_flight.load(Ordering::SeqCst),
            0,
            "the hedge is dropped"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn no_hedge_is_sent_too_close_to_the_deadline() {
        let provider = PlannedProvider::new([Step::Stall, at_once()]);
        let policy = policy(1, deadline_in(1.4), 1);
        let mut download = Driven::new(download_planned(&provider, &policy));

        assert!(download.poll().await.is_pending());
        assert!(download.poll_at(ms(1_400)).await.is_pending());
        let result = answered(download.poll_at(ms(10_000)).await);

        assert_eq!(result.err().unwrap().error, "timeout");
        assert_eq!(provider.calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hedge_waits_for_an_http_permit() {
        let provider = PlannedProvider::new([Step::After(ms(6_000), jpeg()), at_once()]);
        let policy = policy(3, deadline_in(10.0), 0);
        let mut download = Driven::new(download_planned(&provider, &policy));

        assert!(download.poll().await.is_pending());
        assert!(download.poll_at(HEDGED_AT).await.is_pending());
        let result = answered(download.poll_at(ms(6_000)).await);

        assert!(result.is_ok(), "the first request's answer");
        assert_eq!(
            provider.calls(),
            1,
            "no permit came free, so no hedge went out"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn when_both_requests_fail_the_chunk_is_retried() {
        let provider = PlannedProvider::new([
            Step::After(ms(4_000), error_page()),
            Step::After(ms(1_000), error_page()),
            at_once(),
        ]);
        let policy = policy(3, deadline_in(10.0), 1);
        let mut download = Driven::new(download_planned(&provider, &policy));

        assert!(download.poll().await.is_pending());
        assert!(download.poll_at(HEDGED_AT).await.is_pending());
        assert_eq!(provider.calls(), 2, "the hedge went out");
        assert!(
            download.poll_at(ms(4_000)).await.is_pending(),
            "the first failed, the hedge has not answered"
        );
        assert!(
            download.poll_at(ms(4_334)).await.is_pending(),
            "both failed, backing off"
        );
        assert_eq!(provider.calls(), 2);
        let result = answered(download.poll_at(ms(4_534)).await);

        assert!(result.is_ok(), "the second attempt answers");
        assert_eq!(provider.calls(), 3);
    }

    /// #300 holds with hedges in flight: a killed job drops both requests of
    /// every chunk and returns every HTTP permit.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn cancellation_aborts_hedges_too() {
        use crate::executor::JobId;
        use tokio_util::sync::CancellationToken;

        let provider = PlannedProvider::new([Step::Stall]);
        let config = DownloadConfig {
            request_timeout: Duration::from_secs(60),
            ..DownloadConfig::default()
        };
        let permits = Arc::clone(&config.http_semaphore);
        let capacity = permits.available_permits();
        let task = DownloadChunksTask::with_config(
            TILE,
            Arc::clone(&provider),
            Arc::new(EmptyDiskCache),
            config,
        )
        .with_deadline(Instant::now() + Duration::from_secs(10));
        let token = CancellationToken::new();
        let mut ctx = TaskContext::new(JobId::new("test-job"), token.clone());

        let killer = {
            let in_flight = Arc::clone(&provider.in_flight);
            tokio::spawn(async move {
                while in_flight.load(Ordering::SeqCst) < 2 * 256 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                token.cancel();
            })
        };

        let result = tokio::time::timeout(Duration::from_secs(30), task.execute(&mut ctx))
            .await
            .expect("a cancelled task returns promptly");
        killer.await.unwrap();

        assert!(matches!(result, TaskResult::Cancelled), "got {result:?}");
        assert_eq!(provider.calls(), 2 * 256, "every chunk was hedged once");
        assert_eq!(provider.in_flight.load(Ordering::SeqCst), 0);
        assert_eq!(
            permits.available_permits(),
            capacity,
            "every permit is back"
        );
    }
}
