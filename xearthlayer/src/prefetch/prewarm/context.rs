//! Prewarm context with authoritative job tracking.
//!
//! This module provides the core prewarm execution context that owns job lifecycle
//! and provides status via shared state rather than message passing.
//!
//! # Architecture
//!
//! - `PrewarmContext` - Internal context that runs as a self-driving tokio task
//! - `PrewarmStatus` - Shared state updated atomically as jobs complete
//! - `PrewarmHandle` - Lightweight handle for TUI/GUI to query status and cancel
//!
//! # Example
//!
//! ```ignore
//! let handle = PrewarmContext::start(
//!     "KSFO".to_string(),
//!     tiles,
//!     prefetch_lane,
//!     memory_cache,
//!     ortho_index,
//!     &runtime_handle,
//! );
//!
//! // In TUI/GUI loop
//! let status = handle.status();
//! if status.is_complete {
//!     println!("Done: {} completed, {} failed", status.completed, status.failed);
//! }
//!
//! // To cancel
//! handle.cancel();
//! ```

use std::sync::Arc;

use futures::stream::{FuturesUnordered, StreamExt};
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::coord::TileCoord;
use crate::executor::MemoryCache;
use crate::geo_index::{DsfRegion, GeoIndex, PatchCoverage};
use crate::ortho_union::OrthoUnionIndex;
use crate::prefetch::tile_based::DsfTileCoord;
use crate::runtime::{LaneError, LaneOutcome, PrefetchLane};

/// Maximum concurrent tile requests in flight.
///
/// This must be less than the prefetch lane's job channel capacity so the
/// window does not routinely meet a full lane. FUSE has its own lane, so it
/// needs no headroom here.
const MAX_CONCURRENT: usize = 128;

/// How long to wait before retrying when the lane is full and none of our own
/// tiles are in flight to free a slot.
const LANE_FULL_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

/// What the submission loop does after the lane refuses a tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// The lane is full and some of our tiles are in flight: one of their
    /// outcomes frees a place, so wait for it.
    WaitForOutcome,
    /// The lane is full and none of our tiles are in flight, so no outcome
    /// will come: look again after this long.
    RetryAfter(std::time::Duration),
    /// The lane is closed: this many tiles (in flight and queued) will never
    /// be generated.
    FailRemaining(usize),
}

/// Decide what to do after the lane refused a submission, with `in_flight`
/// tiles of ours submitted and `queued` not yet.
fn after_refusal(error: LaneError, in_flight: usize, queued: usize) -> Refusal {
    match error {
        LaneError::Full if in_flight > 0 => Refusal::WaitForOutcome,
        LaneError::Full => Refusal::RetryAfter(LANE_FULL_RETRY),
        LaneError::Closed => Refusal::FailRemaining(in_flight + queued),
    }
}

/// Authoritative status of the prewarm operation.
///
/// This struct is the single source of truth for prewarm progress.
/// Updated atomically by the context as jobs complete.
#[derive(Debug, Clone)]
pub struct PrewarmStatus {
    /// Airport ICAO code being prewarmed.
    pub icao: String,
    /// Total tiles to process (including cache hits).
    pub total: usize,
    /// Tiles successfully generated.
    pub completed: usize,
    /// Tiles that failed to generate.
    pub failed: usize,
    /// Tiles that were already in memory cache.
    pub cache_hits: usize,
    /// Tiles skipped because their region is owned by a patch.
    pub patch_skipped: usize,
    /// Tiles that already exist on disk (XEL cache, etc.).
    pub disk_hits: usize,
    /// Number of tiles that actually need generation (after all filtering).
    pub to_generate: usize,
    /// Whether prewarm has finished (success or failure).
    pub is_complete: bool,
    /// Whether prewarm was cancelled by user.
    pub was_cancelled: bool,
}

impl PrewarmStatus {
    /// Create initial status for a prewarm operation.
    fn new(icao: String, total: usize) -> Self {
        Self {
            icao,
            total,
            completed: 0,
            failed: 0,
            cache_hits: 0,
            patch_skipped: 0,
            disk_hits: 0,
            to_generate: total,
            is_complete: false,
            was_cancelled: false,
        }
    }

    /// Count the outcome of one tile: Generated and AlreadyCached are
    /// completed, Failed and Dropped (a receipt dropped unanswered) failed.
    fn record(&mut self, outcome: LaneOutcome) {
        match outcome {
            LaneOutcome::Generated | LaneOutcome::AlreadyCached => self.completed += 1,
            LaneOutcome::Failed | LaneOutcome::Dropped => self.failed += 1,
        }
    }

