//! The scheduler (#475): decides under one lock, so concurrent decisions
//! see one another's reservations, reserves the tile's place on the GPU it
//! chose, and counts one record per encoded tile. The decision itself is
//! [`route`]; this holds the units' state it reads (the CPU's `C`, and each
//! GPU's health and load, a [`ScheduledGpu`]), and is where the clock is
//! read: a view carries the age of each GPU's `L` and `H`, never a time.
//!
//! It decides and counts, nothing more. Who the GPUs are, what the
//! dashboard calls them and how a tile reaches the one it was routed to
//! are the unit registry's (`dds::units::ComputeUnits`), which holds the
//! scheduler made over its units.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::route::{
    checked_at_the_send, route, still_sooner, GpuView, Outcome, Route, RouteMode, RoutingRecord,
    ScheduleView, Unit,
};
use super::unit::{CpuUnitLoad, Reservation, ScheduledGpu};
use crate::dds::lane::GpuLane;

/// Records of one unit, by lane and outcome.
type Counts = [[AtomicU64; 3]; 2];

/// Which unit encodes each tile, the CPU or a GPU.
pub struct Scheduler {
    mode: RouteMode,
    cpu: CpuUnitLoad,
    /// The GPUs it decides among, in the unit registry's order: GPU `n` is
    /// [`Unit::Gpu`]`(n)`.
    gpus: Vec<ScheduledGpu>,
    /// Index 0 the CPU, `n + 1` GPU `n` ([`Self::place`]).
    counts: Vec<Counts>,
    /// Held by a decision and by a check at the send.
    turn: Mutex<()>,
    /// Read once by each decision and each check at the send: the time the
    /// ages of each GPU's `L` and `H` are read against.
    clock: SchedulerClock,
}

/// The clock a scheduler reads its decisions on: [`Instant::now`] unless a
/// test gives one it moves ([`Scheduler::with_clock`]).
struct SchedulerClock(Box<dyn Fn() -> Instant + Send + Sync>);

impl Default for SchedulerClock {
    fn default() -> Self {
        Self(Box::new(Instant::now))
    }
}

impl Scheduler {
    /// A scheduler over the CPU and `gpus`, in `gpu.devices` order.
    pub fn new(mode: RouteMode, gpus: Vec<ScheduledGpu>) -> Self {
        let counts = (0..=gpus.len()).map(|_| Counts::default()).collect();
        Self {
            mode,
            cpu: CpuUnitLoad::default(),
            gpus,
            counts,
            turn: Mutex::new(()),
            clock: SchedulerClock::default(),
        }
    }

    /// The same scheduler reading `clock` where [`new`](Self::new)'s reads
    /// [`Instant::now`]: once per decision and once per check at the send.
    /// For tests, which move it.
    #[cfg(test)]
    pub(crate) fn with_clock(
        mut self,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        self.clock = SchedulerClock(Box::new(clock));
        self
    }

    /// The time on the scheduler's clock.
    fn now(&self) -> Instant {
        (self.clock.0)()
    }

    pub fn mode(&self) -> RouteMode {
        self.mode
    }

    /// The GPUs it decides among: each one's health and load.
    pub fn gpus(&self) -> &[ScheduledGpu] {
        &self.gpus
    }

    pub fn cpu(&self) -> &CpuUnitLoad {
        &self.cpu
    }

    /// Each GPU as a decision sees it at `now`, the stuck rule applied
    /// first (#529), on the GPU's own clock: a GPU found stuck is failed
    /// before it is read.
    fn views(&self, now: Instant) -> Vec<GpuView> {
        self.gpus
            .iter()
            .map(|gpu| GpuView {
                healthy: !gpu.fail_if_stuck() && !gpu.health.is_failed(),
                ready: gpu.load.is_ready(),
                latency: gpu.load.latency.get(),
                latency_age: gpu.load.latency.age(now),
                handoff: gpu.load.handoff.get(),
                handoff_age: gpu.load.handoff.age(now),
                period: gpu.load.period.get(),
                waiting: GpuLane::ALL.map(|lane| gpu.load.waiting(lane)),
                in_flight: gpu.load.in_flight(),
            })
            .collect()
    }

