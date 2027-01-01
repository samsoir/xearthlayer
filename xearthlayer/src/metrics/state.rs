//! Aggregated metrics state.
//!
//! This module contains the state structures maintained by the metrics daemon.
//! The daemon owns mutable state and updates it based on incoming events.
//! Reporters read from a shared copy of this state.
//!
//! # Data Structures
//!
//! - `AggregatedState`: Counters and gauges for all metrics
//! - `TimeSeriesHistory`: Ring buffers for rate sampling (sparklines)
//! - `RingBuffer<T>`: Fixed-size circular buffer for time-series data

use std::time::{Duration, Instant};

use super::recent::RecentFuseDemand;

// =============================================================================
// Ring Buffer
// =============================================================================

/// A fixed-size circular buffer for time-series data.
///
/// Used to store recent samples for sparkline visualization (e.g., last 60
/// samples at 100ms intervals = 6 seconds of history).
#[derive(Clone, Debug)]
pub struct RingBuffer<T: Clone> {
    data: Vec<T>,
    capacity: usize,
    head: usize,
    len: usize,
}

impl<T: Clone + Default> RingBuffer<T> {
    /// Creates a new ring buffer with the given capacity.
    pub fn new(capacity: usize) -> Self {
        Self {
            data: vec![T::default(); capacity],
            capacity,
            head: 0,
            len: 0,
        }
    }

    /// Pushes a value into the buffer, overwriting the oldest value if full.
    pub fn push(&mut self, value: T) {
        self.data[self.head] = value;
        self.head = (self.head + 1) % self.capacity;
        if self.len < self.capacity {
            self.len += 1;
        }
    }

    /// Returns the most recently pushed value, if any.
    pub fn last(&self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let idx = if self.head == 0 {
            self.capacity - 1
        } else {
            self.head - 1
        };
        Some(self.data[idx].clone())
    }

    /// Returns the values in order from oldest to newest.
    pub fn as_slice(&self) -> Vec<T> {
        if self.len == 0 {
            return Vec::new();
        }

        let mut result = Vec::with_capacity(self.len);
        if self.len < self.capacity {
            // Buffer not full yet - data starts at index 0
            result.extend_from_slice(&self.data[..self.len]);
        } else {
            // Buffer is full - data wraps around
            result.extend_from_slice(&self.data[self.head..]);
            result.extend_from_slice(&self.data[..self.head]);
        }
        result
    }

    /// Returns the number of values in the buffer.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns true if the buffer is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the capacity of the buffer.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Clears all values from the buffer.
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
        for item in &mut self.data {
            *item = T::default();
        }
    }
}

// =============================================================================
// Aggregated State
// =============================================================================

/// Aggregated metrics state maintained by the daemon.
///
/// This struct contains all counters and gauges that are updated by events.
/// It's designed to be cheap to clone for snapshot generation.
#[derive(Clone, Debug)]
pub struct AggregatedState {
    /// When the metrics system started (for uptime calculation).
    pub uptime_start: Instant,

    // =========================================================================
    // Download Metrics
    // =========================================================================
    /// Currently active downloads.
    pub downloads_active: u64,
    /// Total chunks downloaded successfully.
    pub chunks_downloaded: u64,
    /// Total chunks that failed.
    pub chunks_failed: u64,
    /// Total retry attempts.
    pub chunks_retried: u64,
    /// Total bytes downloaded.
    pub bytes_downloaded: u64,
    /// Total download time in microseconds (for average calculation).
    pub download_time_us: u64,

    // =========================================================================
    // Chunk Disk Cache Metrics
    // =========================================================================
    /// Chunk disk cache hits.
    pub chunk_disk_cache_hits: u64,
    /// Chunk disk cache misses.
    pub chunk_disk_cache_misses: u64,
    /// Active disk writes across both tiers: chunk disk cache writes and
    /// DDS disk cache writes both emit `DiskWriteStarted`/`DiskWriteCompleted`
    /// and are counted here.
    pub disk_writes_active: u64,
    /// Total bytes written to chunk disk cache.
    pub chunk_disk_bytes_written: u64,
    /// Total bytes written to DDS disk cache.
    pub dds_disk_bytes_written: u64,
    /// Total bytes read from chunk disk cache (cache hits).
    pub chunk_disk_bytes_read: u64,
    /// Initial disk cache size (scanned on startup).
    pub initial_disk_cache_bytes: u64,
    /// Total bytes evicted from disk cache by the GC daemon.
    pub disk_bytes_evicted: u64,
    /// Current chunk disk cache size in bytes (absolute value from LRU index).
    pub chunk_disk_cache_size_bytes: u64,
    /// Current number of entries in the chunk disk cache LRU index.
    pub chunk_index_entries: u64,