    /// Number of tiles currently in flight (submitted but not yet complete).
    pub fn in_flight(&self) -> usize {
        self.total.saturating_sub(
            self.completed + self.failed + self.cache_hits + self.patch_skipped + self.disk_hits,
        )
    }

    /// Progress as a fraction from 0.0 to 1.0.
    ///
    /// Based on tiles that actually need generation (`to_generate`), not the
    /// total including filtered tiles. This ensures the progress bar starts
    /// at 0% and reaches 100% representing actual work done.
    pub fn progress_fraction(&self) -> f64 {
        if self.to_generate == 0 {
            return 1.0; // Nothing to generate = complete
        }
        self.completed as f64 / self.to_generate as f64
    }

    /// Number of tiles that need generation (after all filtering).
    pub fn tiles_to_process(&self) -> usize {
        self.to_generate
    }

    /// Total tiles that have been processed (completed + failed + cache_hits + patch_skipped + disk_hits).
    pub fn processed(&self) -> usize {
        self.completed + self.failed + self.cache_hits + self.patch_skipped + self.disk_hits
    }
}

/// Handle to a running prewarm operation.
///
/// Provides read-only access to status and ability to cancel.
/// Lightweight and cheap to clone.
#[derive(Clone)]
pub struct PrewarmHandle {
    status: Arc<Mutex<PrewarmStatus>>,
    cancellation: CancellationToken,
}

impl PrewarmHandle {
    /// Get current prewarm status (snapshot).
    ///
    /// Returns a clone of the current status. This is cheap since
    /// PrewarmStatus is small and the lock is held briefly.
    pub fn status(&self) -> PrewarmStatus {
        self.status.lock().clone()
    }

    /// Request cancellation of the prewarm operation.
    ///
    /// Cancellation is cooperative - in-flight jobs may still complete.
    pub fn cancel(&self) {
        info!("Prewarm cancellation requested");
        self.cancellation.cancel();
    }

    /// Check if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Get the cancellation token (for child operations).
    pub fn cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }
}

/// Internal context that drives the prewarm operation.
///
/// Runs as a self-driving tokio task. Updates shared status as jobs complete.
struct PrewarmContext<M: MemoryCache> {
    tiles: Vec<TileCoord>,
    lane: Arc<dyn PrefetchLane>,
    memory_cache: Arc<M>,
    ortho_index: Arc<OrthoUnionIndex>,
    geo_index: Option<Arc<GeoIndex>>,
    status: Arc<Mutex<PrewarmStatus>>,
    cancellation: CancellationToken,
}

