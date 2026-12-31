//! Core traits for the job executor framework.
//!
//! This module contains the abstract traits that define the contracts between
//! the executor framework and concrete implementations. These traits enable
//! dependency injection and testability.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────┐
//! │                     Job Executor                             │
//! │                                                              │
//! │  Jobs & Tasks depend on these trait abstractions:           │
//! │  • ChunkProvider - Download imagery chunks                   │
//! │  • TextureEncoderAsync - Encode DDS textures                │
//! │  • MemoryCache - Fast tile-level caching                    │
//! │  • DiskCache - Persistent chunk-level caching               │
//! │  • BlockingExecutor - CPU-bound work execution              │
//! └─────────────────────────────────────────────────────────────┘
//!                              │
//!                              ▼
//! ┌─────────────────────────────────────────────────────────────┐
//! │                   Adapter Implementations                    │
//! │                                                              │
//! │  Concrete types that implement these traits:                │
//! │  • AsyncProviderAdapter → ChunkProvider                     │
//! │  • DdsEncoder → TextureEncoderAsync                         │
//! │  • MemoryCacheBridge → MemoryCache                          │
//! │  • DdsDiskCacheBridge → DdsDiskCache                        │
//! │  • DiskCacheBridge → DiskCache                              │
//! │  • TokioExecutor → BlockingExecutor                         │
//! └─────────────────────────────────────────────────────────────┘
//! ```

use super::resource_pool::ResourcePermit;
use crate::cache::DiskTier;
use crate::dds::ChunkRowSource;
use bytes::Bytes;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

// ============================================================================
// Chunk Provider Trait
// ============================================================================

/// Trait for async chunk providers.
///
/// Implementations download individual 256x256 JPEG chunks from satellite
/// imagery services (Bing, Google, etc.).
///
/// # Example
///
/// ```ignore
/// use xearthlayer::executor::ChunkProvider;
///
/// async fn download_tile<P: ChunkProvider>(provider: &P) {
///     // Download a chunk at zoom 16
///     let data = provider.download_chunk(12345, 67890, 16).await?;
///     println!("Downloaded {} bytes", data.len());
/// }
/// ```
pub trait ChunkProvider: Send + Sync + 'static {
    /// Downloads a chunk asynchronously.
    ///
    /// # Arguments
    ///
    /// * `row` - Global row coordinate at chunk resolution
    /// * `col` - Global column coordinate at chunk resolution
    /// * `zoom` - Zoom level (chunk zoom, typically tile_zoom + 4)
    ///
    /// # Returns
    ///
    /// Raw image data (JPEG) on success.
    fn download_chunk(
        &self,
        row: u32,
        col: u32,
        zoom: u8,
    ) -> impl Future<Output = Result<Bytes, ChunkDownloadError>> + Send;

    /// Returns the provider name for logging.
    fn name(&self) -> &str;
}

/// Errors from chunk downloads.
#[derive(Debug, Clone)]
pub struct ChunkDownloadError {
    /// Human-readable error message.
    pub message: String,
    /// Whether this error is retryable (transient) or permanent.
    pub is_retryable: bool,
    /// The provider has no imagery at this position and never will: it
    /// answered HTTP 404, which every shipped provider sends only for "no
    /// tile here" (#301). Always permanent. A tile missing only such chunks
    /// (water, mostly) is as whole as it can ever be (#523).
    pub no_imagery: bool,
}

impl ChunkDownloadError {
    /// Creates a retryable error (transient failure like network timeout).
    pub fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            is_retryable: true,
            no_imagery: false,
        }
    }

    /// Creates a permanent error (won't succeed on retry).
    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            is_retryable: false,
            no_imagery: false,
        }
    }

    /// Creates the permanent error of a position the provider has no
    /// imagery for (HTTP 404, #301, #523).
    pub fn no_imagery(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            is_retryable: false,
            no_imagery: true,
        }
    }
}

impl std::fmt::Display for ChunkDownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ChunkDownloadError {}

// ============================================================================
// Texture Encoder Trait
// ============================================================================

