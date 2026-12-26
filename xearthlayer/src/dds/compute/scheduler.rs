//! The scheduler (#475): decides under one lock, so concurrent decisions
//! see one another's reservations, reserves the tile's place on the GPU it
//! chose, and counts one record per encoded tile. The decision itself is
//! [`route`]; this holds the units' state it reads, and is where the clock
//! is read: a view carries the age of each GPU's `L` and `H`, never a time.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::route::{
    checked_at_the_send, route, still_sooner, GpuView, Outcome, Route, RouteMode, RoutingRecord,
    ScheduleView, Unit,
};
use super::snapshot::{ComputeSnapshot, CpuUnitSnapshot, GpuUnitSnapshot, GpuUnitState};
use super::unit::{CpuUnitLoad, GpuUnit, Reservation};
use crate::dds::gpu_channel::{AssemblyTurn, GpuEncoderChannel, GpuLane};
use crate::dds::DdsError;
use tokio_util::sync::CancellationToken;

/// Records of one unit, by lane and outcome.
type Counts = [[AtomicU64; 3]; 2];

/// Which unit encodes each tile, the CPU or a GPU.
pub struct Scheduler {
    mode: RouteMode,
    cpu: CpuUnitLoad,
    gpus: Vec<GpuUnit>,
    /// The Processors pane's name of each GPU, made once (final review).
    names: Vec<String>,
    /// Index 0 the CPU, `n + 1` GPU `n`.
    counts: Vec<Counts>,
    /// Held by a decision and by a check at the send.
    turn: Mutex<()>,
}

impl Scheduler {
    /// A scheduler over the CPU and `gpus`, in `gpu.devices` order, their
    /// names told apart among themselves.
    pub fn new(mode: RouteMode, gpus: Vec<GpuUnit>) -> Self {
        Self::with_adapters(mode, gpus, &[])
    }

    /// [`new`](Self::new), the GPUs' names on the Processors pane told apart
    /// from every real adapter of `machine` too (Ruling 43): a unit whose
    /// twin is X-Plane's GPU shows its address, as the startup line names
    /// it.
    pub fn with_adapters(
        mode: RouteMode,
        gpus: Vec<GpuUnit>,
        machine: &[crate::system::GpuAdapter],
    ) -> Self {
        let counts = (0..=gpus.len()).map(|_| Counts::default()).collect();
        let names = crate::system::pane_names(
            &gpus
                .iter()
                .map(|gpu| gpu.adapter.clone())
                .collect::<Vec<_>>(),
            machine,
            crate::system::PANE_NAME_CHARS,
        );
        Self {
            mode,
            cpu: CpuUnitLoad::default(),
            gpus,
            names,
            counts,
            turn: Mutex::new(()),
        }
    }

    /// The CPU alone: `ispc` and `software`, and `auto` with no GPU.
    pub fn cpu_only() -> Self {
        Self::new(RouteMode::Auto, Vec::new())
    }

    pub fn mode(&self) -> RouteMode {
        self.mode
    }

    pub fn gpus(&self) -> &[GpuUnit] {
        &self.gpus
    }

    pub fn cpu(&self) -> &CpuUnitLoad {
        &self.cpu
    }

