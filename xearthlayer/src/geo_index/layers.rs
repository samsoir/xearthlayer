//! Layer data types for the GeoIndex.
//!
//! Each layer type defines a schema for one aspect of geospatial data stored
//! in the [`GeoIndex`](super::GeoIndex). Implementors of [`GeoLayer`] can be
//! stored and queried by type, enabling a schemaless design where each use case
//! defines the data it needs.

use std::time::Instant;

/// Marker trait for data types stored in the GeoIndex.
///
/// Each layer type defines a schema for one aspect of geospatial data.
/// Implementors must be `Send + Sync + 'static` for thread-safe storage,
/// and `Clone` for safe retrieval across thread boundaries.
///
/// # Example
///
/// ```
/// use xearthlayer::geo_index::GeoLayer;
///
/// #[derive(Debug, Clone)]
/// struct FlightPath {
///     callsign: String,
/// }
/// impl GeoLayer for FlightPath {}
/// ```
pub trait GeoLayer: Clone + Send + Sync + 'static {}

/// Indicates a region is owned by a scenery patch.
///
/// When present for a region in the GeoIndex, FUSE resolves that region's
/// files from the patch first and falls back to the packages only for files
/// the patch does not have (#51).
///
/// # Usage
///
/// ```
/// use xearthlayer::geo_index::{GeoIndex, DsfRegion, PatchCoverage};
///
/// let index = GeoIndex::new();
/// let region = DsfRegion::new(43, 6);
/// index.insert::<PatchCoverage>(region, PatchCoverage {
///     patch_name: "XEL Patch EU Nice 1".to_string(),
/// });
/// assert!(index.contains::<PatchCoverage>(&region));
/// ```
#[derive(Debug, Clone)]
pub struct PatchCoverage {
    /// Name of the patch owning this region.
    pub patch_name: String,
}

impl GeoLayer for PatchCoverage {}

/// Marks a DSF region as retained by X-Plane, inferred as the prefetch box's
/// regions plus a buffer.
///
/// Inserted/removed by `PrefetchBox::update_retention_with_shape` each cruise
/// cycle.
#[derive(Debug, Clone, Copy)]
pub struct RetainedRegion;

impl GeoLayer for RetainedRegion {}

/// Tracks the prefetch state of a DSF region in the XEL Window.
///
/// Follows a two-phase commit pattern:
/// - `InProgress`: tiles submitted to executor, awaiting cache confirmation
/// - `Prefetched`: all tiles confirmed in cache
/// - `NoCoverage`: no scenery data exists for this region (skip silently)
/// - `Deferred`: has coverage but did not complete; skipped until `retry_after`
///
/// `Prefetched` and `NoCoverage` are terminal; `Deferred` is not — see
/// [`RegionState::Deferred`].
///
/// Regions not in the index are considered "absent" (eligible for prefetch).
#[derive(Debug, Clone)]
pub struct PrefetchedRegion {
    state: RegionState,
    since: Instant,
}

/// The state of a prefetched DSF region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionState {
    /// Tiles submitted to executor, awaiting cache confirmation.
    InProgress,
    /// All tiles confirmed in cache.
    Prefetched,
    /// No scenery data exists for this region.
    NoCoverage,
    /// Has coverage, could not be completed yet; skipped until `retry_after`.
    ///
    /// Deliberately NOT terminal. A region here is retried once the deadline
    /// passes, which keeps its tiles available to a future provider-fallback
    /// feature — see the spec's "Governing constraint" section.
    Deferred {
        /// The instant at which this region becomes eligible for prefetch again.
        retry_after: Instant,
    },
}

impl PrefetchedRegion {
    /// Create a new `InProgress` state (tiles submitted, awaiting confirmation).
    pub fn in_progress() -> Self {
        Self {
            state: RegionState::InProgress,
            since: Instant::now(),
        }
    }

    /// Create a new `Prefetched` state (all tiles confirmed in cache).
    pub fn prefetched() -> Self {
        Self {
            state: RegionState::Prefetched,
            since: Instant::now(),
        }
    }

    /// Create a new `NoCoverage` state (no scenery data for this region).
    pub fn no_coverage() -> Self {
        Self {
            state: RegionState::NoCoverage,
            since: Instant::now(),
        }
    }