/// Trait for async texture encoding.
///
/// A job builds its tile through [`encode_tile`](Self::encode_tile), which
/// is awaited and takes the job's cancellation token (#422). CPU work runs
/// on the blocking executor the task hands it, under the task's CPU permit,
/// as it always has; an encoder that sends the tile to a GPU awaits its
/// worker instead, so no blocking thread is parked while it waits.
pub trait TextureEncoderAsync: Send + Sync + 'static {
    /// The whole encode of an RGBA image to DDS, on the calling thread.
    ///
    /// CPU-intensive: call it through `BlockingExecutor::execute_blocking`
    /// (the default [`encode`](Self::encode) does).
    fn encode_blocking(&self, image: image::RgbaImage) -> Result<Vec<u8>, TextureEncodeError>;

    /// Encodes an RGBA image to DDS for a job whose token is `cancel`,
    /// running CPU work on `blocking` (#422).
    ///
    /// The outer error is the blocking executor's (a panic, a shutdown);
    /// the inner one the encode's. An encode skipped because the job was
    /// cancelled before it started is an inner error, and the job is then
    /// cancelled. The default runs [`encode_blocking`](Self::encode_blocking)
    /// on `blocking`, whatever `cancel` says: an encode that has started is
    /// finished, as the CPU encoders always have.
    fn encode<X: BlockingExecutor>(
        self: &Arc<Self>,
        image: image::RgbaImage,
        cancel: &CancellationToken,
        blocking: &X,
    ) -> impl Future<Output = Result<Result<Vec<u8>, TextureEncodeError>, ExecutorError>> + Send
    {
        let _ = cancel;
        let encoder = Arc::clone(self);
        blocking.execute_blocking(move || encoder.encode_blocking(image))
    }

    /// Whether [`encode_tile`](Self::encode_tile) puts lent CPU permits to
    /// work (#450). When `false` the build task borrows none.
    fn uses_build_helpers(&self) -> bool {
        false
    }

    /// Builds a tile from its chunk rows and encodes it (#449). The default
    /// assembles the whole image and encodes it with
    /// [`encode`](Self::encode); `DdsEncoder` builds one chunk row at a time
    /// on the CPU.
    fn encode_tile<X: BlockingExecutor>(
        self: &Arc<Self>,
        tile: TileBuild,
        cancel: &CancellationToken,
        blocking: &X,
    ) -> impl Future<Output = Result<Result<EncodedTile, TextureEncodeError>, ExecutorError>> + Send
    {
        encode_canvas(self, tile, cancel, blocking)
    }
}

/// What the build task hands the encoder for one tile (#449, #450).
pub struct TileBuild {
    /// The tile's chunk rows.
    pub source: Arc<dyn ChunkRowSource>,
    /// Idle CPU permits lent to this build, one helper thread each, each
    /// returned when its helper finds no chunk row left (#450).
    pub helpers: Vec<ResourcePermit>,
    /// The executor's shutdown token, the one thing that stops a build
    /// between chunk rows; a job's cancel lets it finish (#385).
    pub stop: CancellationToken,
}

/// An encoded tile and where its time went, each summed over every thread
/// that worked on it: decoding chunks into chunk rows, and downsampling and
/// compressing.
pub struct EncodedTile {
    pub dds: Vec<u8>,
    pub decode: Duration,
    pub encode: Duration,
}

impl std::fmt::Debug for EncodedTile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncodedTile")
            .field("dds", &format_args!("{} bytes", self.dds.len()))
            .field("decode", &self.decode)
            .field("encode", &self.encode)
            .finish()
    }
}