    // =========================================================================
    // DDS Disk Cache Metrics
    // =========================================================================
    /// DDS disk cache hits (all origins).
    pub dds_disk_cache_hits: u64,
    /// DDS disk cache misses (all origins).
    pub dds_disk_cache_misses: u64,
    /// DDS disk cache hits from FUSE (X-Plane) requests only.
    ///
    /// Used by the cache widget to show X-Plane's actual cache experience,
    /// uncontaminated by prefetch/prewarm traffic (see #171).
    pub fuse_dds_disk_cache_hits: u64,
    /// DDS disk cache misses from FUSE (X-Plane) requests only.
    pub fuse_dds_disk_cache_misses: u64,
    /// Total bytes read from DDS disk cache (cache hits).
    pub dds_disk_bytes_read: u64,
    /// Current DDS disk cache size in bytes (absolute value from LRU index).
    pub dds_disk_cache_size_bytes: u64,

    // =========================================================================
    // Memory Cache Metrics
    // =========================================================================
    /// Memory cache hits (all origins).
    pub memory_cache_hits: u64,
    /// Memory cache misses (all origins).
    pub memory_cache_misses: u64,
    /// Memory cache hits from FUSE (X-Plane) requests only.
    pub fuse_memory_cache_hits: u64,
    /// Memory cache misses from FUSE (X-Plane) requests only.
    pub fuse_memory_cache_misses: u64,
    /// Current memory cache size in bytes.
    pub memory_cache_size_bytes: u64,
    /// Fire-and-forget memory cache writes currently in flight (the spawn in
    /// `BuildAndCacheDdsTask` that calls `MemoryCache::put`). Mirrors
    /// `disk_writes_active` but for the memory-cache tier, which previously had
    /// no in-flight gauge at all — see issue #209.
    pub mem_cache_writes_active: u64,

    // =========================================================================
    // Job Metrics
    // =========================================================================
    /// Total jobs submitted.
    pub jobs_submitted: u64,
    /// Jobs submitted from FUSE (X-Plane requests).
    pub fuse_jobs_submitted: u64,
    /// Jobs completed successfully.
    pub jobs_completed: u64,
    /// Jobs that failed.
    pub jobs_failed: u64,
    /// Jobs that timed out.
    pub jobs_timed_out: u64,
    /// Jobs the executors are running now, both lanes: up on `JobStarted`,
    /// down on `JobFinished` (#368).
    pub jobs_active: u64,
    /// Jobs that were coalesced.
    pub jobs_coalesced: u64,

    // =========================================================================
    // Encode Metrics
    // =========================================================================
    /// Currently active encode operations.
    pub encodes_active: u64,
    /// Total encode operations completed.
    pub encodes_completed: u64,
    /// Total bytes encoded (DDS output).
    pub bytes_encoded: u64,
    /// Total encode time in microseconds.
    pub encode_time_us: u64,

    // =========================================================================
    // Assembly Metrics
    // =========================================================================
    /// Total assembly time in microseconds.
    pub assembly_time_us: u64,

    // =========================================================================
    // FUSE Metrics
    // =========================================================================
    /// Total FUSE tiles served (from any source: memory, DDS disk, or job),
    /// placeholders for failed jobs included, timeouts not.
    pub fuse_tiles_served: u64,
    /// FUSE tiles served lacking imagery the provider has (#523).
    pub fuse_tiles_incomplete: u64,
    /// FUSE requests answered with the placeholder because the job failed
    /// or was shed (#523). Timeouts are `fuse_session_timeouts`.
    pub fuse_tiles_failed: u64,
    /// Currently active FUSE requests.
    pub fuse_requests_active: u64,
    /// FUSE requests waiting in queue.
    pub fuse_requests_waiting: u64,

