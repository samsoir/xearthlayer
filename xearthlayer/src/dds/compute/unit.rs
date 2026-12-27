//! What a compute unit shares with the scheduler (#475): a GPU unit's
//! tiles waiting, in the order they were decided, and in flight, its `L`,
//! `H` and `P`, its busy time; the CPU unit's `C`; and a GPU unit as the
//! scheduler holds it ([`ScheduledGpu`]: health and load). And what a GPU unit
//! shares among its prefetch tiles (#532): its places for the tiles
//! assembled ahead of its worker ([`PREFETCH_ASSEMBLY_AHEAD`]), one of
//! which a prefetch tile's [`Reservation`] holds once the tile has waited
//! its turn. And the stuck rule (#529, [`STUCK_AFTER`], [`is_stuck`],
//! [`ScheduledGpu::fail_if_stuck`]): a GPU whose oldest tile in flight has
//! run too long is failed even while its worker never comes back to say so.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use super::estimate::RunningEstimate;
use super::route::LATENCY_STALE_AFTER;
use crate::dds::gpu_health::SharedGpuHealth;
use crate::dds::lane::GpuLane;

/// How many prefetch tiles one GPU unit may have assembled ahead of its
/// worker (#532): being assembled, or holding an assembled canvas (64 MiB)
/// the worker has not begun, whether it waits for an upload slot, is being
/// written into one, or is written ahead and sent. The others wait before
/// they are assembled ([`Reservation::wait_to_assemble`]), holding their
/// JPEG chunks only. Without the bound every prefetch CPU permit could
/// hold a canvas at the slot claim: 14 of them, 896 MiB, on the flight
/// that showed it.
///
/// Four, counted back from the worker. The tile the worker has in flight
/// holds no place (with it, a unit holds at most five prefetch canvases).
/// Behind it:
///
/// - one tile written ahead, which the worker begins the moment the tile
///   in flight finishes;
/// - one tile assembled, for the upload slot that finish frees;
/// - the tiles being assembled: a prefetch tile has no helpers and takes
///   about 30 ms on one idle core, and the GPUs measured take a tile about
///   every 16 ms (60 a second), so 60 x 0.030 = 1.8 tiles are in assembly
///   at any time: two.
///
/// The 30 ms is an idle core's, and prefetch runs while the simulator
/// loads the CPU. Once a canvas takes about 60 ms to assemble, 60 x 0.060
/// = 3.6 tiles are in assembly: all four places are in use, none is left
/// for a tile waiting ready, and the GPU waits for its canvases.
///
/// On a fast GPU this bound, not the upload slots, is the prefetch lane's
/// ceiling. A tile holds its place for its assembly and its write at the
/// least, about 36 ms on an idle core, and 4 / 0.036 s is 111 tiles a
/// second. That is an upper bound: the place is held until the worker
/// begins the tile, which adds the wait for the one prefetch slot that can
/// be claimed and for the tile in flight, so the ceiling is nearer 90 to
/// 100 tiles a second. Not a setting.
pub(crate) const PREFETCH_ASSEMBLY_AHEAD: usize = 4;

/// How long a GPU unit's oldest tile in flight may run before the unit is
/// stuck (#529): failed for the session, and every caller still waiting
/// for its worker stops waiting.
///
/// The worker's own rule (`gpu_channel::HangRule`) fails a GPU after three
/// tiles in a row miss the 2 s deadline, but it judges a tile only when
/// the processor returns it: a driver call that never returns (a hung
/// fence, a poll that never completes) leaves the GPU healthy, keeps
/// routing tiles to it and holds every caller waiting for it until X-Plane
/// gives up and shows magenta. This rule judges the tile while it runs,
/// from outside the worker.
///
/// Six seconds, three times the 2 s deadline (`TILE_DEADLINE` times
/// `MISSES_BEFORE_FAILED`, asserted where those live), timed from when the
/// tile became the oldest in flight (from its begin, or the finish of the
/// tile ahead of it), as the deadline is.
///
/// This is stricter than the worker's rule, and that is the trade-off.
/// `HangRule` fails a GPU only after three misses in a row, and a tile in
/// time resets the count, so a GPU that stalls once for 6 s and then
/// carries on cost one miss before. Now one tile in flight past 6 s fails
/// the GPU for the session, whether it would have finished or not: from
/// outside the worker a long call that will return cannot be told from
/// one that never will. Chosen because the cost is lopsided. A GPU wrongly
/// failed costs the session's GPU encoding, and every tile is still
/// encoded, on the CPU. A stuck GPU not failed costs magenta tiles and
/// every later tile routed to it. And a single tile 3 times past its
/// deadline is well outside what a working GPU does (a 4096 tile takes
/// tens of milliseconds). The demand tiles waiting behind a late tile do
/// not wait for this: they leave at the deadline
/// (`gpu_channel::HangRule::behind_a_late_tile`).
///
/// It leaves time inside the default 10 s generation timeout for what
/// follows: a demand tile whose caller leaves at 6 s is built again on the
/// CPU from its chunks, about 140 ms on one core, and the rule is applied
/// at least every `gpu_channel::WATCH_EVERY` (250 ms) whether or not tiles
/// arrive. The assertion below checks the default only:
/// `generation.timeout` is a setting, and a user who sets it below about
/// 8 s gets magenta for a tile behind a stuck GPU before the rule frees
/// it, as for any tile slower than their timeout. The FUSE deadline also
/// runs from the request, before the tile's download, so a tile that took
/// long to download has less than the 4 s margin.
pub const STUCK_AFTER: Duration = Duration::from_secs(6);