/// [`TextureEncoderAsync::encode_tile`]'s default: the tile assembled as one
/// image on `blocking`, then [`TextureEncoderAsync::encode`]. The helpers
/// are returned at once and the stop token is not read.
pub(crate) async fn encode_canvas<E, X>(
    encoder: &Arc<E>,
    tile: TileBuild,
    cancel: &CancellationToken,
    blocking: &X,
) -> Result<Result<EncodedTile, TextureEncodeError>, ExecutorError>
where
    E: TextureEncoderAsync + ?Sized,
    X: BlockingExecutor,
{
    let TileBuild {
        source,
        helpers,
        stop: _,
    } = tile;
    drop(helpers);
    let started = Instant::now();
    let image = blocking
        .execute_blocking(move || crate::dds::assemble_canvas(source.as_ref()))
        .await?;
    let decode = started.elapsed();
    let started = Instant::now();
    Ok(encoder
        .encode(image, cancel, blocking)
        .await?
        .map(|dds| EncodedTile {
            dds,
            decode,
            encode: started.elapsed(),
        }))
}

/// Errors from texture encoding.
#[derive(Debug, Clone)]
pub struct TextureEncodeError {
    /// Human-readable error message.
    pub message: String,
}

impl TextureEncodeError {
    /// Creates a new texture encode error.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for TextureEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for TextureEncodeError {}

impl From<crate::dds::DdsError> for TextureEncodeError {
    fn from(e: crate::dds::DdsError) -> Self {
        Self::new(e.to_string())
    }
}

// ============================================================================
// Memory Cache Trait
// ============================================================================

/// Trait for memory cache (tile-level).
///
/// Memory cache stores complete DDS tiles for fast repeated access.
/// Operations are async to support non-blocking cache implementations
/// that are safe to use from async contexts.
///
/// # Important
///
/// Implementations MUST be async-safe and not block the calling thread.
/// Using `std::sync::Mutex` or other blocking primitives in async code
/// can cause deadlocks by starving the Tokio runtime.
pub trait MemoryCache: Send + Sync + 'static {
    /// Gets a tile from the cache.
    ///
    /// Returns `Some(data)` if the tile is cached, `None` otherwise.
    fn get(&self, row: u32, col: u32, zoom: u8) -> impl Future<Output = Option<Bytes>> + Send;

    /// Stores a tile in the cache.
    ///
    /// Eviction of old entries happens automatically based on the
    /// cache's eviction policy.
    fn put(&self, row: u32, col: u32, zoom: u8, data: Bytes) -> impl Future<Output = ()> + Send;

    /// Returns current cache size in bytes.
    fn size_bytes(&self) -> usize;

    /// Returns number of cached tiles.
    fn entry_count(&self) -> usize;
}

// ============================================================================
// Disk Cache Trait
// ============================================================================

/// Trait for disk cache (chunk-level).
///
/// Disk cache stores individual imagery chunks for persistence across
/// sessions. Operations are async since they involve disk I/O.
pub trait DiskCache: Send + Sync + 'static {
    /// The cache tier this trait writes to. Derived rather than declared at
    /// call sites so a wrong tier cannot be typed by hand — see issue #216.
    const TIER: DiskTier = DiskTier::Chunk;

    /// Gets a chunk from the cache.
    ///
    /// # Arguments
    ///
    /// * `tile_row`, `tile_col` - Tile coordinates
    /// * `zoom` - Tile zoom level
    /// * `chunk_row`, `chunk_col` - Chunk position within tile (0-15)
    fn get(
        &self,
        tile_row: u32,
        tile_col: u32,
        zoom: u8,
        chunk_row: u8,
        chunk_col: u8,
    ) -> impl Future<Output = Option<Bytes>> + Send;

    /// Stores a chunk in the cache.
    fn put(
        &self,
        tile_row: u32,
        tile_col: u32,
        zoom: u8,
        chunk_row: u8,
        chunk_col: u8,
        data: Bytes,
    ) -> impl Future<Output = Result<(), std::io::Error>> + Send;

    /// Removes a chunk its reader found unusable, so the next request for it
    /// downloads it again.
    ///
    /// The chunk tier's own validator sees bytes only; whether they decode
    /// to a 256x256 image is found by the task that assembles the tile,
    /// which calls this for every chunk that does not (#388). Invariant 3 of
    /// the cache integrity model (`docs/dev/cache-integrity-design.md`): a
    /// rejected entry is deleted, not left in place, or every later read
    /// rejects it again and its tile can never be cached.
    ///
    /// Discarding a chunk that is not cached is not an error. A failure to
    /// delete is logged, not returned: the caller has already stopped
    /// trusting the entry.
    fn discard(
        &self,
        tile_row: u32,
        tile_col: u32,
        zoom: u8,
        chunk_row: u8,
        chunk_col: u8,
    ) -> impl Future<Output = ()> + Send;
}