    // ---- FUSE read amplification (#233 / #234) ----
    // `*_read_bytes` is what was handed to the kernel; `*_alloc_bytes` is what
    // the handler had to obtain to produce it. alloc / read is the amplification:
    // 1.0 means the handler moved exactly what X-Plane consumed.
    /// `read()` calls served from a real file on disk.
    pub fuse_file_reads: u64,
    /// Bytes returned to the kernel from real files on disk.
    pub fuse_file_read_bytes: u64,
    /// Bytes obtained from disk to serve those reads.
    pub fuse_file_alloc_bytes: u64,
    /// `read()` calls served from a generated DDS tile.
    pub fuse_dds_reads: u64,
    /// Bytes returned to the kernel from generated DDS tiles.
    pub fuse_dds_read_bytes: u64,
    /// Bytes of whole tiles materialised to serve those reads.
    pub fuse_dds_alloc_bytes: u64,
    /// Virtual DDS files currently open (gauge).
    pub fuse_handles_open: u64,
    /// Tile bytes currently pinned by open handles (gauge).
    pub fuse_handles_pinned_bytes: u64,
    /// Highest concurrent open handle count seen this session.
    ///
    /// The current gauges are sampled whenever a handle opens, produces a tile
    /// or releases, so a periodic reader almost always catches them just after
    /// a release and reads near zero. The ceiling is what has to be sized
    /// against, so it is tracked separately.
    pub fuse_handles_peak_open: u64,
    /// Highest pinned byte total seen this session.
    pub fuse_handles_peak_pinned_bytes: u64,
    /// Opens refused a memoising handle for want of pinned-tile budget
    /// (counter, cumulative since process start, #236).
    ///
    /// Any non-zero value means `DEFAULT_PINNED_TILE_CEILING` engaged and those
    /// opens fell back to resolving their tile once per read -- the pre-#234
    /// cost. Read it alongside `dds_pinned_peak_mb`: a climbing
    /// `fuse_dds_alloc_mb` with this at zero is a different fault entirely.
    pub fuse_handle_budget_exhausted: u64,

    // =========================================================================
    // Peak Tracking
    // =========================================================================
    /// Peak bytes per second observed.
    pub peak_bytes_per_second: f64,

    // =========================================================================
    // Prefetch Region State Metrics (#176)
    // =========================================================================
    /// Regions with tiles submitted, awaiting confirmation (gauge, from
    /// `PrefetchRegionState`; externally derived from `GeoIndex`, like the
    /// disk-cache-size gauges above — assigned wholesale each maintenance
    /// cycle rather than accumulated from this daemon's event stream).
    pub prefetch_regions_in_progress: usize,
    /// Regions confirmed fully cached (gauge).
    pub prefetch_regions_prefetched: usize,
    /// Regions with no ortho scenery (gauge).
    pub prefetch_regions_nocoverage: usize,
    /// Regions currently deferred for making no progress (gauge, #226).
    ///
    /// Distinct from [`Self::prefetch_regions_deferred`], which is a
    /// cumulative count of how many deferrals have *occurred* since process
    /// start. This is how many regions are deferred *right now*.
    pub prefetch_regions_deferred_active: usize,
    /// Total observed divergences between prefetch state and reality (counter).
    pub prefetch_state_diverged: u64,
    /// Total regions demoted in response to divergence (counter).
    pub prefetch_regions_demoted: u64,
    /// Total regions deferred for making no progress, cumulative since
    /// process start (counter). Never windowed — difference successive log
    /// samples to get a rate.
    pub prefetch_regions_deferred: u64,
    /// Total region deferrals cleared by on-demand FUSE generation, cumulative
    /// since process start (counter, #226). The post-fix analogue of
    /// `prefetch_regions_demoted`: measures how often the sim outruns the
    /// deferral ladder rather than how often prefetch's state was simply
    /// wrong.
    pub prefetch_deferrals_cleared: u64,
    /// Prefetch tile jobs that found their tile cached at admission and
    /// skipped the download and encode, cumulative (counter, #296).
    pub prefetch_skipped_cached: u64,
    /// FUSE demand jobs in flight (gauge, #296).
    pub demand_in_flight: usize,
    /// True while the prefetch lane stands aside for demand (gauge, #296).
    pub prefetch_paused: bool,
    /// When the current pause began, for accumulating `prefetch_paused_secs`.
    pub prefetch_paused_since: Option<Instant>,
    /// Pause time closed since the last sample.
    pub prefetch_paused_accum: Duration,
    /// Prefetch lane queue saturation, 0.0..=1.0: jobs waiting for admission
    /// against the group size (gauge, #296).
    pub prefetch_lane_load: f64,
    /// Prefetch lane jobs admitted and not yet finished (gauge, #296).
    pub prefetch_lane_running: usize,
    /// Prefetch lane jobs held waiting for admission (gauge, #296).
    pub prefetch_lane_queued: usize,
    /// The prefetch governor's state, `none` without one (#475).
    pub prefetch_governor: &'static str,
    /// Its limit, tiles a second, 0 while open (#475).
    pub prefetch_governor_limit: f64,
    /// FUSE demand over the last few samples, filled when the state is
    /// published. The TUI's latency line shows it (#481).
    pub fuse_recent: RecentFuseDemand,
    /// FUSE requests abandoned at the timeout since start.
    pub fuse_session_timeouts: usize,
    /// Total regions promoted via the normal completion path (counter).
    pub prefetch_promotions_normal: u64,
    /// Total regions promoted via the rescue path (counter).
    pub prefetch_promotions_rescue: u64,
}