const _: () = assert!(
    STUCK_AFTER.as_secs() + 2 <= crate::config::DEFAULT_GENERATION_TIMEOUT_SECS,
    "a demand tile freed from a stuck GPU still has time for its CPU build, \
     under the default generation timeout"
);

/// The stuck rule (#529), its one statement: a unit whose oldest tile in
/// flight has run [`STUCK_AFTER`] by `now`, from `oldest_since`
/// ([`GpuUnitLoad::oldest_in_flight_since`]), is stuck. An idle unit never
/// is.
pub fn is_stuck(oldest_since: Option<Instant>, now: Instant) -> bool {
    oldest_since.is_some_and(|since| now.saturating_duration_since(since) >= STUCK_AFTER)
}

/// The clock a unit's worker reads, which its stuck rule is read against:
/// the worker publishes its tiles' times on it.
#[derive(Clone)]
struct UnitClock(Arc<dyn Fn() -> Instant + Send + Sync>);

impl Default for UnitClock {
    fn default() -> Self {
        Self(Arc::new(Instant::now))
    }
}

impl std::fmt::Debug for UnitClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UnitClock")
    }
}

/// When a GPU had tiles in flight: the total of the periods that ended, and
/// the start of the one under way.
#[derive(Debug, Default)]
struct Busy {
    total: Duration,
    since: Option<Instant>,
    /// When the oldest tile in flight became the oldest: begun, or the
    /// tile ahead of it finished (#529). `None` while idle.
    oldest: Option<Instant>,
}

/// The tiles routed to a unit and not yet taken by its worker, in the order
/// they were decided.
#[derive(Debug, Default)]
struct Waiting {
    /// The next reservation's place in that order.
    next: u64,
    /// The places of the reservations alive, by lane.
    by_lane: [BTreeSet<u64>; 2],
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
    pub latency: RunningEstimate,
    /// `H`: the caller's time before the worker has the tile, from its
    /// upload slot granted to its request taken (the write of level 0 and
    /// the hand-off), of demand tiles whose slot was granted as they asked
    /// and whose request reached an idle worker. `L` leaves it out, and a
    /// tile built on the CPU has no such step, so the router adds it to the
    /// GPU's side ([`record_handoff`](Self::record_handoff)). Built as `L`
    /// is, and for the same reason: an `H` too high keeps demand tiles
    /// away, prefetch tiles never sample it, and the one the router sends
    /// to measure a stale `H` brings it down at once.
    pub handoff: RunningEstimate,
    /// `P`: the time between finishes while the worker had more work. It
    /// averages every sample: prefetch tiles keep it sampled.
    pub period: RunningEstimate,
    busy: Mutex<Busy>,
    /// The tiles' process times summed, by lane: the dashboard splits the
    /// busy time by lane with them.
    tile_nanos: [AtomicU64; 2],
    /// The unit's [`PREFETCH_ASSEMBLY_AHEAD`] places, first come first
    /// served. Here, beside the reservations, because a tile keeps its
    /// place exactly as long as its reservation.
    assembly: Arc<Semaphore>,
    /// The worker's clock, which [`set_in_flight`](Self::set_in_flight)'s
    /// times are on and the stuck rule reads (#529).
    clock: UnitClock,
    /// Woken by the unit's watch thread while tiles are in flight (#529):
    /// a caller waiting for the unit looks again at how long it and the
    /// oldest tile have waited.
    watch: Notify,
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
            handoff: RunningEstimate::lowered_at_once_after(LATENCY_STALE_AFTER),
            period: RunningEstimate::new(),
            busy: Mutex::default(),
            tile_nanos: Default::default(),
            assembly: Arc::new(Semaphore::new(PREFETCH_ASSEMBLY_AHEAD)),
            clock: UnitClock::default(),
            watch: Notify::new(),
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

