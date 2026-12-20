//! What the dashboard's Processors pane reads every tick (#475), through
//! `ServiceOrchestrator::compute_snapshot`. Counts and times are totals
//! since the session started; the pane differences two snapshots for rates
//! and loads. Arrays are by lane (`GpuLane::index`).

use std::time::Duration;

/// The units XEarthLayer encodes on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComputeSnapshot {
    pub cpu: CpuUnitSnapshot,
    /// The GPUs started this session, in `gpu.devices` order.
    pub gpus: Vec<GpuUnitSnapshot>,
}

impl ComputeSnapshot {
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
    /// with the scheduler, at most `system::PANE_NAME_CHARS` characters.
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
