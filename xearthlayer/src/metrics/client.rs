//! Metrics emission layer.
//!
//! The [`MetricsClient`] provides a fire-and-forget interface for emitting
//! metric events. It's designed to be:
//!
//! - **Cheap to clone**: Backed by a channel sender
//! - **Fire-and-forget**: Never blocks, silently drops if channel is full
//! - **Type-safe**: Convenience methods for each event type
//!
//! # Usage
//!
//! ```ignore
//! use xearthlayer::metrics::MetricsClient;
//!
//! let client: MetricsClient = ...;
//!
//! // Record a download completion
//! client.download_completed(30_000, 5_000);
//!
//! // Record a cache hit
//! client.chunk_disk_cache_hit(30_000);
//! ```

use super::event::{FuseTileAnswer, MetricEvent};
use crate::cache::DiskTier;
use tokio::sync::mpsc;

/// Client for emitting metric events to the metrics daemon.
///
/// This is the primary interface for components to record metrics. It wraps
/// an unbounded channel sender and provides typed convenience methods for
/// each event type.
///
/// # Fire-and-Forget Semantics
///
/// All methods are fire-and-forget: they never block and silently ignore
/// failures (e.g., if the daemon has shut down). This ensures metrics
/// collection never impacts pipeline performance.
///
/// # Cloning
///
/// The client is cheaply cloneable - internally it wraps an `Arc` around
/// the channel sender. Clone it freely to distribute to multiple components.
#[derive(Clone)]
pub struct MetricsClient {
    tx: mpsc::UnboundedSender<MetricEvent>,
}

impl MetricsClient {
    /// Creates a new metrics client with the given channel sender.
    pub fn new(tx: mpsc::UnboundedSender<MetricEvent>) -> Self {
        Self { tx }
    }

    /// Sends an event to the daemon (fire-and-forget).
    #[inline]
    fn send(&self, event: MetricEvent) {
        // Ignore send errors - daemon may have shut down
        let _ = self.tx.send(event);
    }

    // =========================================================================
    // Download Events
    // =========================================================================

    /// Records a download starting.
    #[inline]
    pub fn download_started(&self) {
        self.send(MetricEvent::DownloadStarted);
    }

    /// Records a download completing successfully.
    ///
    /// # Arguments
    ///
    /// * `bytes` - Number of bytes downloaded
    /// * `duration_us` - Time taken in microseconds
    #[inline]
    pub fn download_completed(&self, bytes: u64, duration_us: u64) {
        self.send(MetricEvent::DownloadCompleted { bytes, duration_us });
    }

    /// Records a download failing.
    #[inline]
    pub fn download_failed(&self) {
        self.send(MetricEvent::DownloadFailed);
    }

    /// Records a download retry attempt.
    #[inline]
    pub fn download_retried(&self) {
        self.send(MetricEvent::DownloadRetried);
    }

    // =========================================================================
    // Chunk Disk Cache Events
    // =========================================================================

    /// Records a chunk disk cache hit.
    ///
    /// # Arguments
    ///
    /// * `bytes` - Size of the cached chunk
    #[inline]
    pub fn chunk_disk_cache_hit(&self, bytes: u64) {
        self.send(MetricEvent::ChunkDiskCacheHit { bytes });
    }

    /// Records one FUSE `read()` call.
    ///
    /// `returned` is the number of bytes handed back to the kernel;
    /// `materialised` is the number the handler had to obtain to produce
    /// them. See [`MetricEvent::FuseRead`].
    #[inline]
    pub fn fuse_read(&self, returned: u64, materialised: u64, virtual_dds: bool) {
        self.send(MetricEvent::FuseRead {
            returned,
            materialised,
            virtual_dds,
        });
    }

    /// Records an `open()` refused a memoising handle for want of budget.
    #[inline]
    pub fn fuse_handle_budget_exhausted(&self) {
        self.send(MetricEvent::FuseHandleBudgetExhausted);
    }

    /// Reports the current virtual DDS handle gauge.
    #[inline]
    pub fn fuse_handles(
        &self,
        open: u64,
        pinned_bytes: u64,
        peak_open: u64,
        peak_pinned_bytes: u64,
    ) {
        self.send(MetricEvent::FuseHandlesUpdate {
            open,
            pinned_bytes,
            peak_open,
            peak_pinned_bytes,
        });
    }