impl Default for AggregatedState {
    fn default() -> Self {
        Self::new()
    }
}

impl AggregatedState {
    /// Creates a new aggregated state with all counters at zero.
    pub fn new() -> Self {
        Self {
            uptime_start: Instant::now(),
            downloads_active: 0,
            chunks_downloaded: 0,
            chunks_failed: 0,
            chunks_retried: 0,
            bytes_downloaded: 0,
            download_time_us: 0,
            chunk_disk_cache_hits: 0,
            chunk_disk_cache_misses: 0,
            disk_writes_active: 0,
            chunk_disk_bytes_written: 0,
            dds_disk_bytes_written: 0,
            chunk_disk_bytes_read: 0,
            initial_disk_cache_bytes: 0,
            disk_bytes_evicted: 0,
            chunk_disk_cache_size_bytes: 0,
            chunk_index_entries: 0,
            dds_disk_cache_hits: 0,
            dds_disk_cache_misses: 0,
            fuse_dds_disk_cache_hits: 0,
            fuse_dds_disk_cache_misses: 0,
            dds_disk_bytes_read: 0,
            dds_disk_cache_size_bytes: 0,
            memory_cache_hits: 0,
            memory_cache_misses: 0,
            fuse_memory_cache_hits: 0,
            fuse_memory_cache_misses: 0,
            memory_cache_size_bytes: 0,
            mem_cache_writes_active: 0,
            jobs_submitted: 0,
            fuse_jobs_submitted: 0,
            jobs_completed: 0,
            jobs_failed: 0,
            jobs_timed_out: 0,
            jobs_active: 0,
            jobs_coalesced: 0,
            encodes_active: 0,
            encodes_completed: 0,
            bytes_encoded: 0,
            encode_time_us: 0,
            assembly_time_us: 0,
            fuse_tiles_served: 0,
            fuse_tiles_incomplete: 0,
            fuse_tiles_failed: 0,
            fuse_requests_active: 0,
            fuse_requests_waiting: 0,
            fuse_file_reads: 0,
            fuse_file_read_bytes: 0,
            fuse_file_alloc_bytes: 0,
            fuse_dds_reads: 0,
            fuse_dds_read_bytes: 0,
            fuse_dds_alloc_bytes: 0,
            fuse_handles_open: 0,
            fuse_handles_pinned_bytes: 0,
            fuse_handles_peak_open: 0,
            fuse_handles_peak_pinned_bytes: 0,
            fuse_handle_budget_exhausted: 0,
            peak_bytes_per_second: 0.0,
            prefetch_regions_in_progress: 0,
            prefetch_regions_prefetched: 0,
            prefetch_regions_nocoverage: 0,
            prefetch_regions_deferred_active: 0,
            prefetch_state_diverged: 0,
            prefetch_regions_demoted: 0,
            prefetch_regions_deferred: 0,
            prefetch_deferrals_cleared: 0,
            prefetch_skipped_cached: 0,
            demand_in_flight: 0,
            prefetch_paused: false,
            prefetch_paused_since: None,
            prefetch_paused_accum: Duration::ZERO,
            prefetch_lane_load: 0.0,
            prefetch_lane_running: 0,
            prefetch_lane_queued: 0,
            prefetch_governor: "none",
            prefetch_governor_limit: 0.0,
            fuse_recent: RecentFuseDemand::default(),
            fuse_session_timeouts: 0,
            prefetch_promotions_normal: 0,
            prefetch_promotions_rescue: 0,
        }
    }

