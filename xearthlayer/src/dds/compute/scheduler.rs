//! The scheduler (#475): decides under one lock, so concurrent decisions
//! see one another's reservations, reserves the tile's place on the GPU it
//! chose, and counts one record per encoded tile. The decision itself is
//! [`route`]; this holds the units' state it reads.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use super::route::{
    route, still_sooner, GpuView, Outcome, Route, RouteMode, RoutingRecord, ScheduleView, Unit,
};
use super::snapshot::{ComputeSnapshot, CpuUnitSnapshot, GpuUnitSnapshot, GpuUnitState};
use super::unit::{CpuUnitLoad, GpuUnit, Reservation};
use crate::dds::gpu_channel::{GpuEncoderChannel, GpuLane, SlotOutcome};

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

    fn views(&self) -> Vec<GpuView> {
        self.gpus
            .iter()
            .map(|gpu| GpuView {
                healthy: !gpu.health().is_failed(),
                ready: gpu.load.is_ready(),
                latency: gpu.load.latency.get(),
                period: gpu.load.period.get(),
                waiting: GpuLane::ALL.map(|lane| gpu.load.waiting(lane)),
                in_flight: gpu.load.in_flight(),
            })
            .collect()
    }

    fn turn(&self) -> std::sync::MutexGuard<'_, ()> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where a tile of `lane` goes, decided before it is assembled. A GPU's
    /// decision holds the tile's place in that GPU's waiting count until the
    /// worker takes the tile or the tile goes elsewhere.
    pub fn decide(self: &Arc<Self>, lane: GpuLane) -> Decision {
        let _turn = self.turn();
        let gpus = self.views();
        let view = ScheduleView {
            mode: self.mode,
            cpu: self.cpu.compress.get(),
            gpus: &gpus,
        };
        match route(&view, lane) {
            Route::Cpu(outcome) => Decision::Cpu(outcome),
            Route::Gpu(gpu) => Decision::Gpu(GpuTicket {
                reservation: Some(self.gpus[gpu].load.reserve(lane)),
                scheduler: Arc::clone(self),
                gpu,
                lane,
            }),
        }
    }

    /// One encoded tile's record. A tile the check at the send moved from
    /// GPU `n` to the CPU is also counted `rerouted` on that GPU's lane.
    pub fn record(&self, record: RoutingRecord) {
        let slot = match record.unit {
            Unit::Cpu => 0,
            Unit::Gpu(gpu) => gpu + 1,
        };
        if let Some(counts) = self.counts.get(slot) {
            counts[record.lane.index()][record.outcome.index()].fetch_add(1, Ordering::Relaxed);
        }
        if let (Unit::Gpu(gpu), Outcome::CpuSooner) = (record.unit, record.outcome) {
            if let Some(unit) = self.gpus.get(gpu) {
                unit.channel(record.lane).stats().record_rerouted();
            }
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

    /// At the send: whether the GPU still finishes first ([`still_sooner`]).
    pub fn still_sooner(&self) -> bool {
        let _turn = self.scheduler.turn();
        let gpus = self.scheduler.views();
        let view = ScheduleView {
            mode: self.scheduler.mode,
            cpu: self.scheduler.cpu.compress.get(),
            gpus: &gpus,
        };
        still_sooner(&view, self.lane, self.gpu)
    }

    /// An upload slot on the GPU (#486).
    pub async fn claim_slot(&self, cancel: &CancellationToken) -> SlotOutcome {
        self.channel().claim_slot(self.lane, cancel).await
    }

    /// The tile's place, for the request to carry to the worker.
    pub fn take_reservation(&mut self) -> Option<Reservation> {
        self.reservation.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::gpu_channel::{gpu_lanes, DemandChannel, WorkerQueues};
    use crate::dds::gpu_health::SharedGpuHealth;
    use crate::system::{GpuAdapter, GpuKind};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A ready unit with `L` and `P`, on channels no worker reads (the
    /// queues are returned to keep them open).
    fn unit(index: usize, latency: u64, period: u64) -> (GpuUnit, WorkerQueues) {
        let (channels, queues) = gpu_lanes(
            DemandChannel::SCHEDULED,
            4,
            SharedGpuHealth::new(),
            CancellationToken::new(),
        );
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

    /// The check at the send reads the units as they are then.
    #[test]
    fn the_check_at_the_send_reads_the_units_again() {
        let (gpu, _queues) = unit(0, 10, 10);
        let scheduler = auto(vec![gpu], 25);
        let Decision::Gpu(ticket) = scheduler.decide(GpuLane::Demand) else {
            panic!("the GPU is sooner");
        };
        assert!(ticket.still_sooner());
        let others: Vec<_> = (0..3)
            .map(|_| scheduler.gpus()[0].load.reserve(GpuLane::Demand))
            .collect();
        assert!(!ticket.still_sooner(), "10 + 10 x 3 is past 25");
        drop(others);
        assert!(ticket.still_sooner());
        assert!(std::ptr::eq(
            ticket.channel(),
            &scheduler.gpus()[0].channels.demand
        ));
    }

    /// Records count by unit, lane and outcome; the CPU's tiles are every
    /// tile that ended on it; a tile moved off a GPU at the send is that
    /// GPU's `rerouted`.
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
        let sample = scheduler.gpus()[0]
            .channel(GpuLane::Demand)
            .stats()
            .take_sample()
            .expect("rerouted makes a sample");
        assert_eq!(sample.rerouted, 1);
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