    /// Records a chunk disk cache miss.
    #[inline]
    pub fn chunk_disk_cache_miss(&self) {
        self.send(MetricEvent::ChunkDiskCacheMiss);
    }

    // =========================================================================
    // DDS Disk Cache Events
    // =========================================================================

    /// Records a DDS disk cache hit (tile-level granularity).
    ///
    /// # Arguments
    ///
    /// * `bytes` - Size of the cached DDS tile
    /// * `is_fuse` - `true` if this was a FUSE (X-Plane) request, `false` for
    ///   prefetch/prewarm. The daemon uses this to maintain a FUSE-only counter
    ///   that powers the cache widget's X-Plane-experience hit rate (see #171).
    #[inline]
    pub fn dds_disk_cache_hit(&self, bytes: u64, is_fuse: bool) {
        self.send(MetricEvent::DdsDiskCacheHit { bytes, is_fuse });
    }

    /// Records a DDS disk cache miss.
    ///
    /// # Arguments
    ///
    /// * `is_fuse` - `true` if this was a FUSE (X-Plane) request, `false` for
    ///   prefetch/prewarm.
    #[inline]
    pub fn dds_disk_cache_miss(&self, is_fuse: bool) {
        self.send(MetricEvent::DdsDiskCacheMiss { is_fuse });
    }

    /// Records a disk write starting.
    #[inline]
    pub fn disk_write_started(&self) {
        self.send(MetricEvent::DiskWriteStarted);
    }

    /// Records a disk write completing.
    ///
    /// # Arguments
    ///
    /// * `bytes` - Number of bytes written
    /// * `tier` - Which cache tier the bytes belong to
    #[inline]
    pub fn disk_write_completed(&self, bytes: u64, tier: DiskTier) {
        self.send(MetricEvent::DiskWriteCompleted { bytes, tier });
    }

    /// Sets the initial disk cache size (scanned on startup).
    ///
    /// This should be called once at startup after scanning the disk cache.
    ///
    /// # Arguments
    ///
    /// * `bytes` - Total bytes already in the disk cache
    #[inline]
    pub fn disk_cache_initial_size(&self, bytes: u64) {
        self.send(MetricEvent::DiskCacheInitialSize { bytes });
    }

    /// Records bytes evicted from disk cache by the GC daemon.
    ///
    /// # Arguments
    ///
    /// * `bytes_freed` - Number of bytes freed by eviction
    #[inline]
    pub fn disk_cache_evicted(&self, bytes_freed: u64) {
        self.send(MetricEvent::DiskCacheEvicted { bytes_freed });
    }

    /// Updates the current disk cache size (absolute value from LRU index).
    ///
    /// This should be called after writes and evictions to report the
    /// authoritative cache size directly from the LRU index.
    ///
    /// # Arguments
    ///
    /// * `bytes` - Current total cache size in bytes
    #[inline]
    pub fn disk_cache_size(&self, bytes: u64) {
        self.send(MetricEvent::DiskCacheSizeUpdate { bytes });
    }

    /// Reports the current DDS disk cache size (absolute value from LRU index).
    #[inline]
    pub fn dds_disk_cache_size(&self, bytes: u64) {
        self.send(MetricEvent::DdsDiskCacheSizeUpdate { bytes });
    }

    /// Reports the current chunk LRU index entry count.
    #[inline]
    pub fn chunk_index_entries(&self, entries: u64) {
        self.send(MetricEvent::ChunkIndexEntriesUpdate { entries });
    }

    // =========================================================================
    // Memory Cache Events
    // =========================================================================

    /// Records a memory cache hit.
    ///
    /// * `is_fuse` - `true` if from a FUSE (X-Plane) request
    #[inline]
    pub fn memory_cache_hit(&self, is_fuse: bool) {
        self.send(MetricEvent::MemoryCacheHit { is_fuse });
    }

    /// Records a memory cache miss.
    ///
    /// * `is_fuse` - `true` if from a FUSE (X-Plane) request
    #[inline]
    pub fn memory_cache_miss(&self, is_fuse: bool) {
        self.send(MetricEvent::MemoryCacheMiss { is_fuse });
    }