    /// Returns the uptime duration.
    pub fn uptime(&self) -> std::time::Duration {
        self.uptime_start.elapsed()
    }
}

// =============================================================================
// Time Series History
// =============================================================================

/// Default number of samples to keep (60 samples × 100ms = 6 seconds).
pub const DEFAULT_HISTORY_CAPACITY: usize = 60;

/// Time series history for rate visualization (sparklines).
///
/// Contains ring buffers that are sampled at regular intervals by the daemon.
#[derive(Clone, Debug)]
pub struct TimeSeriesHistory {
    /// Network throughput samples (bytes/sec).
    pub network_throughput: RingBuffer<f64>,
    /// Job completion rate samples (jobs/sec).
    pub job_rate: RingBuffer<f64>,
    /// FUSE request rate samples (requests/sec).
    pub fuse_rate: RingBuffer<f64>,
}

impl TimeSeriesHistory {
    /// Creates a new time series history with the given capacity.
    pub fn new(capacity: usize) -> Self {
        Self {
            network_throughput: RingBuffer::new(capacity),
            job_rate: RingBuffer::new(capacity),
            fuse_rate: RingBuffer::new(capacity),
        }
    }

    /// Clears all time series data.
    pub fn clear(&mut self) {
        self.network_throughput.clear();
        self.job_rate.clear();
        self.fuse_rate.clear();
    }
}

impl Default for TimeSeriesHistory {
    fn default() -> Self {
        Self::new(DEFAULT_HISTORY_CAPACITY)
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ring_buffer_basic() {
        let mut buf: RingBuffer<i32> = RingBuffer::new(3);

        assert!(buf.is_empty());
        assert_eq!(buf.len(), 0);
        assert_eq!(buf.last(), None);

        buf.push(1);
        buf.push(2);
        assert_eq!(buf.len(), 2);
        assert_eq!(buf.last(), Some(2));
        assert_eq!(buf.as_slice(), vec![1, 2]);
    }

    #[test]
    fn test_ring_buffer_overflow() {
        let mut buf: RingBuffer<i32> = RingBuffer::new(3);

        buf.push(1);
        buf.push(2);
        buf.push(3);
        assert_eq!(buf.len(), 3);
        assert_eq!(buf.as_slice(), vec![1, 2, 3]);

        // Push one more - should overwrite oldest (1)
        buf.push(4);
        assert_eq!(buf.len(), 3);
        assert_eq!(buf.as_slice(), vec![2, 3, 4]);
        assert_eq!(buf.last(), Some(4));

        // Push another
        buf.push(5);
        assert_eq!(buf.as_slice(), vec![3, 4, 5]);
    }

    #[test]
    fn test_ring_buffer_clear() {
        let mut buf: RingBuffer<i32> = RingBuffer::new(3);
        buf.push(1);
        buf.push(2);

        buf.clear();
        assert!(buf.is_empty());
        assert_eq!(buf.last(), None);
        assert!(buf.as_slice().is_empty());
    }

    #[test]
    fn test_aggregated_state_default() {
        let state = AggregatedState::default();
        assert_eq!(state.chunks_downloaded, 0);
        assert_eq!(state.jobs_submitted, 0);
        // A new state starts counting from now, never from the future.
        assert!(state.uptime_start <= Instant::now());
    }

    #[test]
    fn test_time_series_history() {
        let mut history = TimeSeriesHistory::new(10);

        history.network_throughput.push(1000.0);
        history.network_throughput.push(2000.0);

        assert_eq!(history.network_throughput.len(), 2);
        assert_eq!(history.network_throughput.last(), Some(2000.0));

        history.clear();
        assert!(history.network_throughput.is_empty());
    }
}