// ============================================================================
// DDS Disk Cache Trait
// ============================================================================

/// Trait for DDS disk cache (tile-level, persistent).
///
/// DDS disk cache stores complete encoded DDS tiles on disk for fast re-serving
/// when evicted from memory. Sits between memory and chunk disk in the cache
/// hierarchy: memory → DDS disk → chunk disk → network.
///
/// Uses the same tile-level key space as [`MemoryCache`] but backed by disk
/// storage with LRU eviction.
pub trait DdsDiskCache: Send + Sync + 'static {
    /// The cache tier this trait writes to. Derived rather than declared at
    /// call sites so a wrong tier cannot be typed by hand — see issue #216.
    const TIER: DiskTier = DiskTier::Dds;

    /// Gets a DDS tile from the disk cache.
    ///
    /// Returns `Some(data)` if the tile is cached on disk, `None` otherwise.
    /// On hit, performs a disk read (~3.5ms NVMe, ~21ms SATA SSD).
    fn get(&self, row: u32, col: u32, zoom: u8) -> impl Future<Output = Option<Bytes>> + Send;

    /// Stores a DDS tile in the disk cache.
    ///
    /// Writes the encoded DDS data to disk. Eviction of old entries is
    /// handled by the GC scheduler daemon.
    fn put(&self, row: u32, col: u32, zoom: u8, data: Bytes) -> impl Future<Output = ()> + Send;

    /// Checks if a tile exists in the disk cache index.
    ///
    /// This is an O(1) in-memory check against the LRU index (DashMap lookup).
    /// Does NOT perform any disk I/O.
    fn contains(&self, row: u32, col: u32, zoom: u8) -> impl Future<Output = bool> + Send;
}

// ============================================================================
// DDS Disk Cache Checker (object-safe)
// ============================================================================

/// Object-safe trait for checking DDS tile existence on disk.
///
/// This is a subset of [`DdsDiskCache`] using `Pin<Box<dyn Future>>` returns
/// so it can be used as `Arc<dyn DdsDiskCacheChecker>`. Used by the prefetch
/// coordinator to verify whether tiles were generated before demoting stale
/// InProgress regions.
pub trait DdsDiskCacheChecker: Send + Sync + 'static {
    /// Checks if a tile exists in the disk cache index.
    ///
    /// O(1) in-memory check against the LRU index (no disk I/O).
    fn tile_exists(
        &self,
        row: u32,
        col: u32,
        zoom: u8,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>>;

    /// Synchronous tile-existence check for hot-path per-tile queries from
    /// sync contexts (e.g. region promotion from the prefetch maintenance
    /// pass). Callers avoid the `block_in_place` + `block_on` pattern.
    ///
    /// Implementations must be fast: this method can be called thousands
    /// of times per maintenance cycle (once per planned tile per InProgress
    /// region). Backing storage should be an in-memory index lookup.
    /// Rare stale-index false positives are acceptable — the stale rescue
    /// path (`evaluate_stale_regions`) still runs the authoritative check.
    ///
    /// Must be callable from a Tokio runtime thread (some implementations
    /// use `block_in_place` internally).
    fn tile_exists_blocking(&self, row: u32, col: u32, zoom: u8) -> bool;
}

// ============================================================================
// Blocking Executor Trait
// ============================================================================