    /// Updates the current memory cache size.
    ///
    /// # Arguments
    ///
    /// * `bytes` - Current cache size in bytes
    #[inline]
    pub fn memory_cache_size(&self, bytes: u64) {
        self.send(MetricEvent::MemoryCacheSizeUpdate { bytes });
    }

    /// Records a fire-and-forget memory cache write starting.
    ///
    /// Mirrors `disk_write_started` for the memory-cache spawn in
    /// `BuildAndCacheDdsTask`; see `MetricEvent::MemCacheWriteStarted`.
    #[inline]
    pub fn mem_cache_write_started(&self) {
        self.send(MetricEvent::MemCacheWriteStarted);
    }

    /// Records a fire-and-forget memory cache write completing.
    #[inline]
    pub fn mem_cache_write_completed(&self) {
        self.send(MetricEvent::MemCacheWriteCompleted);
    }

    // =========================================================================
    // Job Events
    // =========================================================================

    /// Records a job being submitted.
    ///
    /// # Arguments
    ///
    /// * `is_fuse` - True if this is a FUSE request (X-Plane), false for prefetch
    #[inline]
    pub fn job_submitted(&self, is_fuse: bool) {
        self.send(MetricEvent::JobSubmitted { is_fuse });
    }

    /// Records a FUSE tile request answered (from any cache tier or job),
    /// with what X-Plane got (#523).
    #[inline]
    pub fn fuse_tile_served(&self, answer: FuseTileAnswer) {
        self.send(MetricEvent::FuseTileServed { answer });
    }

    /// Records the executor starting a job.
    #[inline]
    pub fn job_started(&self) {
        self.send(MetricEvent::JobStarted);
    }

    /// Records a started job leaving the executor, whatever its outcome.
    #[inline]
    pub fn job_finished(&self) {
        self.send(MetricEvent::JobFinished);
    }

    /// Records a job completing.
    ///
    /// # Arguments
    ///
    /// * `success` - True if the job succeeded
    /// * `duration_us` - Total job duration in microseconds
    /// * `is_fuse` - True if the job served a FUSE request
    #[inline]
    pub fn job_completed(&self, success: bool, duration_us: u64, is_fuse: bool) {
        self.send(MetricEvent::JobCompleted {
            success,
            duration_us,
            is_fuse,
        });
    }

    /// Records a job being coalesced (waited for existing work).
    #[inline]
    pub fn job_coalesced(&self) {
        self.send(MetricEvent::JobCoalesced);
    }

    /// Records a FUSE job abandoned at the FUSE timeout, with how long it
    /// waited.
    #[inline]
    pub fn job_timed_out(&self, duration_us: u64) {
        self.send(MetricEvent::JobTimedOut { duration_us });
    }

    // =========================================================================
    // Encode Events
    // =========================================================================

    /// Records an encode operation starting.
    #[inline]
    pub fn encode_started(&self) {
        self.send(MetricEvent::EncodeStarted);
    }

    /// Records an encode operation completing.
    ///
    /// # Arguments
    ///
    /// * `bytes` - Size of the encoded DDS
    /// * `duration_us` - Time taken in microseconds
    #[inline]
    pub fn encode_completed(&self, bytes: u64, duration_us: u64) {
        self.send(MetricEvent::EncodeCompleted { bytes, duration_us });
    }

    /// Records an encode that ended without a result (error, panic, or its
    /// task dropped mid-encode). Prefer [`EncodeGuard`](super::EncodeGuard),
    /// which sends this on every exit but completion.
    #[inline]
    pub fn encode_failed(&self) {
        self.send(MetricEvent::EncodeFailed);
    }

    // =========================================================================
    // Assembly Events
    // =========================================================================

    /// Records chunk assembly completing.
    ///
    /// # Arguments
    ///
    /// * `duration_us` - Time taken in microseconds
    #[inline]
    pub fn assembly_completed(&self, duration_us: u64) {
        self.send(MetricEvent::AssemblyCompleted { duration_us });
    }

    // =========================================================================
    // FUSE Events
    // =========================================================================