    /// An idle unit whose worker reads `clock` (#529): the stuck rule is
    /// read on it. [`new`](Self::new) is on [`Instant::now`].
    pub fn with_clock(clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self {
            clock: UnitClock(Arc::new(clock)),
            ..Self::default()
        }
    }

    /// The time on the worker's clock.
    pub fn now(&self) -> Instant {
        (self.clock.0)()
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
        waiting.next += 1;
        waiting.by_lane[lane.index()].insert(sequence);
        Reservation {
            load: Arc::clone(self),
            lane,
            sequence,
            assembly: None,
        }
    }

    /// Tests only: prefetch tiles holding one of the unit's
    /// [`PREFETCH_ASSEMBLY_AHEAD`] places: assembled, or being assembled,
    /// and not begun by the worker.
    #[cfg(test)]
    pub fn assembled_ahead(&self) -> usize {
        PREFETCH_ASSEMBLY_AHEAD.saturating_sub(self.assembly.available_permits())
    }

    /// Tiles of `lane` routed to the unit and not yet taken.
    pub fn waiting(&self, lane: GpuLane) -> usize {
        self.waiting_tiles().by_lane[lane.index()].len()
    }

    /// Tiles routed to the unit before the reservation `sequence` and not
    /// yet taken, by lane (`GpuLane::index`): what that tile's check at the
    /// send counts. Its own place and the tiles decided after it are left
    /// out.
    pub fn waiting_before(&self, sequence: u64) -> [usize; 2] {
        let waiting = self.waiting_tiles();
        GpuLane::ALL.map(|lane| waiting.by_lane[lane.index()].range(..sequence).count())
    }

    /// The worker: a demand tile that did not wait for an upload slot took
    /// `took` from its slot granted to its request taken by a worker it
    /// found idle (`gpu_channel::samples_handoff`). A sample of `H`.
    pub fn record_handoff(&self, took: Duration) {
        self.handoff.record(took);
    }

    /// Tiles begun and not finished.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// The worker: `tiles` are in flight from `at`, its clock's time. The
    /// unit is busy while any is. Fewer tiles than before, some still in
    /// flight, is the oldest finished (or handed back): the next one is
    /// the oldest from `at` ([`oldest_in_flight_since`]); more is a tile
    /// begun beside it, which changes nothing.
    ///
    /// [`oldest_in_flight_since`]: Self::oldest_in_flight_since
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
        if tiles == 0 {
            busy.oldest = None;
        } else if before == 0 || tiles < before {
            busy.oldest = Some(at);
        }
    }

    /// The unit's watch thread: wakes every caller waiting on
    /// [`watched`](Self::watched) (#529).
    pub fn wake_watchers(&self) {
        self.watch.notify_waiters();
    }

    /// The next wake-up of the unit's watch thread (#529). Enable it
    /// (`Notified::enable`) before looking at the load, so a wake-up between
    /// the look and the wait is not lost.
    pub fn watched(&self) -> tokio::sync::futures::Notified<'_> {
        self.watch.notified()
    }

    /// When the oldest tile in flight became the oldest, on the worker's
    /// clock: what the stuck rule ([`is_stuck`]) times. `None` while
    /// nothing is in flight.
    pub fn oldest_in_flight_since(&self) -> Option<Instant> {
        self.busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .oldest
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
    sequence: u64,
    /// A prefetch tile's place among the unit's tiles assembled ahead, once
    /// it has waited for it ([`wait_to_assemble`](Self::wait_to_assemble)).
    assembly: Option<OwnedSemaphorePermit>,
}

impl Reservation {
    /// The tile's lane.
    pub fn lane(&self) -> GpuLane {
        self.lane
    }