    /// Create a `Deferred` state that becomes eligible again at `retry_after`.
    pub fn deferred(retry_after: Instant) -> Self {
        Self {
            state: RegionState::Deferred { retry_after },
            since: Instant::now(),
        }
    }

    /// Returns `true` if this region is in the `Deferred` state.
    pub fn is_deferred(&self) -> bool {
        matches!(self.state, RegionState::Deferred { .. })
    }

    /// The raw lifecycle state.
    pub fn state(&self) -> RegionState {
        self.state
    }

    /// Returns `true` if this region is in the `InProgress` state.
    pub fn is_in_progress(&self) -> bool {
        self.state == RegionState::InProgress
    }

    /// Returns `true` if this region is in the `Prefetched` state.
    pub fn is_prefetched(&self) -> bool {
        self.state == RegionState::Prefetched
    }

    /// Returns `true` if this region is in the `NoCoverage` state.
    pub fn is_no_coverage(&self) -> bool {
        self.state == RegionState::NoCoverage
    }

    /// Returns `true` if this `InProgress` region has exceeded the staleness timeout.
    ///
    /// Only `InProgress` regions can be stale. `Prefetched` and `NoCoverage`
    /// are terminal states and never expire.
    ///
    /// `Deferred` is excluded too, and that exclusion is load-bearing rather
    /// than incidental: a `Deferred` region *does* expire, but on its own
    /// `retry_after` deadline, consumed by [`Self::should_prefetch`]. If it
    /// were also reported stale here, `evaluate_stale_regions` would re-judge
    /// it on every maintenance cycle and add a strike each time, collapsing the
    /// escalating backoff ladder that deferral exists to provide.
    pub fn is_stale(&self, timeout: std::time::Duration) -> bool {
        self.is_stale_at(timeout, Instant::now())
    }

    /// [`Self::is_stale`] judged at `now`.
    pub fn is_stale_at(&self, timeout: std::time::Duration, now: Instant) -> bool {
        self.state == RegionState::InProgress
            && now.saturating_duration_since(self.since) >= timeout
    }

    /// Returns `true` if the given region should be prefetched.
    ///
    /// Absent means never evaluated — eligible. `InProgress`, `Prefetched` and
    /// `NoCoverage` are all skipped. `Deferred` is skipped only until its
    /// deadline passes; this is the one state that expires, which is why this
    /// can no longer be a bare `!contains()`.
    pub fn should_prefetch(index: &super::GeoIndex, region: &super::DsfRegion) -> bool {
        Self::should_prefetch_at(index, region, Instant::now())
    }

    /// [`Self::should_prefetch`] judged at `now`.
    pub fn should_prefetch_at(
        index: &super::GeoIndex,
        region: &super::DsfRegion,
        now: Instant,
    ) -> bool {
        match index.get::<PrefetchedRegion>(region) {
            None => true,
            Some(entry) => match entry.state() {
                RegionState::Deferred { retry_after } => now >= retry_after,
                _ => false,
            },
        }
    }
}

impl GeoLayer for PrefetchedRegion {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo_index::{DsfRegion, GeoIndex};

    #[test]
    fn test_retained_region_is_geo_layer() {
        let index = GeoIndex::new();
        let region = DsfRegion::new(50, 9);
        index.insert::<RetainedRegion>(region, RetainedRegion);
        assert!(index.contains::<RetainedRegion>(&region));
    }

    #[test]
    fn test_retained_region_removal() {
        let index = GeoIndex::new();
        let region = DsfRegion::new(50, 9);
        index.insert::<RetainedRegion>(region, RetainedRegion);
        index.remove::<RetainedRegion>(&region);
        assert!(!index.contains::<RetainedRegion>(&region));
    }

    #[test]
    fn test_patch_coverage_clone() {
        let pc = PatchCoverage {
            patch_name: "Test Patch".to_string(),
        };
        let cloned = pc.clone();
        assert_eq!(cloned.patch_name, "Test Patch");
    }

    #[test]
    fn test_patch_coverage_debug() {
        let pc = PatchCoverage {
            patch_name: "Test".to_string(),
        };
        let debug = format!("{:?}", pc);
        assert!(debug.contains("PatchCoverage"));
        assert!(debug.contains("Test"));
    }