/// Trait for executing blocking (CPU-bound) work off the async runtime.
///
/// This abstracts over `tokio::task::spawn_blocking` and similar mechanisms
/// in other runtimes. CPU-intensive operations like image encoding should
/// use this to avoid blocking async worker threads.
pub trait BlockingExecutor: Send + Sync + 'static {
    /// Executes a blocking closure on a thread pool.
    ///
    /// The closure runs on a dedicated thread pool to avoid blocking
    /// the async runtime's worker threads.
    ///
    /// # Type Parameters
    ///
    /// * `F` - The closure type
    /// * `R` - The return type (must be Send to cross thread boundary)
    fn execute_blocking<F, R>(
        &self,
        f: F,
    ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static;
}

/// Errors that can occur during executor operations.
#[derive(Debug, Clone)]
pub enum ExecutorError {
    /// A spawned task panicked
    TaskPanicked(String),
    /// Operation timed out
    Timeout,
    /// Executor was shut down
    Shutdown,
}

impl std::fmt::Display for ExecutorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecutorError::TaskPanicked(msg) => write!(f, "task panicked: {}", msg),
            ExecutorError::Timeout => write!(f, "operation timed out"),
            ExecutorError::Shutdown => write!(f, "executor shut down"),
        }
    }
}

impl std::error::Error for ExecutorError {}

// ============================================================================
// Tokio Executor Implementation
// ============================================================================

/// Tokio-based implementation of executor traits.
///
/// This is the production implementation that delegates to Tokio's
/// runtime primitives.
#[derive(Clone, Default)]
pub struct TokioExecutor;

impl TokioExecutor {
    /// Creates a new Tokio executor.
    pub fn new() -> Self {
        Self
    }
}

impl BlockingExecutor for TokioExecutor {
    fn execute_blocking<F, R>(
        &self,
        f: F,
    ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        Box::pin(async move {
            tokio::task::spawn_blocking(f)
                .await
                .map_err(|e| ExecutorError::TaskPanicked(e.to_string()))
        })
    }
}

// ============================================================================
// Concurrent Runner Trait
// ============================================================================

/// Type alias for concurrent execution results to reduce type complexity.
pub type ConcurrentResults<R> = Pin<Box<dyn Future<Output = Vec<Result<R, ExecutorError>>> + Send>>;

/// Trait for running multiple futures concurrently and collecting results.
///
/// This abstracts over `tokio::task::JoinSet` and similar patterns.
pub trait ConcurrentRunner: Send + Sync + 'static {
    /// Runs multiple futures concurrently and collects their results.
    ///
    /// Results are returned as they complete (not in submission order).
    /// If a task panics, its result is an error.
    fn run_concurrent<F, R>(&self, futures: Vec<F>) -> ConcurrentResults<R>
    where
        F: Future<Output = R> + Send + 'static,
        R: Send + 'static;
}

impl ConcurrentRunner for TokioExecutor {
    fn run_concurrent<F, R>(&self, futures: Vec<F>) -> ConcurrentResults<R>
    where
        F: Future<Output = R> + Send + 'static,
        R: Send + 'static,
    {
        Box::pin(async move {
            use tokio::task::JoinSet;

            let mut set = JoinSet::new();
            for fut in futures {
                set.spawn(fut);
            }

            let mut results = Vec::with_capacity(set.len());
            while let Some(result) = set.join_next().await {
                results.push(result.map_err(|e| ExecutorError::TaskPanicked(e.to_string())));
            }
            results
        })
    }
}

// ============================================================================
// Timer Trait
// ============================================================================