    /// Records a FUSE request starting.
    #[inline]
    pub fn fuse_request_started(&self) {
        self.send(MetricEvent::FuseRequestStarted);
    }

    /// Records a FUSE request completing.
    #[inline]
    pub fn fuse_request_completed(&self) {
        self.send(MetricEvent::FuseRequestCompleted);
    }

    /// Records a FUSE request entering the wait queue.
    #[inline]
    pub fn fuse_request_queued(&self) {
        self.send(MetricEvent::FuseRequestQueued);
    }

    /// Records a FUSE request leaving the wait queue.
    #[inline]
    pub fn fuse_request_dequeued(&self) {
        self.send(MetricEvent::FuseRequestDequeued);
    }

    // =========================================================================
    // Prefetch Region State Events
    // =========================================================================

    /// Reports the current region-state distribution (gauge).
    #[inline]
    pub fn prefetch_region_state(
        &self,
        in_progress: usize,
        prefetched: usize,
        no_coverage: usize,
        deferred: usize,
    ) {
        self.send(MetricEvent::PrefetchRegionState {
            in_progress,
            prefetched,
            no_coverage,
            deferred,
        });
    }

    /// Records an observed divergence between prefetch state and reality.
    #[inline]
    pub fn prefetch_state_diverged(&self) {
        self.send(MetricEvent::PrefetchStateDiverged);
    }

    /// Records a region demoted in response to divergence.
    #[inline]
    pub fn prefetch_region_demoted(&self) {
        self.send(MetricEvent::PrefetchRegionDemoted);
    }

    /// Records regions promoted via the normal completion path.
    #[inline]
    pub fn prefetch_regions_promoted_normal(&self, count: usize) {
        self.send(MetricEvent::PrefetchRegionsPromotedNormal { count });
    }

    /// Records a region promoted via the rescue path.
    #[inline]
    pub fn prefetch_region_promoted_rescue(&self) {
        self.send(MetricEvent::PrefetchRegionPromotedRescue);
    }

    /// Record that a region was deferred for making no progress.
    #[inline]
    pub fn prefetch_region_deferred(&self) {
        self.send(MetricEvent::PrefetchRegionDeferred);
    }

    /// Record that a region's deferral was cleared by on-demand generation.
    #[inline]
    pub fn prefetch_deferral_cleared(&self) {
        self.send(MetricEvent::PrefetchDeferralCleared);
    }

    /// Record that a prefetch tile job skipped its work because the tile was
    /// already cached at admission.
    #[inline]
    pub fn prefetch_skipped_cached(&self) {
        self.send(MetricEvent::PrefetchSkippedCached);
    }

    /// Record the number of FUSE demand jobs in flight.
    #[inline]
    pub fn demand_in_flight(&self, count: usize) {
        self.send(MetricEvent::DemandInFlight { count });
    }

    /// Record the prefetch lane pausing or resuming behind demand.
    #[inline]
    pub fn prefetch_paused(&self, paused: bool) {
        self.send(MetricEvent::PrefetchPaused { paused });
    }

    /// Record the prefetch lane's load, jobs running and jobs waiting.
    #[inline]
    pub fn prefetch_lane_load(&self, load: f64, running: usize, queued: usize) {
        self.send(MetricEvent::PrefetchLaneLoad {
            load,
            running,
            queued,
        });
    }

    /// Record the prefetch governor's state and limit (#475).
    #[inline]
    pub fn prefetch_governor(&self, state: &'static str, limit: f64) {
        self.send(MetricEvent::PrefetchGovernor { state, limit });
    }
}