impl<M: MemoryCache + Send + Sync + 'static> PrewarmContext<M> {
    /// Start a prewarm operation and return a handle.
    ///
    /// Spawns a self-driving task on the provided runtime that:
    /// 1. Filters out already-cached tiles
    /// 2. Submits jobs with a sliding window of MAX_CONCURRENT
    /// 3. Updates shared status as jobs complete
    /// 4. Marks complete when all jobs finish or cancelled
    ///
    /// # Arguments
    ///
    /// * `icao` - Airport ICAO code (for display)
    /// * `tiles` - Tiles to prewarm
    /// * `lane` - Prefetch lane that generates the tiles
    /// * `memory_cache` - Cache to check for already-cached tiles
    /// * `ortho_index` - Index for checking disk-resident tiles (patches, cache)
    /// * `geo_index` - Geospatial index for patched region filtering
    /// * `runtime` - Tokio runtime handle to spawn the task on
    pub fn start(
        icao: String,
        tiles: Vec<TileCoord>,
        lane: Arc<dyn PrefetchLane>,
        memory_cache: Arc<M>,
        ortho_index: Arc<OrthoUnionIndex>,
        geo_index: Option<Arc<GeoIndex>>,
        runtime: &Handle,
    ) -> PrewarmHandle {
        let total = tiles.len();
        let (context, handle) = Self::new(
            icao.clone(),
            tiles,
            lane,
            memory_cache,
            ortho_index,
            geo_index,
        );

        if total == 0 {
            // No tiles to process - mark complete immediately
            let mut s = context.status.lock();
            s.is_complete = true;
            info!(icao = %icao, "Prewarm started with no tiles");
            drop(s);
            return handle;
        }

        info!(icao = %icao, total, "Starting prewarm context");
        runtime.spawn(context.run());

        handle
    }

    /// Build the context and its handle without running anything.
    ///
    /// [`start`](Self::start) spawns `run` on a runtime; a test awaits it.
    fn new(
        icao: String,
        tiles: Vec<TileCoord>,
        lane: Arc<dyn PrefetchLane>,
        memory_cache: Arc<M>,
        ortho_index: Arc<OrthoUnionIndex>,
        geo_index: Option<Arc<GeoIndex>>,
    ) -> (Self, PrewarmHandle) {
        let total = tiles.len();
        let status = Arc::new(Mutex::new(PrewarmStatus::new(icao, total)));
        let cancellation = CancellationToken::new();

        let handle = PrewarmHandle {
            status: Arc::clone(&status),
            cancellation: cancellation.clone(),
        };

        let context = Self {
            tiles,
            lane,
            memory_cache,
            ortho_index,
            geo_index,
            status,
            cancellation,
        };

        (context, handle)
    }

    /// Main execution loop.
    async fn run(self) {
        // Step 1: Filter out cached tiles
        let mut to_generate = Vec::with_capacity(self.tiles.len());

        for tile in &self.tiles {
            if self
                .memory_cache
                .get(tile.row, tile.col, tile.zoom)
                .await
                .is_some()
            {
                self.increment_cache_hits();
            } else {
                to_generate.push(*tile);
            }
        }

        // Step 1b: Filter out tiles in patched regions (region-level ownership)
        let before_patch = to_generate.len();
        if let Some(ref geo_index) = self.geo_index {
            let gi = Arc::clone(geo_index);
            to_generate.retain(|tile| {
                let (lat, lon) = tile.to_lat_lon();
                let dsf = DsfTileCoord::from_lat_lon(lat, lon);
                !gi.contains::<PatchCoverage>(&DsfRegion::new(dsf.lat, dsf.lon))
            });
        }
        let patch_skipped = before_patch - to_generate.len();
        if patch_skipped > 0 {
            let mut s = self.status.lock();
            s.patch_skipped = patch_skipped;
        }

        // Step 1c: Filter out tiles already on disk (XEL cache, etc.)
        // Use chunk_origin() for the canonical tile → chunk coordinate conversion
        let before_disk = to_generate.len();
        to_generate.retain(|tile| {
            let (chunk_row, chunk_col, chunk_zoom) = tile.chunk_origin();
            !self
                .ortho_index
                .dds_tile_exists(chunk_row, chunk_col, chunk_zoom)
        });
        let disk_hits = before_disk - to_generate.len();
        {
            let mut s = self.status.lock();
            if disk_hits > 0 {
                s.disk_hits = disk_hits;
            }
            s.to_generate = to_generate.len();
        }

        let cache_hits = {
            let s = self.status.lock();
            s.cache_hits
        };

        info!(
            total = self.tiles.len(),
            cache_hits,
            patch_skipped,
            disk_hits,
            to_generate = to_generate.len(),
            "Prewarm tile filtering complete"
        );

        if to_generate.is_empty() {
            // All tiles were cached or already on disk
            self.mark_complete();
            return;
        }

        // Check for early cancellation
        if self.cancellation.is_cancelled() {
            self.mark_cancelled(to_generate.len());
            return;
        }

        // Steps 2-4: keep a sliding window of tiles in flight on the lane and
        // count each outcome as its receipt resolves. `submit_with_receipt`
        // spawns onto the current runtime, which this task runs on.
        let mut pending = FuturesUnordered::new();
        let mut queue = to_generate.into_iter().peekable();

        loop {
            // What the lane's refusal, if it refused, tells us to do next.
            let mut refusal = None;
            while pending.len() < MAX_CONCURRENT {
                let Some(&tile) = queue.peek() else { break };
                match self.lane.submit_with_receipt(tile) {
                    Ok(receipt) => {
                        queue.next();
                        pending.push(receipt.outcome());
                    }
                    Err(error) => match after_refusal(error, pending.len(), queue.len()) {
                        Refusal::FailRemaining(count) => {
                            warn!(?tile, "Prefetch lane closed - failing remaining tiles");
                            self.mark_all_failed(count);
                            return;
                        }
                        wait => {
                            refusal = Some(wait);
                            break;
                        }
                    },
                }
            }

            if pending.is_empty() && queue.peek().is_none() {
                break;
            }

            // A full lane with nothing of ours in flight has no completion to
            // wait for, so poll for room instead.
            let retry = async {
                match refusal {
                    Some(Refusal::RetryAfter(delay)) => tokio::time::sleep(delay).await,
                    _ => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                biased;

                _ = self.cancellation.cancelled() => {
                    let remaining = pending.len() + queue.len();
                    info!(
                        completed = self.status.lock().completed,
                        remaining,
                        "Prewarm cancelled"
                    );
                    self.mark_cancelled(remaining);
                    return;
                }

                Some(outcome) = pending.next() => self.handle_outcome(outcome),

                _ = retry => {}
            }
        }

        // Step 5: Mark complete
        self.mark_complete();
    }

    /// Count the outcome of one tile.
    fn handle_outcome(&self, outcome: LaneOutcome) {
        self.status.lock().record(outcome);
    }

    /// Increment cache hits count.
    fn increment_cache_hits(&self) {
        let mut s = self.status.lock();
        s.cache_hits += 1;
    }

    /// Mark prewarm as complete.
    fn mark_complete(&self) {
        let mut s = self.status.lock();
        s.is_complete = true;
        info!(
            completed = s.completed,
            failed = s.failed,
            cache_hits = s.cache_hits,
            patch_skipped = s.patch_skipped,
            disk_hits = s.disk_hits,
            total = s.total,
            "Prewarm complete"
        );
    }

    /// Mark prewarm as cancelled.
    fn mark_cancelled(&self, remaining: usize) {
        let mut s = self.status.lock();
        s.is_complete = true;
        s.was_cancelled = true;
        info!(
            completed = s.completed,
            remaining, "Prewarm marked cancelled"
        );
    }

    /// Mark all remaining tiles as failed.
    fn mark_all_failed(&self, count: usize) {
        let mut s = self.status.lock();
        s.failed += count;
        s.is_complete = true;
        warn!(failed = s.failed, "Prewarm failed - prefetch lane closed");
    }
}