    /// Its place in the order the unit's reservations were made, both lanes
    /// together: a lower one was decided before it.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// A prefetch tile's turn to be assembled (#532): waits for one of its
    /// unit's `PREFETCH_ASSEMBLY_AHEAD` places, and keeps it for as long
    /// as this reservation lives. So the place is given back when the
    /// worker has the tile in flight, or when the tile goes elsewhere (its
    /// job cancelled, the tile handed to the CPU, its future dropped), and
    /// it is kept by a tile that gave its upload slot to demand, which has
    /// its canvas back and waits to claim again. A demand tile takes no
    /// place and never waits. A wait that is dropped holds nothing.
    pub async fn wait_to_assemble(&mut self) {
        if self.lane != GpuLane::Prefetch || self.assembly.is_some() {
            return;
        }
        // Never closed, so never refused.
        self.assembly = Arc::clone(&self.load.assembly).acquire_owned().await.ok();
    }
}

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

/// A GPU unit as the scheduler knows it (#475): whether it has failed, and
/// its load. Who the unit is (its adapter) and how a tile reaches it (its
/// channels) are the unit registry's, `dds::units::ComputeUnits`, which
/// makes one of these per unit it holds, in the same order.
#[derive(Debug, Clone)]
pub struct ScheduledGpu {
    /// The unit's health, which its channels share with its worker (#420).
    pub health: SharedGpuHealth,
    pub load: Arc<GpuUnitLoad>,
}