impl std::fmt::Debug for MetricsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsClient")
            .field("channel_closed", &self.tx.is_closed())
            .finish()
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn create_client() -> (MetricsClient, mpsc::UnboundedReceiver<MetricEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (MetricsClient::new(tx), rx)
    }

    #[tokio::test]
    async fn test_client_download_events() {
        let (client, mut rx) = create_client();

        client.download_started();
        client.download_completed(1024, 5000);
        client.download_failed();
        client.download_retried();

        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::DownloadStarted)
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::DownloadCompleted {
                bytes: 1024,
                duration_us: 5000
            })
        ));
        assert!(matches!(rx.recv().await, Some(MetricEvent::DownloadFailed)));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::DownloadRetried)
        ));
    }

    #[tokio::test]
    async fn test_client_cache_events() {
        let (client, mut rx) = create_client();

        client.chunk_disk_cache_hit(2048);
        client.chunk_disk_cache_miss();
        client.disk_write_completed(2048, DiskTier::Chunk);
        client.disk_cache_size(9_000_000_000);
        client.memory_cache_hit(true);
        client.memory_cache_miss(false);
        client.memory_cache_size(1_000_000);

        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::ChunkDiskCacheHit { bytes: 2048 })
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::ChunkDiskCacheMiss)
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::DiskWriteCompleted {
                bytes: 2048,
                tier: DiskTier::Chunk
            })
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::DiskCacheSizeUpdate {
                bytes: 9_000_000_000
            })
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::MemoryCacheHit { is_fuse: true })
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::MemoryCacheMiss { is_fuse: false })
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::MemoryCacheSizeUpdate { bytes: 1_000_000 })
        ));
    }

    #[tokio::test]
    async fn test_client_mem_cache_write_events() {
        let (client, mut rx) = create_client();

        client.mem_cache_write_started();
        client.mem_cache_write_completed();

        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::MemCacheWriteStarted)
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::MemCacheWriteCompleted)
        ));
    }

    #[tokio::test]
    async fn test_client_dds_disk_cache_events() {
        let (client, mut rx) = create_client();
        client.dds_disk_cache_hit(11_000_000, true);
        client.dds_disk_cache_miss(false);
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::DdsDiskCacheHit {
                bytes: 11_000_000,
                is_fuse: true
            })
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::DdsDiskCacheMiss { is_fuse: false })
        ));
    }

    #[tokio::test]
    async fn test_client_chunk_disk_cache_events() {
        let (client, mut rx) = create_client();
        client.chunk_disk_cache_hit(2048);
        client.chunk_disk_cache_miss();
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::ChunkDiskCacheHit { bytes: 2048 })
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::ChunkDiskCacheMiss)
        ));
    }

    #[tokio::test]
    async fn test_client_job_events() {
        let (client, mut rx) = create_client();

        client.job_submitted(true);
        client.job_started();
        client.job_completed(true, 100_000, true);
        client.job_coalesced();
        client.job_timed_out(1);

        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::JobSubmitted { is_fuse: true })
        ));
        assert!(matches!(rx.recv().await, Some(MetricEvent::JobStarted)));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::JobCompleted {
                success: true,
                duration_us: 100_000,
                is_fuse: true
            })
        ));
        assert!(matches!(rx.recv().await, Some(MetricEvent::JobCoalesced)));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::JobTimedOut { .. })
        ));
    }

    #[tokio::test]
    async fn test_client_encode_events() {
        let (client, mut rx) = create_client();

        client.encode_started();
        client.encode_completed(5_000_000, 200_000);

        assert!(matches!(rx.recv().await, Some(MetricEvent::EncodeStarted)));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::EncodeCompleted {
                bytes: 5_000_000,
                duration_us: 200_000
            })
        ));
    }

    #[tokio::test]
    async fn test_client_fuse_events() {
        let (client, mut rx) = create_client();

        client.fuse_request_started();
        client.fuse_request_queued();
        client.fuse_request_dequeued();
        client.fuse_request_completed();

        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::FuseRequestStarted)
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::FuseRequestQueued)
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::FuseRequestDequeued)
        ));
        assert!(matches!(
            rx.recv().await,
            Some(MetricEvent::FuseRequestCompleted)
        ));
    }

    #[test]
    fn test_client_clone() {
        let (client, _rx) = create_client();
        let cloned = client.clone();

        // Both should work - fire-and-forget
        client.download_started();
        cloned.download_started();
    }

    #[test]
    fn test_client_dropped_receiver() {
        let (tx, rx) = mpsc::unbounded_channel();
        let client = MetricsClient::new(tx);
        drop(rx);

        // Should not panic - fire-and-forget semantics
        client.download_started();
        client.job_completed(true, 1000, false);
    }

    #[test]
    fn test_client_debug() {
        let (client, _rx) = create_client();
        let debug = format!("{:?}", client);
        assert!(debug.contains("MetricsClient"));
    }
}