    #[test]
    fn test_prefetched_region_in_progress() {
        let index = GeoIndex::new();
        let region = DsfRegion::new(50, 9);
        index.insert::<PrefetchedRegion>(region, PrefetchedRegion::in_progress());
        let state = index.get::<PrefetchedRegion>(&region).unwrap();
        assert!(state.is_in_progress());
        assert!(!state.is_prefetched());
        assert!(!state.is_no_coverage());
    }

    #[test]
    fn test_prefetched_region_confirmed() {
        let index = GeoIndex::new();
        let region = DsfRegion::new(50, 9);
        index.insert::<PrefetchedRegion>(region, PrefetchedRegion::prefetched());
        let state = index.get::<PrefetchedRegion>(&region).unwrap();
        assert!(state.is_prefetched());
    }

    #[test]
    fn test_prefetched_region_no_coverage() {
        let index = GeoIndex::new();
        let region = DsfRegion::new(50, 9);
        index.insert::<PrefetchedRegion>(region, PrefetchedRegion::no_coverage());
        let state = index.get::<PrefetchedRegion>(&region).unwrap();
        assert!(state.is_no_coverage());
    }

    #[test]
    fn test_prefetched_region_staleness_timeout() {
        use std::time::Duration;
        let timeout = Duration::from_secs(120);
        let r = PrefetchedRegion::in_progress();
        // Not stale until the timeout has passed since it began, stale at it.
        assert!(!r.is_stale_at(timeout, r.since + Duration::from_secs(119)));
        assert!(r.is_stale_at(timeout, r.since + timeout));
        // Terminal states never expire, however long the wait.
        let later = Duration::from_secs(3600);
        let done = PrefetchedRegion::prefetched();
        assert!(!done.is_stale_at(timeout, done.since + later));
        let none = PrefetchedRegion::no_coverage();
        assert!(!none.is_stale_at(timeout, none.since + later));
    }

    #[test]
    fn test_prefetched_region_should_prefetch() {
        let index = GeoIndex::new();
        let region = DsfRegion::new(50, 9);

        // Absent → should prefetch
        assert!(PrefetchedRegion::should_prefetch(&index, &region));

        // InProgress → should NOT prefetch
        index.insert::<PrefetchedRegion>(region, PrefetchedRegion::in_progress());
        assert!(!PrefetchedRegion::should_prefetch(&index, &region));

        // Prefetched → should NOT prefetch
        index.insert::<PrefetchedRegion>(region, PrefetchedRegion::prefetched());
        assert!(!PrefetchedRegion::should_prefetch(&index, &region));

        // NoCoverage → should NOT prefetch
        index.insert::<PrefetchedRegion>(region, PrefetchedRegion::no_coverage());
        assert!(!PrefetchedRegion::should_prefetch(&index, &region));
    }

    #[test]
    fn test_deferred_region_becomes_prefetchable_when_retry_after_passes() {
        use std::time::Duration;

        let index = GeoIndex::new();
        let region = DsfRegion::new(47, 8);
        let t0 = Instant::now();
        index.insert::<PrefetchedRegion>(
            region,
            PrefetchedRegion::deferred(t0 + Duration::from_secs(60)),
        );
        assert!(
            !PrefetchedRegion::should_prefetch_at(&index, &region, t0),
            "a region still inside its deferral window must not be planned"
        );
        assert!(
            !PrefetchedRegion::should_prefetch_at(&index, &region, t0 + Duration::from_secs(59)),
            "one moment before its deadline it is still deferred"
        );
        assert!(
            PrefetchedRegion::should_prefetch_at(&index, &region, t0 + Duration::from_secs(60)),
            "a region whose deferral has elapsed must become eligible again"
        );
    }

    #[test]
    fn test_deferred_is_never_stale() {
        use std::time::Duration;

        // `evaluate_stale_regions` must not see Deferred regions — they re-enter
        // the machine through the planner so the tiles are genuinely re-submitted.
        let r = PrefetchedRegion::deferred(Instant::now() - Duration::from_secs(600));
        assert!(!r.is_stale(Duration::from_secs(1)));
    }

    // Compile-time assertions for trait bounds
    fn _assert_send_sync<T: Send + Sync + 'static>() {}
    fn _assert_geo_layer_bounds() {
        _assert_send_sync::<PatchCoverage>();
        _assert_send_sync::<PrefetchedRegion>();
    }
}