    fn views(&self, now: Instant) -> Vec<GpuView> {
        self.gpus
            .iter()
            .map(|gpu| GpuView {
                healthy: !gpu.health().is_failed(),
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
        self.decide_at(lane, Instant::now())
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

    /// One encoded tile's record. For a tile sent to a GPU the outcome is
    /// [`Outcome::of`] its end on that GPU's channel, which has counted the
    /// same end in the lane's `GPU encode sample`.
    pub fn record(&self, record: RoutingRecord) {
        let slot = match record.unit {
            Unit::Cpu => 0,
            Unit::Gpu(gpu) => gpu + 1,
        };
        if let Some(counts) = self.counts.get(slot) {
            counts[record.lane.index()][record.outcome.index()].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A tile built on the CPU took `took` to compress, one thread's time
    /// (helpers' work summed in): a sample of `C`.
    pub fn record_cpu_compress(&self, took: Duration) {
        self.cpu.compress.record(took);
    }

    /// Records of tiles of `lane` routed to `unit` that came to `outcome`.
    pub fn records(&self, unit: Unit, lane: GpuLane, outcome: Outcome) -> u64 {
        let slot = match unit {
            Unit::Cpu => 0,
            Unit::Gpu(gpu) => gpu + 1,
        };
        self.counts.get(slot).map_or(0, |c| {
            c[lane.index()][outcome.index()].load(Ordering::Relaxed)
        })
    }

    /// Tiles of `lane` encoded on `unit`: a GPU's own, or, for the CPU,
    /// every tile that ended on the CPU whatever unit was chosen.
    pub fn encoded(&self, unit: Unit, lane: GpuLane) -> u64 {
        let read = |slot: usize, outcome: Outcome| {
            self.counts.get(slot).map_or(0, |c| {
                c[lane.index()][outcome.index()].load(Ordering::Relaxed)
            })
        };
        match unit {
            Unit::Gpu(gpu) => read(gpu + 1, Outcome::Gpu),
            Unit::Cpu => (0..self.counts.len())
                .map(|slot| read(slot, Outcome::CpuSooner) + read(slot, Outcome::CpuFallback))
                .sum(),
        }
    }

    /// The units now, for the dashboard. The CPU's threads and permits are
    /// the service's to fill.
    pub fn snapshot(&self, now: Instant) -> ComputeSnapshot {
        ComputeSnapshot {
            cpu: CpuUnitSnapshot {
                encoded: GpuLane::ALL.map(|lane| self.encoded(Unit::Cpu, lane)),
                compress: self.cpu.compress.get(),
                ..CpuUnitSnapshot::default()
            },
            gpus: self
                .gpus
                .iter()
                .enumerate()
                .map(|(i, gpu)| GpuUnitSnapshot {
                    name: self.names.get(i).cloned().unwrap_or_default(),
                    state: match gpu.health().failure() {
                        Some(reason) => GpuUnitState::Failed(reason.to_string()),
                        None if gpu.load.is_ready() => GpuUnitState::Ready,
                        None => GpuUnitState::Starting,
                    },
                    busy: gpu.load.busy(now),
                    tile_time: GpuLane::ALL.map(|lane| gpu.load.tile_time(lane)),
                    encoded: GpuLane::ALL.map(|lane| self.encoded(Unit::Gpu(i), lane)),
                    waiting: GpuLane::ALL
                        .iter()
                        .map(|&lane| gpu.load.waiting(lane))
                        .sum(),
                    latency: gpu.load.latency.get(),
                    period: gpu.load.period.get(),
                })
                .collect(),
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

/// A tile routed to a GPU: its place there, and the way to its channel.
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

    pub fn scheduler(&self) -> &Arc<Scheduler> {
        &self.scheduler
    }

    /// The GPU's channel of the tile's lane.
    pub fn channel(&self) -> &GpuEncoderChannel {
        self.scheduler.gpus[self.gpu].channel(self.lane)
    }

    /// At the send: whether the GPU still finishes first ([`still_sooner`]),
    /// counting the tiles decided before this one and still waiting, and the
    /// tiles in flight. Tiles decided after it are not ahead of it.
    pub fn still_sooner(&self) -> bool {
        self.still_sooner_at(Instant::now())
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

    /// The tile's turn to be assembled (#532), before any of it is
    /// ([`GpuEncoderChannel::wait_to_assemble`]): a prefetch tile waits for
    /// one of its GPU's places, which its reservation then keeps, and is in
    /// its lane's queue depth from this wait.
    ///
    /// # Errors
    ///
    /// The GPU's worker was shut down while the tile waited.
    pub async fn wait_to_assemble(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<AssemblyTurn, DdsError> {
        let channel = self.scheduler.gpus[self.gpu].channel(self.lane);
        match self.reservation.as_mut() {
            Some(reservation) => channel.wait_to_assemble(reservation, cancel).await,
            None => Ok(AssemblyTurn::Assemble(None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::gpu_channel::{gpu_lanes, WorkerQueues};
    use crate::dds::gpu_health::SharedGpuHealth;
    use crate::system::{GpuAdapter, GpuKind};
    use tokio_util::sync::CancellationToken;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A ready unit with `L` and `P`, on channels no worker reads (the
    /// queues are returned to keep them open).
    fn unit(index: usize, latency: u64, period: u64) -> (GpuUnit, WorkerQueues) {
        let (channels, queues) = gpu_lanes(4, 4, SharedGpuHealth::new(), CancellationToken::new());
        let unit = GpuUnit {
            index,
            adapter: GpuAdapter {
                name: format!("Test GPU {index}"),
                kind: GpuKind::Discrete,
                backend: "vulkan".to_string(),
                pci_bus: String::new(),
            },
            channels,
            load: Arc::new(super::super::GpuUnitLoad::new()),
        };
        unit.load.latency.record(ms(latency));
        unit.load.period.record(ms(period));
        unit.load.mark_ready();
        (unit, queues)
    }

    fn auto(units: Vec<GpuUnit>, cpu: u64) -> Arc<Scheduler> {
        let scheduler = Scheduler::new(RouteMode::Auto, units);
        scheduler.record_cpu_compress(ms(cpu));
        Arc::new(scheduler)
    }

    /// The pane's names are made once, with the scheduler, from its units'
    /// adapters (final review: not every tick).
    #[test]
    fn the_snapshot_names_each_gpu_as_the_pane_shows_it() {
        let (mut first, _q1) = unit(0, 10, 10);
        let (mut second, _q2) = unit(1, 10, 10);
        first.adapter.name = "NVIDIA GeForce RTX 4090".to_string();
        first.adapter.pci_bus = "0000:01:00.0".to_string();
        second.adapter.name = "NVIDIA GeForce RTX 4090".to_string();
        second.adapter.pci_bus = "0000:02:00.0".to_string();
        let scheduler = auto(vec![first, second], 30);
        let names: Vec<String> = scheduler
            .snapshot(Instant::now())
            .gpus
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(names, vec!["RTX 4090 01:00", "RTX 4090 02:00"]);
    }

    /// With the machine's adapters, a unit whose twin is X-Plane's GPU is
    /// named with its address, as the startup line names it (Ruling 43).
    /// Catches: the names told apart among the units alone.
    #[test]
    fn a_unit_beside_x_planes_twin_is_named_with_its_address() {
        let (mut unit, _queues) = unit(0, 10, 10);
        unit.adapter.name = "NVIDIA GeForce RTX 4090".to_string();
        unit.adapter.pci_bus = "0000:02:00.0".to_string();
        let xplane = GpuAdapter {
            pci_bus: "0000:01:00.0".to_string(),
            ..unit.adapter.clone()
        };
        let machine = [xplane, unit.adapter.clone()];
        let scheduler = Scheduler::with_adapters(RouteMode::Auto, vec![unit], &machine);
        assert_eq!(
            scheduler.snapshot(Instant::now()).gpus[0].name,
            "RTX 4090 02:00"
        );
    }

    /// Each decision's reservation counts in the next: L = P = 10 ms against
    /// a 35 ms CPU takes three demand tiles (10, 20, 30 ms), not a fourth.
    /// Catches: a decision that does not reserve.
    #[test]
    fn decisions_reserve_their_place_and_see_the_ones_before() {
        let (gpu, _queues) = unit(0, 10, 10);
        let scheduler = auto(vec![gpu], 35);
        let tickets: Vec<GpuTicket> = (0..3)
            .map(|_| match scheduler.decide(GpuLane::Demand) {
                Decision::Gpu(ticket) => ticket,
                other => panic!("expected the GPU, got {other:?}"),
            })
            .collect();
        assert!(matches!(
            scheduler.decide(GpuLane::Demand),
            Decision::Cpu(Outcome::CpuSooner)
        ));
        assert_eq!(scheduler.gpus()[0].load.waiting(GpuLane::Demand), 3);
        drop(tickets);
        assert_eq!(scheduler.gpus()[0].load.waiting(GpuLane::Demand), 0);
        assert!(matches!(
            scheduler.decide(GpuLane::Demand),
            Decision::Gpu(_)
        ));
    }

    /// Eight threads deciding at once still give the GPU three tiles: each
    /// decision sees the reservations made before it.
    #[test]
    fn concurrent_decisions_see_one_another() {
        let (gpu, _queues) = unit(0, 10, 10);
        let scheduler = auto(vec![gpu], 35);
        let start = std::sync::Barrier::new(8);
        let decisions: Vec<Decision> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        scheduler.decide(GpuLane::Demand)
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
        let (gpu, _queues) = unit(0, 17, 17);
        let scheduler = auto(vec![gpu], 22);
        assert!(matches!(
            scheduler.decide(GpuLane::Demand),
            Decision::Gpu(_)
        ));
        scheduler.gpus()[0].load.record_handoff(ms(7));
        assert!(matches!(
            scheduler.decide(GpuLane::Demand),
            Decision::Cpu(Outcome::CpuSooner)
        ));
        assert!(
            matches!(scheduler.decide(GpuLane::Prefetch), Decision::Gpu(_)),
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
        let (gpu, _queues) = unit(0, 10, 10);
        let scheduler = auto(vec![gpu], 33);
        let sampled = Instant::now();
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
        let (gpu, _queues) = unit(0, 17, 17);
        let scheduler = auto(vec![gpu], 33);
        let load = &scheduler.gpus()[0].load;
        let sampled = Instant::now();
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
        let (gpu, _queues) = unit(0, 50, 50);
        let scheduler = auto(vec![gpu], 40);
        let sampled = Instant::now();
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

    #[test]
    fn a_failed_gpu_leaves_the_schedule() {
        let (first, _q1) = unit(0, 10, 10);
        let (second, _q2) = unit(1, 10, 10);
        first.health().fail("test: device lost");
        let scheduler = auto(vec![first, second], 35);
        match scheduler.decide(GpuLane::Demand) {
            Decision::Gpu(ticket) => assert_eq!(ticket.gpu(), 1),
            other => panic!("expected GPU 1, got {other:?}"),
        }
    }

    /// The check at the send reads the units as they are then, and counts
    /// what the tile waits behind: the tiles decided before it and still
    /// waiting, and the tiles in flight.
    #[test]
    fn the_check_at_the_send_reads_the_units_again() {
        let (gpu, _queues) = unit(0, 10, 10);
        let scheduler = auto(vec![gpu], 25);
        let earlier = scheduler.gpus()[0].load.reserve(GpuLane::Demand);
        let Decision::Gpu(ticket) = scheduler.decide(GpuLane::Demand) else {
            panic!("10 + 10 x 1 beats 25");
        };
        assert!(ticket.still_sooner());
        scheduler.gpus()[0].load.set_in_flight(1, Instant::now());
        assert!(
            !ticket.still_sooner(),
            "one waiting before it and one in flight: 10 + 10 x 2 is past 25"
        );
        drop(earlier);
        assert!(ticket.still_sooner(), "the tile before it has gone");
        assert!(std::ptr::eq(
            ticket.channel(),
            &scheduler.gpus()[0].channels.demand
        ));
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
        let (gpu, _queues) = unit(0, 10, 10);
        let scheduler = auto(vec![gpu], 25);
        let Decision::Gpu(ticket) = scheduler.decide(GpuLane::Demand) else {
            panic!("the GPU is sooner");
        };
        let later: Vec<_> = (0..3)
            .map(|_| scheduler.gpus()[0].load.reserve(GpuLane::Demand))
            .collect();
        assert!(
            ticket.still_sooner(),
            "three tiles routed after it wait behind it, not ahead"
        );
        assert_eq!(scheduler.gpus()[0].load.waiting(GpuLane::Demand), 4);
        drop(later);
        assert!(ticket.still_sooner());
    }

    /// Records count by unit, lane and outcome; the CPU's tiles are every
    /// tile that ended on it.
    #[test]
    fn records_count_the_tiles_each_unit_encoded() {
        let (gpu, _queues) = unit(0, 10, 10);
        let scheduler = auto(vec![gpu], 35);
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
        let (ready, _q1) = unit(0, 10, 12);
        let (starting, _q2) = unit(1, 10, 10);
        let (failed, _q3) = unit(2, 10, 10);
        let starting = GpuUnit {
            load: Arc::new(super::super::GpuUnitLoad::new()),
            ..starting
        };
        failed.health().fail("GPU device lost: test");
        let scheduler = auto(vec![ready, starting, failed], 30);
        let _waiting = scheduler.gpus()[0].load.reserve(GpuLane::Prefetch);
        scheduler.record(RoutingRecord {
            unit: Unit::Gpu(0),
            lane: GpuLane::Prefetch,
            outcome: Outcome::Gpu,
        });
        let snapshot = scheduler.snapshot(Instant::now());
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
        let scheduler = Arc::new(Scheduler::cpu_only());
        for lane in GpuLane::ALL {
            assert!(matches!(
                scheduler.decide(lane),
                Decision::Cpu(Outcome::CpuSooner)
            ));
        }
        assert!(scheduler.snapshot(Instant::now()).gpus.is_empty());
    }
}
