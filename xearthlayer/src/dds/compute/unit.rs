//! What a compute unit shares with the scheduler (#475): a GPU unit's
//! tiles waiting and in flight, its `L` and `P`, its busy time; the CPU
//! unit's `C`.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::estimate::RunningEstimate;
use crate::dds::gpu_channel::{GpuEncoderChannel, GpuEncoderChannels, GpuLane};
use crate::dds::gpu_health::SharedGpuHealth;

/// When a GPU had tiles in flight: the total of the periods that ended, and
/// the start of the one under way.
#[derive(Debug, Default)]
struct Busy {
    total: Duration,
    since: Option<Instant>,
}

/// A GPU unit's load, written by its worker and its callers, read by the
/// scheduler and the dashboard (#475).
#[derive(Debug, Default)]
pub struct GpuUnitLoad {
    /// Tiles routed to the unit and not yet taken by its worker, by lane.
    waiting: [AtomicUsize; 2],
    /// Tiles the worker has begun and not finished.
    in_flight: AtomicUsize,
    /// Whether its start trial is done: until then it is "starting".
    ready: AtomicBool,
    /// `L`: the process time of tiles begun with no other in flight.
    pub latency: RunningEstimate,
    /// `P`: the time between finishes while the worker had more work.
    pub period: RunningEstimate,
    busy: Mutex<Busy>,
    /// The tiles' process times summed, by lane: the dashboard splits the
    /// busy time by lane with them.
    tile_nanos: [AtomicU64; 2],
    /// Tests only: how many times the worker has gone idle, counted once
    /// it has cleared its backlog and before it waits.
    #[cfg(test)]
    pub idles: AtomicUsize,
}

impl GpuUnitLoad {
    /// An idle unit, starting, with no figures.
    pub fn new() -> Self {
        Self::default()
    }

    /// Counts one tile of `lane` routed to the unit, until the returned
    /// reservation drops: when the worker takes the tile, or when the tile
    /// goes elsewhere.
    pub fn reserve(self: &Arc<Self>, lane: GpuLane) -> Reservation {
        self.waiting[lane.index()].fetch_add(1, Ordering::AcqRel);
        Reservation {
            load: Arc::clone(self),
            lane,
        }
    }

    /// Tiles of `lane` routed to the unit and not yet taken.
    pub fn waiting(&self, lane: GpuLane) -> usize {
        self.waiting[lane.index()].load(Ordering::Acquire)
    }

    /// Tiles begun and not finished.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// The worker: `tiles` are in flight from `at`, its clock's time. The
    /// unit is busy while any is.
    ///
    /// One writer only: the unit's worker thread. Concurrent writers could
    /// apply the busy transitions out of order, and a reader may briefly see
    /// [`in_flight`](Self::in_flight) and [`busy`](Self::busy) disagree.
    pub fn set_in_flight(&self, tiles: usize, at: Instant) {
        let before = self.in_flight.swap(tiles, Ordering::AcqRel);
        let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        match (before > 0, tiles > 0) {
            (false, true) => busy.since = Some(at),
            (true, false) => {
                if let Some(since) = busy.since.take() {
                    busy.total += at.saturating_duration_since(since);
                }
            }
            _ => {}
        }
    }

    /// How long the unit had tiles in flight, up to `now`.
    pub fn busy(&self, now: Instant) -> Duration {
        let busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        busy.total
            + busy
                .since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    /// The worker: a tile of `lane` finished after `took` in the worker.
    pub fn record_tile(&self, lane: GpuLane, took: Duration) {
        let nanos = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        self.tile_nanos[lane.index()].fetch_add(nanos, Ordering::AcqRel);
    }

    /// The process times of `lane`'s finished tiles, summed.
    pub fn tile_time(&self, lane: GpuLane) -> Duration {
        Duration::from_nanos(self.tile_nanos[lane.index()].load(Ordering::Acquire))
    }

    /// The worker: the start trial is done, tiles may be routed here.
    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    /// Whether the start trial is done.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
}

/// One tile's place in a GPU unit's waiting count, from the routing
/// decision until the worker takes the tile, or the tile goes elsewhere.
#[derive(Debug)]
pub struct Reservation {
    load: Arc<GpuUnitLoad>,
    lane: GpuLane,
}

impl Reservation {
    /// The tile's lane.
    pub fn lane(&self) -> GpuLane {
        self.lane
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.load.waiting[self.lane.index()].fetch_sub(1, Ordering::AcqRel);
    }
}

/// The CPU unit's figure (#475): `C`, one tile's compress time on one
/// thread, decode left out, helpers not counted.
#[derive(Debug, Default)]
pub struct CpuUnitLoad {
    pub compress: RunningEstimate,
}

/// A GPU unit (#475): its adapter, its worker's two channels and its load.
/// Started by `gpu_channel::start_gpu_unit`.
pub struct GpuUnit {
    /// Its place among the GPUs `gpu.devices` selects, from 0.
    pub index: usize,
    pub adapter: crate::system::GpuAdapter,
    pub channels: GpuEncoderChannels,
    pub load: Arc<GpuUnitLoad>,
}

impl GpuUnit {
    /// The channel of `lane`.
    pub fn channel(&self, lane: GpuLane) -> &GpuEncoderChannel {
        match lane {
            GpuLane::Demand => &self.channels.demand,
            GpuLane::Prefetch => &self.channels.prefetch,
        }
    }

    /// Its health, which both channels share with its worker (#420).
    pub fn health(&self) -> &SharedGpuHealth {
        self.channels.demand.health()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reservation_counts_while_it_lives() {
        let load = Arc::new(GpuUnitLoad::new());
        let demand = load.reserve(GpuLane::Demand);
        let prefetch = load.reserve(GpuLane::Prefetch);
        let second = load.reserve(GpuLane::Demand);
        assert_eq!(load.waiting(GpuLane::Demand), 2);
        assert_eq!(load.waiting(GpuLane::Prefetch), 1);
        assert_eq!(demand.lane(), GpuLane::Demand);
        drop(demand);
        drop(prefetch);
        assert_eq!(load.waiting(GpuLane::Demand), 1);
        assert_eq!(load.waiting(GpuLane::Prefetch), 0);
        drop(second);
        assert_eq!(load.waiting(GpuLane::Demand), 0);
    }

    /// Busy from the first tile in flight to the last one finished, the
    /// period under way included.
    #[test]
    fn the_busy_time_spans_the_tiles_in_flight() {
        let load = GpuUnitLoad::new();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        load.set_in_flight(1, at(0));
        load.set_in_flight(2, at(5));
        load.set_in_flight(1, at(10));
        assert_eq!(load.busy(at(12)), Duration::from_millis(12), "under way");
        load.set_in_flight(0, at(20));
        load.set_in_flight(1, at(50));
        load.set_in_flight(0, at(55));
        assert_eq!(load.busy(at(100)), Duration::from_millis(25));
        assert_eq!(load.in_flight(), 0);
    }

    #[test]
    fn tile_time_is_summed_by_lane_and_readiness_is_set_once() {
        let load = GpuUnitLoad::new();
        load.record_tile(GpuLane::Demand, Duration::from_millis(4));
        load.record_tile(GpuLane::Demand, Duration::from_millis(6));
        load.record_tile(GpuLane::Prefetch, Duration::from_millis(9));
        assert_eq!(load.tile_time(GpuLane::Demand), Duration::from_millis(10));
        assert_eq!(load.tile_time(GpuLane::Prefetch), Duration::from_millis(9));
        assert!(!load.is_ready());
        load.mark_ready();
        assert!(load.is_ready());
    }
}
