//! What a compute unit shares with the scheduler (#475): a GPU unit's
//! tiles waiting, in the order they were decided, and in flight, its `L`,
//! `H` and `P`, its busy time; the CPU unit's `C`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::estimate::RunningEstimate;
use super::route::LATENCY_STALE_AFTER;
use crate::dds::gpu_channel::{GpuEncoderChannel, GpuEncoderChannels, GpuLane};
use crate::dds::gpu_health::SharedGpuHealth;

/// When a GPU had tiles in flight: the total of the periods that ended, and
/// the start of the one under way.
#[derive(Debug, Default)]
struct Busy {
    total: Duration,
    since: Option<Instant>,
}

/// The tiles routed to a unit and not yet taken by its worker, in the order
/// they were decided.
#[derive(Debug, Default)]
struct Waiting {
    /// The next reservation's place in that order. 32 bits keep a
    /// [`Reservation`] at two words inside every request to the worker (the
    /// assertion after `Reservation` says why), and are 497 days of tiles
    /// at 100 a second; were it ever to wrap, the check at the send would
    /// misjudge what is ahead of a few tiles, an estimate either way.
    next: u32,
    /// The places of the reservations alive, by lane.
    by_lane: [BTreeSet<u32>; 2],
}

/// A GPU unit's load, written by its worker and its callers, read by the
/// scheduler and the dashboard (#475).
#[derive(Debug)]
pub struct GpuUnitLoad {
    /// Tiles routed to the unit and not yet taken by its worker.
    waiting: Mutex<Waiting>,
    /// Tiles the worker has begun and not finished.
    in_flight: AtomicUsize,
    /// Whether its start trial is done: until then it is "starting".
    ready: AtomicBool,
    /// `L`: the process time of tiles begun with no other in flight. The
    /// worker's time only. A sample that comes [`LATENCY_STALE_AFTER`] or
    /// more after the last one makes it the lower of that sample and the
    /// average ([`RunningEstimate::lowered_at_once_after`]): an `L` too high
    /// keeps demand tiles away, and the one the router sends to measure a
    /// stale `L` brings it down at once; a higher late sample is averaged.
    /// `H` and `P` average every sample.
    pub latency: RunningEstimate,
    /// `H`: the caller's time before the worker has the tile, from its
    /// upload slot granted to its request taken (the write of level 0 and
    /// the hand-off), of tiles that did not wait for a slot. `L` leaves it
    /// out, and a tile built on the CPU has no such step, so the router
    /// adds it to the GPU's side ([`record_handoff`](Self::record_handoff)).
    pub handoff: RunningEstimate,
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

impl Default for GpuUnitLoad {
    fn default() -> Self {
        Self {
            waiting: Mutex::default(),
            in_flight: AtomicUsize::default(),
            ready: AtomicBool::default(),
            latency: RunningEstimate::lowered_at_once_after(LATENCY_STALE_AFTER),
            handoff: RunningEstimate::new(),
            period: RunningEstimate::new(),
            busy: Mutex::default(),
            tile_nanos: Default::default(),
            #[cfg(test)]
            idles: AtomicUsize::default(),
        }
    }
}

impl GpuUnitLoad {
    /// An idle unit, starting, with no figures.
    pub fn new() -> Self {
        Self::default()
    }