/// Trait for timing operations (timeouts, delays).
pub trait Timer: Send + Sync + 'static {
    /// Wraps a future with a timeout.
    ///
    /// Returns `Err(ExecutorError::Timeout)` if the future doesn't complete
    /// within the specified duration.
    fn timeout<F, R>(
        &self,
        duration: std::time::Duration,
        future: F,
    ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
    where
        F: Future<Output = R> + Send + 'static,
        R: Send + 'static;

    /// Sleeps for the specified duration.
    fn sleep(&self, duration: std::time::Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

impl Timer for TokioExecutor {
    fn timeout<F, R>(
        &self,
        duration: std::time::Duration,
        future: F,
    ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
    where
        F: Future<Output = R> + Send + 'static,
        R: Send + 'static,
    {
        Box::pin(async move {
            tokio::time::timeout(duration, future)
                .await
                .map_err(|_| ExecutorError::Timeout)
        })
    }

    fn sleep(&self, duration: std::time::Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            tokio::time::sleep(duration).await;
        })
    }
}

// ============================================================================
// Sync Executor (Test Only)
// ============================================================================

/// Synchronous executor for testing.
///
/// Executes "blocking" work immediately on the current thread.
/// Useful for unit tests that don't need a real async runtime.
#[cfg(test)]
pub struct SyncExecutor;

#[cfg(test)]
impl BlockingExecutor for SyncExecutor {
    fn execute_blocking<F, R>(
        &self,
        f: F,
    ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let result = f();
        Box::pin(std::future::ready(Ok(result)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chunk_download_error_retryable() {
        let err = ChunkDownloadError::retryable("network timeout");
        assert!(err.is_retryable);
        assert_eq!(err.message, "network timeout");
    }

    #[test]
    fn test_chunk_download_error_permanent() {
        let err = ChunkDownloadError::permanent("unsupported zoom");
        assert!(!err.is_retryable);
        assert_eq!(err.message, "unsupported zoom");
    }

    #[test]
    fn test_texture_encode_error() {
        let err = TextureEncodeError::new("encoding failed");
        assert_eq!(err.message, "encoding failed");
        assert_eq!(format!("{}", err), "encoding failed");
    }

    #[test]
    fn test_executor_error_display() {
        assert_eq!(
            format!("{}", ExecutorError::TaskPanicked("oops".to_string())),
            "task panicked: oops"
        );
        assert_eq!(format!("{}", ExecutorError::Timeout), "operation timed out");
        assert_eq!(format!("{}", ExecutorError::Shutdown), "executor shut down");
    }

    #[tokio::test]
    async fn test_tokio_executor_blocking() {
        let executor = TokioExecutor::new();
        let result = executor.execute_blocking(|| 42).await;
        assert_eq!(result.unwrap(), 42);
    }

    #[tokio::test]
    async fn test_tokio_executor_concurrent() {
        let executor = TokioExecutor::new();

        // Use Pin<Box<...>> to give all futures the same type
        let futures: Vec<Pin<Box<dyn Future<Output = i32> + Send>>> = vec![
            Box::pin(async { 1 }),
            Box::pin(async { 2 }),
            Box::pin(async { 3 }),
        ];

        let results: Vec<_> = executor
            .run_concurrent(futures)
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();

        // Results may be in any order
        assert_eq!(results.len(), 3);
        assert!(results.contains(&1));
        assert!(results.contains(&2));
        assert!(results.contains(&3));
    }

    #[tokio::test]
    async fn test_tokio_executor_timeout_success() {
        let executor = TokioExecutor::new();

        let result = executor
            .timeout(std::time::Duration::from_secs(1), async { 42 })
            .await;

        assert_eq!(result.unwrap(), 42);
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn test_tokio_executor_timeout_expires() {
        let executor = TokioExecutor::new();

        let result = executor
            .timeout(std::time::Duration::from_millis(10), async {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                42
            })
            .await;

        assert!(matches!(result, Err(ExecutorError::Timeout)));
    }

    #[test]
    fn test_sync_executor_blocking() {
        // This test doesn't need #[tokio::test]!
        let executor = SyncExecutor;

        // We need to poll the future, but we can do it simply
        let future = executor.execute_blocking(|| 42);

        // Use futures::executor for a simple sync test
        let result = futures::executor::block_on(future);
        assert_eq!(result.unwrap(), 42);
    }

    use crate::cache::{DdsDiskCacheBridge, DiskCacheBridge};

    // Pins the tier to the trait rather than to a hand-typed argument at each
    // call site. Asserted against the bridges actually wired in production,
    // not stubs.
    #[test]
    fn cache_traits_carry_their_own_tier() {
        assert_eq!(<DiskCacheBridge as DiskCache>::TIER, DiskTier::Chunk);
        assert_eq!(<DdsDiskCacheBridge as DdsDiskCache>::TIER, DiskTier::Dds);
    }
}