/// Start a prewarm operation.
///
/// This is the public API for starting prewarm. Returns a handle that can be
/// used to query status and cancel the operation.
///
/// # Arguments
///
/// * `icao` - Airport ICAO code (for display)
/// * `tiles` - Tiles to prewarm
/// * `lane` - Prefetch lane that generates the tiles
/// * `memory_cache` - Cache to check for already-cached tiles
/// * `ortho_index` - Index for checking disk-resident tiles (patches, cache)
/// * `geo_index` - Geospatial index for patched region filtering
/// * `runtime` - Tokio runtime handle
pub fn start_prewarm<M: MemoryCache + Send + Sync + 'static>(
    icao: String,
    tiles: Vec<TileCoord>,
    lane: Arc<dyn PrefetchLane>,
    memory_cache: Arc<M>,
    ortho_index: Arc<OrthoUnionIndex>,
    geo_index: Option<Arc<GeoIndex>>,
    runtime: &Handle,
) -> PrewarmHandle {
    PrewarmContext::start(
        icao,
        tiles,
        lane,
        memory_cache,
        ortho_index,
        geo_index,
        runtime,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn test_status_new() {
        let status = PrewarmStatus::new("KSFO".to_string(), 100);
        assert_eq!(status.icao, "KSFO");
        assert_eq!(status.total, 100);
        assert_eq!(status.completed, 0);
        assert_eq!(status.failed, 0);
        assert_eq!(status.cache_hits, 0);
        assert_eq!(status.disk_hits, 0);
        assert!(!status.is_complete);
        assert!(!status.was_cancelled);
    }

    #[test]
    fn test_status_in_flight() {
        let mut status = PrewarmStatus::new("TEST".to_string(), 100);
        assert_eq!(status.in_flight(), 100);

        status.completed = 30;
        status.failed = 5;
        status.cache_hits = 10;
        status.disk_hits = 5;
        assert_eq!(status.in_flight(), 50); // 100 - 30 - 5 - 10 - 5
    }

    #[test]
    fn test_status_progress_fraction() {
        let mut status = PrewarmStatus::new("TEST".to_string(), 100);
        // to_generate defaults to total initially
        assert_eq!(status.progress_fraction(), 0.0);

        // After filtering, to_generate is reduced
        status.to_generate = 60;
        status.cache_hits = 10;
        status.disk_hits = 30;

        // Progress based on completed / to_generate (not total)
        status.completed = 30;
        assert!((status.progress_fraction() - 0.5).abs() < 0.001);

        // Empty prewarm should show as complete
        let empty = PrewarmStatus::new("TEST".to_string(), 0);
        assert_eq!(empty.progress_fraction(), 1.0);
    }

    #[test]
    fn test_status_processed() {
        let mut status = PrewarmStatus::new("TEST".to_string(), 100);
        assert_eq!(status.processed(), 0);

        status.completed = 25;
        status.failed = 5;
        status.cache_hits = 10;
        status.disk_hits = 10;
        assert_eq!(status.processed(), 50);
    }

    #[test]
    fn test_handle_cancel() {
        let status = Arc::new(Mutex::new(PrewarmStatus::new("TEST".to_string(), 10)));
        let cancellation = CancellationToken::new();

        let handle = PrewarmHandle {
            status,
            cancellation,
        };

        assert!(!handle.is_cancelled());
        handle.cancel();
        assert!(handle.is_cancelled());
    }

    #[test]
    fn test_handle_status_clone() {
        let status = Arc::new(Mutex::new(PrewarmStatus::new("KJFK".to_string(), 50)));
        let cancellation = CancellationToken::new();

        let handle = PrewarmHandle {
            status: Arc::clone(&status),
            cancellation,
        };

        // Modify underlying status
        {
            let mut s = status.lock();
            s.completed = 25;
        }

        // Handle should see updated status
        let snapshot = handle.status();
        assert_eq!(snapshot.completed, 25);
        assert_eq!(snapshot.icao, "KJFK");
    }

    #[test]
    fn test_progress_fraction_based_on_to_generate_not_total() {
        // Simulates: 5652 total, 3136 patch_skipped, 46 disk_hits, 2470 to generate
        let mut status = PrewarmStatus::new("LFLL".to_string(), 5652);
        status.to_generate = 2470;
        status.patch_skipped = 3136;
        status.disk_hits = 46;

        // Before any work, progress should be 0% (not 56%)
        assert!(
            status.progress_fraction() < 0.01,
            "Progress should be ~0% before any tiles are generated, got {:.1}%",
            status.progress_fraction() * 100.0
        );

        // After generating half the tiles that need work
        status.completed = 1235;
        assert!(
            (status.progress_fraction() - 0.5).abs() < 0.01,
            "Progress should be ~50% after generating half of to_generate, got {:.1}%",
            status.progress_fraction() * 100.0
        );

        // After all generation complete
        status.completed = 2470;
        assert!(
            (status.progress_fraction() - 1.0).abs() < 0.01,
            "Progress should be 100% when all to_generate tiles are done, got {:.1}%",
            status.progress_fraction() * 100.0
        );
    }

    #[test]
    fn test_progress_fraction_zero_to_generate_is_complete() {
        // All tiles filtered out (all patch-owned or disk hits)
        let mut status = PrewarmStatus::new("KSFO".to_string(), 100);
        status.to_generate = 0;
        status.patch_skipped = 80;
        status.disk_hits = 20;

        assert_eq!(
            status.progress_fraction(),
            1.0,
            "Progress should be 100% when nothing needs generating"
        );
    }

    #[test]
    fn test_tiles_to_process_returns_to_generate() {
        let mut status = PrewarmStatus::new("EDDB".to_string(), 8000);
        status.to_generate = 3000;
        status.patch_skipped = 4500;
        status.disk_hits = 500;

        assert_eq!(
            status.tiles_to_process(),
            3000,
            "tiles_to_process should return the number of tiles that need generation"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Integration tests: disk-existence filtering via OrthoUnionIndex
    // ─────────────────────────────────────────────────────────────────────────

    use crate::ortho_union::{OrthoSource, OrthoUnionIndex};
    use crate::runtime::LaneReceipt;
    use tempfile::TempDir;
    use tokio::sync::mpsc;
    use tokio::sync::oneshot;

    /// A submission the test lane received, awaiting the test's answer.
    struct LaneRequest {
        response_tx: Option<oneshot::Sender<LaneOutcome>>,
    }

    /// Mock lane that hands each receipted submission to the test, which
    /// answers it with an outcome.
    struct TestLane {
        sender: mpsc::Sender<LaneRequest>,
    }

    impl PrefetchLane for TestLane {
        fn submit(&self, _tile: TileCoord) -> Result<(), LaneError> {
            Ok(())
        }

        fn submit_with_receipt(&self, _tile: TileCoord) -> Result<LaneReceipt, LaneError> {
            let (tx, rx) = oneshot::channel();
            self.sender
                .try_send(LaneRequest {
                    response_tx: Some(tx),
                })
                .map_err(|_| LaneError::Full)?;
            Ok(LaneReceipt::from_outcome_channel(rx))
        }

        fn load(&self) -> f64 {
            0.0
        }
    }

    /// Mock MemoryCache that always returns None (empty cache).
    struct EmptyMemoryCache;

    impl MemoryCache for EmptyMemoryCache {
        fn get(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
        ) -> impl std::future::Future<Output = Option<Bytes>> + Send {
            async { None }
        }

        fn put(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
            _data: Bytes,
        ) -> impl std::future::Future<Output = ()> + Send {
            async {}
        }

        fn size_bytes(&self) -> usize {
            0
        }

        fn entry_count(&self) -> usize {
            0
        }
    }

    /// A lane that answers each receipted submission as it is made, from a
    /// script: `Some(outcome)` resolves the receipt, `None` drops its sender
    /// (a receipt dropped unanswered). When the script runs out it repeats
    /// `Generated`. Nothing has to run beside the test for `run()` to finish.
    struct AnsweringLane {
        script: Mutex<std::collections::VecDeque<Option<LaneOutcome>>>,
        submitted: Mutex<Vec<TileCoord>>,
    }

    impl AnsweringLane {
        fn new(script: Vec<Option<LaneOutcome>>) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(script.into()),
                submitted: Mutex::new(Vec::new()),
            })
        }

        fn submitted(&self) -> Vec<TileCoord> {
            self.submitted.lock().clone()
        }

        fn generating() -> Arc<Self> {
            Self::new(Vec::new())
        }
    }

    impl PrefetchLane for AnsweringLane {
        fn submit(&self, _tile: TileCoord) -> Result<(), LaneError> {
            Ok(())
        }

        fn submit_with_receipt(&self, tile: TileCoord) -> Result<LaneReceipt, LaneError> {
            self.submitted.lock().push(tile);
            let answer = self
                .script
                .lock()
                .pop_front()
                .unwrap_or(Some(LaneOutcome::Generated));
            let (tx, rx) = oneshot::channel();
            if let Some(outcome) = answer {
                let _ = tx.send(outcome);
            }
            Ok(LaneReceipt::from_outcome_channel(rx))
        }

        fn load(&self) -> f64 {
            0.0
        }
    }

    /// Create an OrthoUnionIndex with DDS files for specific tiles.
    fn create_index_with_dds(temp: &TempDir, dds_files: &[&str]) -> Arc<OrthoUnionIndex> {
        let pkg_dir = temp.path().join("test_ortho");
        std::fs::create_dir_all(pkg_dir.join("textures")).unwrap();

        for filename in dds_files {
            std::fs::write(pkg_dir.join("textures").join(filename), b"dds content").unwrap();
        }

        let source = OrthoSource::new_package("test", &pkg_dir);
        Arc::new(OrthoUnionIndex::with_sources(vec![source]))
    }

    #[tokio::test]
    async fn test_prewarm_skips_tiles_on_disk() {
        let temp = TempDir::new().unwrap();

        // Prewarm uses tile-level coords (row, col, zoom), but dds_tile_exists()
        // needs chunk-level coords (row*16, col*16, zoom+4). DDS filenames on
        // disk use chunk coords. Tile (6, 12, 12) → chunk (96, 192, 16).
        let index = create_index_with_dds(
            &temp,
            &["96_192_BI16.dds", "96_208_BI16.dds"], // chunk coords for tiles (6,12) and (6,13)
        );

        // Verify the index finds these as chunk coords
        assert!(index.dds_tile_exists(96, 192, 16));
        assert!(index.dds_tile_exists(96, 208, 16));
        assert!(!index.dds_tile_exists(96, 224, 16));

        // Create tiles at tile-level coords: 2 on disk + 1 not on disk
        let tiles = vec![
            TileCoord {
                row: 6,
                col: 12,
                zoom: 12,
            }, // chunk (96, 192, 16) — on disk
            TileCoord {
                row: 6,
                col: 13,
                zoom: 12,
            }, // chunk (96, 208, 16) — on disk
            TileCoord {
                row: 6,
                col: 14,
                zoom: 12,
            }, // chunk (96, 224, 16) — NOT on disk
        ];

        let lane = AnsweringLane::generating();
        let (context, handle) = PrewarmContext::new(
            "TEST".to_string(),
            tiles,
            Arc::clone(&lane) as Arc<dyn PrefetchLane>,
            Arc::new(EmptyMemoryCache),
            index,
            None,
        );
        context.run().await;

        // Only the ONE tile not on disk is submitted
        let submitted = lane.submitted();
        assert_eq!(submitted.len(), 1, "Only non-disk tile should be submitted");
        assert_eq!(submitted[0].col, 14);

        let status = handle.status();
        assert!(status.is_complete);
        assert_eq!(status.disk_hits, 2, "Two tiles should be disk hits");
        assert_eq!(status.completed, 1, "One tile should be generated");
        assert_eq!(status.cache_hits, 0, "No memory cache hits");
    }

    /// Build a test GeoIndex with patched regions for the given coordinates.
    fn build_test_geo_index(regions: &[(i32, i32)]) -> Arc<GeoIndex> {
        let geo_index = Arc::new(GeoIndex::new());
        let entries: Vec<_> = regions
            .iter()
            .map(|&(lat, lon)| {
                (
                    DsfRegion::new(lat, lon),
                    PatchCoverage {
                        patch_name: "test_patch".to_string(),
                    },
                )
            })
            .collect();
        geo_index.populate(entries);
        geo_index
    }

    /// Build a test OrthoUnionIndex fixture (no patched regions — use GeoIndex).
    fn build_test_index(temp: &TempDir) -> Arc<OrthoUnionIndex> {
        let pkg_dir = temp.path().join("test_ortho");
        std::fs::create_dir_all(pkg_dir.join("textures")).unwrap();

        let source = OrthoSource::new_package("test", &pkg_dir);
        let index = OrthoUnionIndex::with_sources(vec![source]);
        Arc::new(index)
    }

    #[tokio::test]
    async fn test_prewarm_skips_patched_regions() {
        use crate::prefetch::tile_based::DsfTileCoord;

        let temp = TempDir::new().unwrap();

        // Build test index (no patched regions on the index itself)
        let index = build_test_index(&temp);

        // Build GeoIndex with patched region (33, -119)
        let geo_index = build_test_geo_index(&[(33, -119)]);

        // Create tiles: 2 in patched region + 1 outside
        // Use to_tile_coords to get valid chunk coords in DSF region (33, -119)
        let tc_patched = crate::coord::to_tile_coords(33.5, -118.5, 16).unwrap();
        let tc_patched2 = crate::coord::TileCoord {
            row: tc_patched.row + 1,
            col: tc_patched.col,
            zoom: 16,
        };
        // A tile clearly outside the patched region
        let tc_outside = crate::coord::to_tile_coords(60.0, 10.0, 16).unwrap();

        // Verify our coordinate expectations
        let dsf = DsfTileCoord::from_lat_lon(33.5, -118.5);
        assert_eq!(dsf.lat, 33);
        assert_eq!(dsf.lon, -119);

        let tiles = vec![tc_patched, tc_patched2, tc_outside];

        let lane = AnsweringLane::generating();
        let (context, handle) = PrewarmContext::new(
            "PATCH".to_string(),
            tiles,
            Arc::clone(&lane) as Arc<dyn PrefetchLane>,
            Arc::new(EmptyMemoryCache),
            index,
            Some(geo_index),
        );
        context.run().await;

        // Only the non-patched tile should be submitted
        let submitted = lane.submitted();
        assert_eq!(submitted.len(), 1);
        assert_eq!(
            submitted[0].row, tc_outside.row,
            "Only non-patched tile should be submitted"
        );

        let status = handle.status();
        assert!(status.is_complete);
        assert_eq!(status.patch_skipped, 2, "Two tiles should be patch-skipped");
        assert_eq!(status.completed, 1, "One tile should be generated");
    }

    #[tokio::test]
    async fn test_prewarm_all_tiles_on_disk() {
        let temp = TempDir::new().unwrap();

        // Tile (3, 4, 12) → chunk (48, 64, 16), tile (3, 5, 12) → chunk (48, 80, 16)
        let index = create_index_with_dds(&temp, &["48_64_BI16.dds", "48_80_BI16.dds"]);

        let tiles = vec![
            TileCoord {
                row: 3,
                col: 4,
                zoom: 12,
            },
            TileCoord {
                row: 3,
                col: 5,
                zoom: 12,
            },
        ];

        let lane = AnsweringLane::generating();
        let (context, handle) = PrewarmContext::new(
            "DISK".to_string(),
            tiles,
            Arc::clone(&lane) as Arc<dyn PrefetchLane>,
            Arc::new(EmptyMemoryCache),
            index,
            None,
        );
        context.run().await;

        assert!(lane.submitted().is_empty(), "Nothing should be submitted");
        let status = handle.status();
        assert!(
            status.is_complete,
            "Should complete immediately when all tiles on disk"
        );
        assert_eq!(status.disk_hits, 2);
        assert_eq!(status.completed, 0, "No tiles should need generation");
        assert_eq!(status.total, 2);
    }

    fn three_tiles() -> Vec<TileCoord> {
        (0..3)
            .map(|col| TileCoord {
                row: 6,
                col: 20 + col,
                zoom: 12,
            })
            .collect()
    }

    #[tokio::test]
    async fn test_prewarm_counts_each_outcome() {
        let temp = TempDir::new().unwrap();
        let lane = AnsweringLane::new(vec![
            Some(LaneOutcome::Generated),
            Some(LaneOutcome::AlreadyCached),
            Some(LaneOutcome::Failed),
        ]);

        let (context, handle) = PrewarmContext::new(
            "OUT".to_string(),
            three_tiles(),
            lane,
            Arc::new(EmptyMemoryCache),
            build_test_index(&temp),
            None,
        );
        context.run().await;

        let status = handle.status();
        assert!(status.is_complete);
        assert_eq!(status.completed, 2, "Generated and AlreadyCached count");
        assert_eq!(status.failed, 1);
    }

    #[test]
    fn test_record_counts_each_outcome() {
        let mut status = PrewarmStatus::new("X".to_string(), 3);

        status.record(LaneOutcome::Generated);
        status.record(LaneOutcome::AlreadyCached);
        status.record(LaneOutcome::Failed);

        assert_eq!((status.completed, status.failed), (2, 1));
    }

    #[test]
    fn test_record_counts_a_dropped_receipt_as_failed() {
        let mut status = PrewarmStatus::new("X".to_string(), 1);

        status.record(LaneOutcome::Dropped);

        assert_eq!((status.completed, status.failed), (0, 1));
    }

    #[tokio::test]
    async fn test_prewarm_counts_a_dropped_receipt_as_failed() {
        let temp = TempDir::new().unwrap();
        let (context, handle) = PrewarmContext::new(
            "DROP".to_string(),
            three_tiles()[..1].to_vec(),
            AnsweringLane::new(vec![None]),
            Arc::new(EmptyMemoryCache),
            build_test_index(&temp),
            None,
        );
        context.run().await;

        let status = handle.status();
        assert!(status.is_complete);
        assert_eq!(status.failed, 1);
    }

    #[test]
    fn test_a_full_lane_with_nothing_in_flight_retries() {
        assert_eq!(
            after_refusal(LaneError::Full, 0, 1),
            Refusal::RetryAfter(LANE_FULL_RETRY)
        );
        assert_eq!(
            after_refusal(LaneError::Full, 2, 1),
            Refusal::WaitForOutcome
        );
    }

    #[test]
    fn test_a_closed_lane_fails_what_is_in_flight_and_queued() {
        assert_eq!(
            after_refusal(LaneError::Closed, 2, 3),
            Refusal::FailRemaining(5)
        );
    }

    /// A lane that is full and holds none of our tiles has no completion to
    /// wait for; prewarm must poll until room appears, not fail or stall.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn test_prewarm_retries_when_the_lane_is_full() {
        struct FullThenOpen {
            refusals: std::sync::atomic::AtomicUsize,
            inner: TestLane,
        }
        impl PrefetchLane for FullThenOpen {
            fn submit(&self, tile: TileCoord) -> Result<(), LaneError> {
                self.inner.submit(tile)
            }
            fn submit_with_receipt(&self, tile: TileCoord) -> Result<LaneReceipt, LaneError> {
                use std::sync::atomic::Ordering;
                if self.refusals.fetch_add(1, Ordering::SeqCst) < 2 {
                    return Err(LaneError::Full);
                }
                self.inner.submit_with_receipt(tile)
            }
            fn load(&self) -> f64 {
                0.0
            }
        }

        let temp = TempDir::new().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let lane = Arc::new(FullThenOpen {
            refusals: std::sync::atomic::AtomicUsize::new(0),
            inner: TestLane { sender: tx },
        });

        let handle = start_prewarm(
            "FULL".to_string(),
            three_tiles()[..1].to_vec(),
            lane,
            Arc::new(EmptyMemoryCache),
            build_test_index(&temp),
            None,
            &tokio::runtime::Handle::current(),
        );

        let request = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("tile is resubmitted after the lane frees")
            .expect("tile submitted");
        let _ = request.response_tx.unwrap().send(LaneOutcome::Generated);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let status = handle.status();
        assert!(status.is_complete);
        assert_eq!(status.completed, 1);
        assert_eq!(status.failed, 0);
    }

    #[tokio::test]
    async fn test_prewarm_fails_remaining_tiles_when_the_lane_closes() {
        struct ClosedLane;
        impl PrefetchLane for ClosedLane {
            fn submit(&self, _: TileCoord) -> Result<(), LaneError> {
                Err(LaneError::Closed)
            }
            fn submit_with_receipt(&self, _: TileCoord) -> Result<LaneReceipt, LaneError> {
                Err(LaneError::Closed)
            }
            fn load(&self) -> f64 {
                0.0
            }
        }

        let temp = TempDir::new().unwrap();
        let (context, handle) = PrewarmContext::new(
            "CLOSED".to_string(),
            three_tiles(),
            Arc::new(ClosedLane),
            Arc::new(EmptyMemoryCache),
            build_test_index(&temp),
            None,
        );
        context.run().await;

        let status = handle.status();
        assert!(status.is_complete);
        assert_eq!(status.failed, 3);
    }
}