impl ScheduledGpu {
    /// Applies the stuck rule (#529) to the GPU now, on its worker's
    /// clock: when its oldest tile in flight has run [`STUCK_AFTER`]
    /// ([`is_stuck`]), the GPU is failed as stuck
    /// (`SharedGpuHealth::fail_stuck`: one WARN, the Processors line red,
    /// nothing routed to it again, and every caller waiting for its worker
    /// leaves). Whether the GPU is stuck, found now or before.
    ///
    /// Called by every decision and check at the send (`Scheduler`), by
    /// the dashboard's snapshot, and every `WATCH_EVERY` by the unit's
    /// watch thread (`gpu_channel`), so a GPU no tile reaches any more is
    /// still found.
    pub fn fail_if_stuck(&self) -> bool {
        if self.health.is_stuck() {
            return true;
        }
        let since = self.load.oldest_in_flight_since();
        let now = self.load.now();
        if !is_stuck(since, now) {
            return false;
        }
        let ran = since.map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        self.health.fail_stuck(format!(
            "GPU stuck: a tile in flight for {} ms, past the {} ms limit",
            ran.as_millis(),
            STUCK_AFTER.as_millis()
        ));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GPU's `L` and `H` take whole a sample that comes
    /// [`LATENCY_STALE_AFTER`] or more after their last one when it is
    /// lower than the average would be, and average a higher one; `P`
    /// averages every sample, however late.
    /// Catches: the lowering rule on the wrong figure, on none, or applied
    /// to a higher sample.
    #[test]
    fn l_and_h_take_a_late_lower_sample_whole() {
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
        assert_eq!(lower.handoff.get(), Some(ms(5)));
        assert_eq!(lower.period.get(), Some(ms(9)));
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

    /// At most [`PREFETCH_ASSEMBLY_AHEAD`] prefetch tiles of a unit hold a
    /// place to be assembled; the next waits until one of them is taken by
    /// the worker or goes elsewhere (its reservation dropped). A demand
    /// tile takes no place and does not wait, and a wait given up holds
    /// nothing. Catches: demand counted or made to wait, a place kept
    /// after its reservation, a second place for one tile.
    #[test]
    fn prefetch_tiles_take_turns_to_be_assembled_and_demand_takes_no_place() {
        use futures::FutureExt;

        let load = Arc::new(GpuUnitLoad::new());
        let mut held = Vec::new();
        for _ in 0..PREFETCH_ASSEMBLY_AHEAD {
            let mut tile = load.reserve(GpuLane::Prefetch);
            assert!(tile.wait_to_assemble().now_or_never().is_some());
            assert!(tile.wait_to_assemble().now_or_never().is_some(), "again");
            held.push(tile);
        }
        assert_eq!(load.assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);

        let mut demand = load.reserve(GpuLane::Demand);
        assert!(demand.wait_to_assemble().now_or_never().is_some());
        assert_eq!(load.assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);

        let mut fifth = load.reserve(GpuLane::Prefetch);
        assert!(fifth.wait_to_assemble().now_or_never().is_none(), "waits");
        assert_eq!(load.assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);

        held.pop();
        assert_eq!(load.assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD - 1);
        assert!(fifth.wait_to_assemble().now_or_never().is_some());
        assert_eq!(load.assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);
        drop((held, fifth, demand));
        assert_eq!(load.assembled_ahead(), 0);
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
    /// the first sample taken as it is, then a running estimate as `L` is.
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

    /// The oldest tile in flight is timed as the worker judges it
    /// (`judged_from`): from when it began, or from the finish of the tile
    /// ahead of it, whichever is later; a tile begun beside it changes
    /// nothing, and an idle unit has none. Catches: the oldest timed from
    /// the newest tile's start, from the first tile of the busy period, or
    /// kept once the unit is idle.
    #[test]
    fn the_oldest_tile_in_flight_is_timed_from_its_start_or_the_last_finish() {
        let load = GpuUnitLoad::new();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert_eq!(load.oldest_in_flight_since(), None, "idle");
        load.set_in_flight(1, at(0));
        assert_eq!(load.oldest_in_flight_since(), Some(at(0)));
        load.set_in_flight(2, at(5));
        assert_eq!(
            load.oldest_in_flight_since(),
            Some(at(0)),
            "a tile beside it"
        );
        load.set_in_flight(2, at(7));
        assert_eq!(load.oldest_in_flight_since(), Some(at(0)), "no change");
        load.set_in_flight(1, at(10));
        assert_eq!(
            load.oldest_in_flight_since(),
            Some(at(10)),
            "the oldest finished"
        );
        load.set_in_flight(0, at(20));
        assert_eq!(load.oldest_in_flight_since(), None, "idle again");
    }

    /// The stuck rule (#529), at its edge: a unit is stuck once its oldest
    /// tile in flight has run [`STUCK_AFTER`], not a moment before, and an
    /// idle unit never is.
    #[test]
    fn a_unit_is_stuck_once_its_oldest_tile_has_run_past_the_threshold() {
        let t0 = Instant::now();
        assert!(!is_stuck(None, t0 + STUCK_AFTER * 10), "idle");
        assert!(!is_stuck(
            Some(t0),
            t0 + STUCK_AFTER - Duration::from_millis(1)
        ));
        assert!(is_stuck(Some(t0), t0 + STUCK_AFTER));
        assert!(
            !is_stuck(Some(t0 + Duration::from_secs(1)), t0),
            "a start ahead of the clock"
        );
    }

    /// A GPU found stuck on its unit's clock is failed with a reason that
    /// says so, wakes its callers (`SharedGpuHealth::stuck`) and stays
    /// stuck; a tile slow but under the threshold, or an idle unit, leaves
    /// it healthy. Catches: the rule read on another clock than the
    /// worker's, or a GPU left healthy.
    #[test]
    fn a_gpu_whose_oldest_tile_ran_past_the_threshold_is_failed_as_stuck() {
        let t0 = Instant::now();
        let offset = Arc::new(AtomicU64::new(0));
        let clock = {
            let offset = Arc::clone(&offset);
            move || t0 + Duration::from_millis(offset.load(Ordering::SeqCst))
        };
        let gpu = ScheduledGpu {
            health: SharedGpuHealth::new(),
            load: Arc::new(GpuUnitLoad::with_clock(clock)),
        };
        assert!(!gpu.fail_if_stuck(), "idle");
        gpu.load.set_in_flight(1, t0);
        offset.store(STUCK_AFTER.as_millis() as u64 - 1, Ordering::SeqCst);
        assert!(!gpu.fail_if_stuck(), "slow, not stuck");
        assert!(!gpu.health.is_failed());

        offset.store(STUCK_AFTER.as_millis() as u64, Ordering::SeqCst);
        assert!(gpu.fail_if_stuck());
        assert!(gpu.health.is_stuck());
        let reason = gpu.health.failure().unwrap_or_default().to_string();
        assert!(reason.contains("stuck"), "{reason}");
        assert!(reason.contains("6000 ms"), "{reason}");
        gpu.load.set_in_flight(0, t0);
        assert!(gpu.fail_if_stuck(), "stuck for the session");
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