    /// Reads the units at `now` under the scheduler's lock and gives `read`
    /// the view: a decision or a check at the send, which therefore see one
    /// another.
    fn with_view<R>(&self, now: Instant, read: impl FnOnce(&ScheduleView<'_>) -> R) -> R {
        let _turn = self.lock_turn();
        self.read_view(now, read)
    }

    /// The scheduler's lock: decisions and checks at the send take it.
    fn lock_turn(&self) -> MutexGuard<'_, ()> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the units at `now` and gives `read` the view; the caller holds
    /// the scheduler's lock.
    fn read_view<R>(&self, now: Instant, read: impl FnOnce(&ScheduleView<'_>) -> R) -> R {
        let gpus = self.views(now);
        read(&ScheduleView {
            mode: self.mode,
            cpu: self.cpu.compress.get(),
            gpus: &gpus,
        })
    }

    /// Where a tile of `lane` goes, decided before it is assembled. A GPU's
    /// decision holds the tile's place in that GPU's waiting count until the
    /// worker takes the tile or the tile goes elsewhere.
    pub fn decide(self: &Arc<Self>, lane: GpuLane) -> Decision {
        self.decide_at(lane, self.now())
    }

    /// [`decide`](Self::decide) at `now`, which only the ages of each GPU's
    /// `L` and `H` are read against. The place is reserved inside the lock,
    /// so the places' order is the decisions'.
    fn decide_at(self: &Arc<Self>, lane: GpuLane, now: Instant) -> Decision {
        self.with_view(now, |view| match route(view, lane) {
            Route::Cpu(outcome) => Decision::Cpu(outcome),
            Route::Gpu(gpu) => {
                let reservation = self.gpus[gpu].load.reserve(lane);
                Decision::Gpu(GpuTicket {
                    sequence: reservation.sequence(),
                    reservation: Some(reservation),
                    scheduler: Arc::clone(self),
                    gpu,
                    lane,
                })
            }
        })
    }

    /// A unit's place in the records: 0 the CPU, `n + 1` GPU `n`.
    fn place(unit: Unit) -> usize {
        match unit {
            Unit::Cpu => 0,
            Unit::Gpu(gpu) => gpu + 1,
        }
    }

    /// The count of the tiles of `lane` routed to the unit at `place` that
    /// came to `outcome`; `None` for a unit the scheduler does not have.
    fn count(&self, place: usize, lane: GpuLane, outcome: Outcome) -> Option<&AtomicU64> {
        self.counts
            .get(place)
            .map(|counts| &counts[lane.index()][outcome.index()])
    }

    /// How many tiles that count holds; none for a unit it does not have.
    fn counted(&self, place: usize, lane: GpuLane, outcome: Outcome) -> u64 {
        self.count(place, lane, outcome)
            .map_or(0, |count| count.load(Ordering::Relaxed))
    }

    /// One encoded tile's record. For a tile sent to a GPU the outcome is
    /// that of its end on that GPU's channel (`gpu_channel`'s
    /// `TileEnd::outcome`), which has counted the same end in the lane's
    /// `GPU encode sample`.
    pub fn record(&self, record: RoutingRecord) {
        if let Some(count) = self.count(Self::place(record.unit), record.lane, record.outcome) {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A tile built on the CPU took `took` to compress, one thread's time
    /// (helpers' work summed in): a sample of `C`.
    pub fn record_cpu_compress(&self, took: Duration) {
        self.cpu.compress.record(took);
    }

    /// Tests only: records of tiles of `lane` routed to `unit` that came to
    /// `outcome`. The dashboard reads [`encoded`](Self::encoded).
    #[cfg(test)]
    pub(crate) fn records(&self, unit: Unit, lane: GpuLane, outcome: Outcome) -> u64 {
        self.counted(Self::place(unit), lane, outcome)
    }

    /// Tiles of `lane` encoded on `unit`: a GPU's own, or, for the CPU,
    /// every tile that ended on the CPU whatever unit was chosen.
    pub fn encoded(&self, unit: Unit, lane: GpuLane) -> u64 {
        match unit {
            Unit::Gpu(_) => self.counted(Self::place(unit), lane, Outcome::Gpu),
            Unit::Cpu => (0..self.counts.len())
                .map(|place| {
                    self.counted(place, lane, Outcome::CpuSooner)
                        + self.counted(place, lane, Outcome::CpuFallback)
                })
                .sum(),
        }
    }
}

/// A routing decision.
#[derive(Debug)]
pub enum Decision {
    /// Build on the CPU, for this reason.
    Cpu(Outcome),
    /// Send to a GPU.
    Gpu(GpuTicket),
}

/// A tile routed to a GPU: which one, and its place there. The way to that
/// GPU's channel is the unit registry's (`dds::units::ComputeUnits::channel`).
pub struct GpuTicket {
    scheduler: Arc<Scheduler>,
    gpu: usize,
    lane: GpuLane,
    reservation: Option<Reservation>,
    /// The reservation's place in the order the GPU's tiles were decided,
    /// kept here for the check at the send whoever holds the reservation.
    sequence: u64,
}

impl std::fmt::Debug for GpuTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuTicket")
            .field("gpu", &self.gpu)
            .field("lane", &self.lane)
            .finish()
    }
}

impl GpuTicket {
    /// The GPU unit, from 0.
    pub fn gpu(&self) -> usize {
        self.gpu
    }

    pub fn lane(&self) -> GpuLane {
        self.lane
    }

    /// The scheduler that decided it.
    pub fn scheduler(&self) -> &Arc<Scheduler> {
        &self.scheduler
    }

    /// At the send: whether the GPU still finishes first ([`still_sooner`]),
    /// counting the tiles decided before this one and still waiting, and the
    /// tiles in flight. Tiles decided after it are not ahead of it.
    pub fn still_sooner(&self) -> bool {
        self.still_sooner_at(self.scheduler.now())
    }

    /// [`still_sooner`](Self::still_sooner) at `now`, which only the ages
    /// of the GPU's `L` and `H` are read against.
    fn still_sooner_at(&self, now: Instant) -> bool {
        // Only an `auto` demand tile is judged; the count of the tiles
        // before it is a walk under the scheduler's lock, so it is not made
        // for an answer that does not read it.
        if !checked_at_the_send(self.scheduler.mode, self.lane) {
            return true;
        }
        let _turn = self.scheduler.lock_turn();
        // The tiles waiting before this one first, then the view's tiles in
        // flight: the worker raises `in_flight` before it drops a tile's
        // reservation, so a tile it takes between the two reads is counted
        // in both, one too many ahead, and never in neither. Read the other
        // way round it would be missed, and the check would be too kind to
        // the GPU.
        let before = self.scheduler.gpus[self.gpu]
            .load
            .waiting_before(self.sequence);
        self.scheduler
            .read_view(now, |view| still_sooner(view, self.lane, self.gpu, before))
    }

    /// The tile's place, for the request to carry to the worker.
    pub fn take_reservation(&mut self) -> Option<Reservation> {
        self.reservation.take()
    }

    /// The tile's place while the ticket still has it, for the wait that
    /// comes before the tile is assembled (#532): a prefetch tile's turn,
    /// which the place then keeps (`Reservation::wait_to_assemble`, awaited
    /// through the GPU's channel by `ComputeUnits::wait_to_assemble`).
    pub fn reservation_mut(&mut self) -> Option<&mut Reservation> {
        self.reservation.as_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ComputeSnapshot, GpuUnitLoad, GpuUnitState};
    use super::*;
    use crate::dds::gpu_health::SharedGpuHealth;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A ready, healthy GPU with `L` and `P`, both sampled at `t0`.
    fn unit(t0: Instant, latency: u64, period: u64) -> ScheduledGpu {
        let unit = ScheduledGpu {
            health: SharedGpuHealth::new(),
            load: Arc::new(GpuUnitLoad::new()),
        };
        unit.load.latency.record_at(ms(latency), t0);
        unit.load.period.record_at(ms(period), t0);
        unit.load.mark_ready();
        unit
    }

    /// `auto` over `units` beside a CPU whose `C` is `cpu`, sampled at
    /// `t0`.
    fn auto(t0: Instant, units: Vec<ScheduledGpu>, cpu: u64) -> Arc<Scheduler> {
        let scheduler = Scheduler::new(RouteMode::Auto, units);
        scheduler.cpu().compress.record_at(ms(cpu), t0);
        Arc::new(scheduler)
    }

    /// Each decision's reservation counts in the next: L = P = 10 ms against
    /// a 35 ms CPU takes three demand tiles (10, 20, 30 ms), not a fourth.
    /// Catches: a decision that does not reserve.
    #[test]
    fn decisions_reserve_their_place_and_see_the_ones_before() {
        let t0 = Instant::now();
        let gpu = unit(t0, 10, 10);
        let scheduler = auto(t0, vec![gpu], 35);
        let tickets: Vec<GpuTicket> = (0..3)
            .map(|_| match scheduler.decide_at(GpuLane::Demand, t0) {
                Decision::Gpu(ticket) => ticket,
                other => panic!("expected the GPU, got {other:?}"),
            })
            .collect();
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, t0),
            Decision::Cpu(Outcome::CpuSooner)
        ));
        assert_eq!(scheduler.gpus()[0].load.waiting(GpuLane::Demand), 3);
        drop(tickets);
        assert_eq!(scheduler.gpus()[0].load.waiting(GpuLane::Demand), 0);
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, t0),
            Decision::Gpu(_)
        ));
    }

    /// Eight threads deciding at once still give the GPU three tiles: each
    /// decision sees the reservations made before it.
    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn concurrent_decisions_see_one_another() {
        let t0 = Instant::now();
        let gpu = unit(t0, 10, 10);
        let scheduler = auto(t0, vec![gpu], 35);
        let start = std::sync::Barrier::new(8);
        let decisions: Vec<Decision> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        scheduler.decide_at(GpuLane::Demand, t0)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let on_gpu = decisions
            .iter()
            .filter(|d| matches!(d, Decision::Gpu(_)))
            .count();
        assert_eq!(on_gpu, 3);
    }

    /// A3: the scheduler reads each GPU's `H` into the decision. 17 ms in
    /// the worker beats a 22 ms CPU until the callers' 7 ms from slot to
    /// worker is known.
    /// Catches: `H` recorded and never read.
    #[test]
    fn the_recorded_hand_off_reaches_the_decision() {
        let t0 = Instant::now();
        let gpu = unit(t0, 17, 17);
        let scheduler = auto(t0, vec![gpu], 22);
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, t0),
            Decision::Gpu(_)
        ));
        scheduler.gpus()[0].load.handoff.record_at(ms(7), t0);
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, t0),
            Decision::Cpu(Outcome::CpuSooner)
        ));
        assert!(
            matches!(scheduler.decide_at(GpuLane::Prefetch, t0), Decision::Gpu(_)),
            "prefetch is the GPU's whatever the figures"
        );
    }

    /// A 1 s outlier takes a 10 ms `L` to 208 ms, above a 33 ms `C`, so
    /// demand stays off the GPU. Thirty seconds on, one demand tile samples
    /// it, and that one sample, lower than the average, is taken whole: the
    /// next demand tile goes to the GPU again.
    /// Catches: the late sample averaged in, which keeps `L` above `C` for
    /// about ten more samples, 30 s apart.
    #[test]
    fn one_late_sample_brings_demand_back_after_an_outlier() {
        let t0 = Instant::now();
        let gpu = unit(t0, 10, 10);
        let scheduler = auto(t0, vec![gpu], 33);
        let sampled = t0;
        let latency = &scheduler.gpus()[0].load.latency;
        latency.record_at(ms(1000), sampled);
        assert_eq!(latency.get(), Some(ms(208)));
        let after = |secs: u64| sampled + Duration::from_secs(secs);
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, after(29)),
            Decision::Cpu(Outcome::CpuSooner)
        ));
        let Decision::Gpu(ticket) = scheduler.decide_at(GpuLane::Demand, after(30)) else {
            panic!("L is stale and nothing is ahead");
        };
        latency.record_at(ms(10), after(31));
        drop(ticket);
        assert_eq!(latency.get(), Some(ms(10)));
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, after(32)),
            Decision::Gpu(_)
        ));
    }

    /// The flight's lock-out: `C` 33 ms, `L` 17 ms, `H` 6 ms. One demand
    /// tile's request taken 300 ms after its grant takes `H` to 64.8 ms,
    /// and 17 + 64.8 keeps demand on the CPU, so nothing samples `H`
    /// again; prefetch tiles keep `L` fresh. Thirty seconds after `H`'s
    /// last sample one demand tile goes to the GPU, its 6 ms hand-off is
    /// taken whole, and demand comes back.
    /// Catches: `H` averaged however late, or its age not reaching the
    /// decision.
    #[test]
    fn a_stale_hand_off_is_sampled_and_demand_comes_back() {
        let t0 = Instant::now();
        let gpu = unit(t0, 17, 17);
        let scheduler = auto(t0, vec![gpu], 33);
        let load = &scheduler.gpus()[0].load;
        let sampled = t0;
        let after = |secs: u64| sampled + Duration::from_secs(secs);
        load.handoff.record_at(ms(6), sampled);
        load.handoff.record_at(ms(300), sampled);
        assert_eq!(load.handoff.get(), Some(Duration::from_micros(64_800)));
        for secs in [10, 20, 29] {
            load.latency.record_at(ms(17), after(secs));
            assert!(
                matches!(
                    scheduler.decide_at(GpuLane::Demand, after(secs)),
                    Decision::Cpu(Outcome::CpuSooner)
                ),
                "at {secs} s"
            );
            assert!(
                matches!(
                    scheduler.decide_at(GpuLane::Prefetch, after(secs)),
                    Decision::Gpu(_)
                ),
                "prefetch flows to the GPU"
            );
        }
        load.latency.record_at(ms(17), after(30));
        let Decision::Gpu(ticket) = scheduler.decide_at(GpuLane::Demand, after(30)) else {
            panic!("H is stale and nothing is ahead");
        };
        assert!(
            matches!(
                scheduler.decide_at(GpuLane::Demand, after(30)),
                Decision::Cpu(Outcome::CpuSooner)
            ),
            "one tile samples it, the next sees that tile ahead"
        );
        assert!(ticket.still_sooner_at(after(31)), "kept at the send");
        load.handoff.record_at(ms(6), after(31));
        drop(ticket);
        assert_eq!(load.handoff.get(), Some(ms(6)));
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, after(32)),
            Decision::Gpu(_)
        ));
    }

    /// A4: an `L` above `C` keeps demand off the GPU, so nothing samples it.
    /// Thirty seconds after its last sample one demand tile goes there, one
    /// at a time, stays there at the send, and the sample it brings is
    /// believed for the next thirty.
    /// Catches: the age of `L` not reaching the decision or the send.
    #[test]
    fn a_stale_latency_is_sampled_by_one_demand_tile() {
        let t0 = Instant::now();
        let gpu = unit(t0, 50, 50);
        let scheduler = auto(t0, vec![gpu], 40);
        let sampled = t0;
        scheduler.gpus()[0].load.latency.record_at(ms(50), sampled);
        let after = |secs: u64| sampled + Duration::from_secs(secs);
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, after(29)),
            Decision::Cpu(Outcome::CpuSooner)
        ));
        let Decision::Gpu(ticket) = scheduler.decide_at(GpuLane::Demand, after(30)) else {
            panic!("L is stale and nothing is ahead");
        };
        assert!(
            matches!(
                scheduler.decide_at(GpuLane::Demand, after(30)),
                Decision::Cpu(Outcome::CpuSooner)
            ),
            "one tile samples it, the next sees that tile ahead"
        );
        assert!(ticket.still_sooner_at(after(31)));
        scheduler.gpus()[0]
            .load
            .latency
            .record_at(ms(50), after(31));
        assert!(
            !ticket.still_sooner_at(after(31)),
            "sampled meanwhile, and still not sooner than the CPU"
        );
        drop(ticket);
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, after(60)),
            Decision::Cpu(Outcome::CpuSooner)
        ));
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, after(61)),
            Decision::Gpu(_)
        ));
    }

    /// A decision and a check at the send each read the scheduler's clock
    /// once, and judge the ages of `L` and `H` against what it reads: an
    /// `L` of 50 ms against a 40 ms CPU keeps demand off the GPU until the
    /// clock reads 30 s past its sample; then one demand tile goes there to
    /// sample it, and is kept there at the send.
    /// Catches: `Instant::now()` read instead of the clock (no read, and
    /// the stale `L` never seen), or the clock read twice per decision.
    #[test]
    fn each_decision_reads_the_schedulers_clock_once() {
        let t0 = Instant::now();
        let (reads, offset) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let clock = {
            let (reads, offset) = (Arc::clone(&reads), Arc::clone(&offset));
            move || {
                reads.fetch_add(1, Ordering::SeqCst);
                t0 + Duration::from_secs(offset.load(Ordering::SeqCst))
            }
        };
        let scheduler = Scheduler::new(RouteMode::Auto, vec![unit(t0, 50, 50)]).with_clock(clock);
        scheduler.cpu().compress.record_at(ms(40), t0);
        let scheduler = Arc::new(scheduler);

        assert!(matches!(
            scheduler.decide(GpuLane::Demand),
            Decision::Cpu(Outcome::CpuSooner)
        ));
        assert_eq!(reads.load(Ordering::SeqCst), 1, "one read per decision");

        offset.store(30, Ordering::SeqCst);
        let Decision::Gpu(ticket) = scheduler.decide(GpuLane::Demand) else {
            panic!("L is 30 s old on the scheduler's clock and nothing is ahead");
        };
        assert_eq!(reads.load(Ordering::SeqCst), 2);

        offset.store(31, Ordering::SeqCst);
        assert!(
            ticket.still_sooner(),
            "L still stale on the clock at the send"
        );
        assert_eq!(
            reads.load(Ordering::SeqCst),
            3,
            "one read per check at the send"
        );
    }

    #[test]
    fn a_failed_gpu_leaves_the_schedule() {
        let t0 = Instant::now();
        let first = unit(t0, 10, 10);
        let second = unit(t0, 10, 10);
        first.health.fail("test: device lost");
        let scheduler = auto(t0, vec![first, second], 35);
        match scheduler.decide_at(GpuLane::Demand, t0) {
            Decision::Gpu(ticket) => assert_eq!(ticket.gpu(), 1),
            other => panic!("expected GPU 1, got {other:?}"),
        }
    }

    /// A decision applies the stuck rule (#529): a GPU whose one tile in
    /// flight has run past `STUCK_AFTER` on its worker's clock is failed as
    /// stuck by the next decision, which goes to the CPU, as a failed GPU's
    /// does; under the threshold the GPU still takes the tile, even under
    /// `gpu`, which sends every tile to a GPU while one is healthy.
    /// Catches: a decision that does not apply the rule, or a stuck GPU
    /// still chosen.
    #[test]
    fn a_decision_fails_a_stuck_gpu_and_goes_to_the_cpu() {
        use crate::dds::compute::STUCK_AFTER;
        let t0 = Instant::now();
        let offset = Arc::new(AtomicU64::new(0));
        let gpu = ScheduledGpu {
            health: SharedGpuHealth::new(),
            load: Arc::new(GpuUnitLoad::with_clock({
                let offset = Arc::clone(&offset);
                move || t0 + Duration::from_millis(offset.load(Ordering::SeqCst))
            })),
        };
        gpu.load.mark_ready();
        gpu.load.latency.record_at(ms(10), t0);
        let scheduler = Arc::new(Scheduler::new(RouteMode::Forced, vec![gpu]));
        scheduler.gpus()[0].load.set_in_flight(1, t0);
        offset.store(STUCK_AFTER.as_millis() as u64 - 1, Ordering::SeqCst);
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, t0),
            Decision::Gpu(_)
        ));

        offset.store(STUCK_AFTER.as_millis() as u64, Ordering::SeqCst);
        assert!(matches!(
            scheduler.decide_at(GpuLane::Demand, t0),
            Decision::Cpu(Outcome::CpuFallback)
        ));
        let health = &scheduler.gpus()[0].health;
        assert!(health.is_stuck());
        assert!(health.failure().is_some_and(|r| r.contains("stuck")));
    }

    /// The check at the send reads the units as they are then, and counts
    /// what the tile waits behind: the tiles decided before it and still
    /// waiting, and the tiles in flight.
    #[test]
    fn the_check_at_the_send_reads_the_units_again() {
        let t0 = Instant::now();
        let gpu = unit(t0, 10, 10);
        let scheduler = auto(t0, vec![gpu], 25);
        let earlier = scheduler.gpus()[0].load.reserve(GpuLane::Demand);
        let Decision::Gpu(ticket) = scheduler.decide_at(GpuLane::Demand, t0) else {
            panic!("10 + 10 x 1 beats 25");
        };
        assert!(ticket.still_sooner_at(t0));
        scheduler.gpus()[0].load.set_in_flight(1, t0);
        assert!(
            !ticket.still_sooner_at(t0),
            "one waiting before it and one in flight: 10 + 10 x 2 is past 25"
        );
        drop(earlier);
        assert!(ticket.still_sooner_at(t0), "the tile before it has gone");
    }

    /// B7: tiles decided after this one are not ahead of it. Each of them
    /// counted this tile when it was decided; counted back against it, the
    /// first tile of a burst would be judged against the whole burst, and
    /// anything that moved between its decision and its send (a prefetch
    /// tile begun meanwhile, a figure sampled higher) would turn it to the
    /// CPU for tiles queued behind it.
    /// Catches: the check at the send leaving out only the tile's own place.
    #[test]
    fn tiles_decided_later_do_not_turn_a_routed_tile_back_at_the_send() {
        let t0 = Instant::now();
        let gpu = unit(t0, 10, 10);
        let scheduler = auto(t0, vec![gpu], 25);
        let Decision::Gpu(ticket) = scheduler.decide_at(GpuLane::Demand, t0) else {
            panic!("the GPU is sooner");
        };
        let later: Vec<_> = (0..3)
            .map(|_| scheduler.gpus()[0].load.reserve(GpuLane::Demand))
            .collect();
        assert!(
            ticket.still_sooner_at(t0),
            "three tiles routed after it wait behind it, not ahead"
        );
        assert_eq!(scheduler.gpus()[0].load.waiting(GpuLane::Demand), 4);
        drop(later);
        assert!(ticket.still_sooner_at(t0));
    }

    /// Records count by unit, lane and outcome; the CPU's tiles are every
    /// tile that ended on it.
    #[test]
    fn records_count_the_tiles_each_unit_encoded() {
        let t0 = Instant::now();
        let gpu = unit(t0, 10, 10);
        let scheduler = auto(t0, vec![gpu], 35);
        let record = |unit, lane, outcome| {
            scheduler.record(RoutingRecord {
                unit,
                lane,
                outcome,
            })
        };
        record(Unit::Gpu(0), GpuLane::Demand, Outcome::Gpu);
        record(Unit::Gpu(0), GpuLane::Demand, Outcome::Gpu);
        record(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuSooner);
        record(Unit::Gpu(0), GpuLane::Prefetch, Outcome::CpuFallback);
        record(Unit::Cpu, GpuLane::Demand, Outcome::CpuSooner);
        assert_eq!(scheduler.encoded(Unit::Gpu(0), GpuLane::Demand), 2);
        assert_eq!(scheduler.encoded(Unit::Cpu, GpuLane::Demand), 2);
        assert_eq!(scheduler.encoded(Unit::Cpu, GpuLane::Prefetch), 1);
        assert_eq!(
            scheduler.records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuSooner),
            1
        );
        assert_eq!(
            scheduler.records(Unit::Cpu, GpuLane::Demand, Outcome::CpuFallback),
            0
        );
    }

    #[test]
    fn the_snapshot_shows_each_units_state() {
        let t0 = Instant::now();
        let ready = unit(t0, 10, 12);
        let starting = unit(t0, 10, 10);
        let failed = unit(t0, 10, 10);
        let starting = ScheduledGpu {
            load: Arc::new(GpuUnitLoad::new()),
            ..starting
        };
        failed.health.fail("GPU device lost: test");
        let scheduler = auto(t0, vec![ready, starting, failed], 30);
        let _waiting = scheduler.gpus()[0].load.reserve(GpuLane::Prefetch);
        scheduler.record(RoutingRecord {
            unit: Unit::Gpu(0),
            lane: GpuLane::Prefetch,
            outcome: Outcome::Gpu,
        });
        let names = ["Test GPU 0", "Test GPU 1", "Test GPU 2"].map(String::from);
        let snapshot = ComputeSnapshot::of(&scheduler, &names, t0);
        assert_eq!(snapshot.cpu.compress, Some(ms(30)));
        let states: Vec<_> = snapshot.gpus.iter().map(|g| g.state.clone()).collect();
        assert_eq!(
            states,
            vec![
                GpuUnitState::Ready,
                GpuUnitState::Starting,
                GpuUnitState::Failed("GPU device lost: test".to_string())
            ]
        );
        assert_eq!(snapshot.gpus[0].name, "Test GPU 0");
        assert_eq!(snapshot.gpus[0].encoded, [0, 1]);
        assert_eq!(snapshot.gpus[0].waiting, 1);
        assert_eq!(snapshot.gpus[0].period, Some(ms(12)));
        assert_eq!(snapshot.failed_gpus(), 1);
    }

    #[test]
    fn with_no_gpu_every_tile_is_the_cpus() {
        let t0 = Instant::now();
        // As `ComputeUnits::cpu_only` makes it.
        let scheduler = Arc::new(Scheduler::new(RouteMode::Auto, Vec::new()));
        for lane in GpuLane::ALL {
            assert!(matches!(
                scheduler.decide_at(lane, t0),
                Decision::Cpu(Outcome::CpuSooner)
            ));
        }
        assert!(ComputeSnapshot::of(&scheduler, &[], t0).gpus.is_empty());
    }
}
