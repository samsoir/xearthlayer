//! What the dashboard's Processors pane reads every tick (#475), through
//! `ServiceOrchestrator::compute_snapshot`. Counts and times are totals
//! since the session started; the pane differences two snapshots for rates
//! and loads. Arrays are by lane (`GpuLane::index`).

use std::time::{Duration, Instant};

use super::route::Unit;
use super::scheduler::Scheduler;
use crate::dds::lane::GpuLane;

/// The units XEarthLayer encodes on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComputeSnapshot {
    pub cpu: CpuUnitSnapshot,
    /// The GPUs started this session, in `gpu.devices` order.
    pub gpus: Vec<GpuUnitSnapshot>,
}

impl ComputeSnapshot {
    /// The units at `now`: `scheduler`'s figures and records, and each
    /// GPU's health and load as it holds them, under the name the
    /// Processors pane shows for it. `names` are the unit registry's
    /// (`dds::units::ComputeUnits`, which makes them once, with
    /// `system::pane_names`), in the scheduler's order; a GPU without one is
    /// unnamed. The CPU's threads and permits are the service's to fill.
    pub fn of(scheduler: &Scheduler, names: &[String], now: Instant) -> Self {
        // The dashboard's tick applies the stuck rule too (#529), so a
        // stuck GPU reads failed at once, tiles or not.
        for gpu in scheduler.gpus() {
            gpu.fail_if_stuck();
        }
        Self {
            cpu: CpuUnitSnapshot {
                encoded: GpuLane::ALL.map(|lane| scheduler.encoded(Unit::Cpu, lane)),
                compress: scheduler.cpu().compress.get(),
                ..CpuUnitSnapshot::default()
            },
            gpus: scheduler
                .gpus()
                .iter()
                .enumerate()
                .map(|(i, gpu)| GpuUnitSnapshot {
                    name: names.get(i).cloned().unwrap_or_default(),
                    state: match gpu.health.failure() {
                        Some(reason) => GpuUnitState::Failed(reason.to_string()),
                        None if gpu.load.is_ready() => GpuUnitState::Ready,
                        None => GpuUnitState::Starting,
                    },
                    busy: gpu.load.busy(now),
                    tile_time: GpuLane::ALL.map(|lane| gpu.load.tile_time(lane)),
                    encoded: GpuLane::ALL.map(|lane| scheduler.encoded(Unit::Gpu(i), lane)),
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

    /// GPUs that failed this session.
    pub fn failed_gpus(&self) -> usize {
        self.gpus
            .iter()
            .filter(|g| matches!(g.state, GpuUnitState::Failed(_)))
            .count()
    }
}

/// The CPU unit. It has no queue of its own, so no waiting count: a tile
/// routed to the CPU is built on the CPU permit its task already holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuUnitSnapshot {
    /// The machine's threads.
    pub threads: usize,
    /// CPU permits in use, by lane, borrowed ones included.
    pub in_use: [usize; 2],
    /// Both lanes' CPU permits.
    pub capacity: usize,
    /// Tiles encoded on the CPU, by lane.
    pub encoded: [u64; 2],
    /// `C`.
    pub compress: Option<Duration>,
}

/// A GPU unit's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuUnitState {
    /// Its start trial runs.
    Starting,
    Ready,
    /// Failed this session, for this reason (#420).
    Failed(String),
}

/// A GPU unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuUnitSnapshot {
    /// The name the Processors pane shows (`system::pane_names`), made once
    /// with the unit registry, at most `system::PANE_NAME_CHARS` characters.
    pub name: String,
    pub state: GpuUnitState,
    /// Time with tiles in flight.
    pub busy: Duration,
    /// Its finished tiles' process times, by lane.
    pub tile_time: [Duration; 2],
    /// Tiles it encoded, by lane.
    pub encoded: [u64; 2],
    /// Tiles routed to it and not yet taken.
    pub waiting: usize,
    /// `L`.
    pub latency: Option<Duration>,
    /// `P`.
    pub period: Option<Duration>,
}