    fn waiting_tiles(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one tile of `lane` routed to the unit, until the returned
    /// reservation drops: when the worker takes the tile, or when the tile
    /// goes elsewhere. Reservations are in the order they are made
    /// ([`Reservation::sequence`]), which is the order of the decisions:
    /// the scheduler reserves under its lock.
    pub fn reserve(self: &Arc<Self>, lane: GpuLane) -> Reservation {
        let mut waiting = self.waiting_tiles();
        let sequence = waiting.next;
        waiting.next = waiting.next.wrapping_add(1);
        waiting.by_lane[lane.index()].insert(sequence);
        Reservation {
            load: Arc::clone(self),
            lane,
            sequence,
        }
    }

    /// Tiles of `lane` routed to the unit and not yet taken.
    pub fn waiting(&self, lane: GpuLane) -> usize {
        self.waiting_tiles().by_lane[lane.index()].len()
    }

    /// Tiles routed to the unit before the reservation `sequence` and not
    /// yet taken, by lane (`GpuLane::index`): what that tile's check at the
    /// send counts. Its own place and the tiles decided after it are left
    /// out.
    pub fn waiting_before(&self, sequence: u32) -> [usize; 2] {
        let waiting = self.waiting_tiles();
        GpuLane::ALL.map(|lane| waiting.by_lane[lane.index()].range(..sequence).count())
    }

    /// A caller: a tile that did not wait for an upload slot took `took`
    /// from its slot granted to its request taken by the worker. A sample of
    /// `H`.
    pub fn record_handoff(&self, took: Duration) {
        self.handoff.record(took);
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
    sequence: u32,
}

impl Reservation {
    /// The tile's lane.
    pub fn lane(&self) -> GpuLane {
        self.lane
    }

    /// Its place in the order the unit's reservations were made, both lanes
    /// together: a lower one was decided before it.
    pub fn sequence(&self) -> u32 {
        self.sequence
    }
}

/// A reservation rides in every request to the worker, and the request
/// rides in two enums of `gpu_channel.rs` (`Taken` and `Woken`). A `u64`
/// sequence makes it three words, which takes the request past clippy's
/// `large_enum_variant` threshold in both; hence the `u32`, kept two words
/// here.
const _: () = assert!(std::mem::size_of::<Reservation>() <= 2 * std::mem::size_of::<usize>());

impl Drop for Reservation {
    fn drop(&mut self) {
        self.load.waiting_tiles().by_lane[self.lane.index()].remove(&self.sequence);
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

    /// A GPU's `L` takes whole a sample that comes [`LATENCY_STALE_AFTER`]
    /// or more after its last one when it is lower than the average would
    /// be, and averages a higher one; `P` and `H` average every sample,
    /// however late.
    /// Catches: the lowering rule on the wrong figure, on none, or applied
    /// to a higher sample.
    #[test]
    fn only_l_takes_a_late_lower_sample_whole() {
        let t0 = Instant::now();
        let late = t0 + LATENCY_STALE_AFTER;
        let ms = Duration::from_millis;
        let lower = GpuUnitLoad::new();
        let higher = GpuUnitLoad::new();
        for (load, sample) in [(&lower, ms(5)), (&higher, ms(20))] {
            for estimate in [&load.latency, &load.period, &load.handoff] {
                estimate.record_at(ms(10), t0);
                estimate.record_at(sample, late);
            }
        }
        assert_eq!(lower.latency.get(), Some(ms(5)));
        assert_eq!(lower.period.get(), Some(ms(9)));
        assert_eq!(lower.handoff.get(), Some(ms(9)));
        for estimate in [&higher.latency, &higher.period, &higher.handoff] {
            assert_eq!(estimate.get(), Some(ms(12)));
        }
    }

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

    /// A tile waits behind the tiles decided before it, not behind those
    /// decided after it or itself (B7), and a tile taken or gone is behind
    /// nobody.
    #[test]
    fn a_reservation_is_behind_only_those_made_before_it() {
        let load = Arc::new(GpuUnitLoad::new());
        let first = load.reserve(GpuLane::Demand);
        let second = load.reserve(GpuLane::Prefetch);
        let third = load.reserve(GpuLane::Demand);
        let fourth = load.reserve(GpuLane::Demand);
        assert!(first.sequence() < second.sequence());
        assert!(second.sequence() < third.sequence());
        assert_eq!(load.waiting_before(first.sequence()), [0, 0]);
        assert_eq!(load.waiting_before(third.sequence()), [1, 1]);
        assert_eq!(load.waiting_before(fourth.sequence()), [2, 1]);
        drop(first);
        assert_eq!(
            load.waiting_before(fourth.sequence()),
            [1, 1],
            "taken by the worker, or gone elsewhere"
        );
        let fifth = load.reserve(GpuLane::Prefetch);
        assert_eq!(
            load.waiting_before(third.sequence()),
            [0, 1],
            "a later tile is not ahead of it"
        );
        assert_eq!(load.waiting_before(fifth.sequence()), [2, 1]);
        drop((second, third, fourth, fifth));
        assert_eq!(load.waiting(GpuLane::Demand), 0);
        assert_eq!(load.waiting(GpuLane::Prefetch), 0);
    }

    /// `H` is the callers' figure: nothing until a tile was handed off,
    /// then a running estimate as `L` is.
    #[test]
    fn the_hand_off_time_is_a_running_estimate() {
        let load = GpuUnitLoad::new();
        assert_eq!(load.handoff.get(), None);
        load.record_handoff(Duration::from_millis(5));
        assert_eq!(load.handoff.get(), Some(Duration::from_millis(5)));
        load.record_handoff(Duration::from_millis(10));
        assert_eq!(load.handoff.get(), Some(Duration::from_millis(6)));
        assert_eq!(load.latency.get(), None, "L is the worker's own");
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
