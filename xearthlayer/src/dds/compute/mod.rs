//! Compute scheduling (#475): which unit encodes each tile, the CPU or one
//! of the GPUs XEarthLayer was given, from figures measured in the running
//! session. See `docs/dev/compute-scheduling-design.md`.
//!
//! - [`RunningEstimate`]: `L`, `H`, `P` and `C`, following a change within
//!   about ten tiles, each with the time of its last sample; a sample that
//!   comes after `L` or `H` has gone [`LATENCY_STALE_AFTER`] without one
//!   makes that figure the lower of the sample and the average.
//! - [`GpuUnitLoad`]: what a GPU unit's worker and callers publish (tiles
//!   waiting by lane in the order they were decided, tiles in flight, `L`,
//!   `H`, `P`, busy time), and [`Reservation`], one tile's place among the
//!   waiting. A GPU unit also has `PREFETCH_ASSEMBLY_AHEAD` (4) places for
//!   prefetch tiles assembled ahead of its worker (#532): a prefetch tile
//!   waits for one before it is assembled, and its reservation keeps it.
//! - [`CpuUnitLoad`]: the CPU's `C`.
//! - [`route`]: the decision, a pure function of a [`ScheduleView`], a
//!   GPU's expected finish being `L + H + P x ahead`; [`still_sooner`], the
//!   check at the send, which counts only the tiles decided before the
//!   tile's own; [`LATENCY_STALE_AFTER`], after which an `L` or an `H`
//!   without a sample is measured again by one demand tile, whose sample
//!   may lower it at once (an `H` never sampled is not stale).
//! - [`Scheduler`]: decides under one lock, reserves, counts one record per
//!   encoded tile.
//! - [`ComputeSnapshot`]: what the dashboard reads every tick.

mod estimate;
mod route;
mod scheduler;
mod snapshot;
mod unit;

pub use estimate::RunningEstimate;
pub use route::{
    route, still_sooner, GpuView, Outcome, Route, RouteMode, RoutingRecord, ScheduleView, Unit,
    LATENCY_STALE_AFTER,
};
pub use scheduler::{Decision, GpuTicket, Scheduler};
pub use snapshot::{ComputeSnapshot, CpuUnitSnapshot, GpuUnitSnapshot, GpuUnitState};
pub use unit::{CpuUnitLoad, GpuUnit, GpuUnitLoad, Reservation};

/// For tests of the bound, outside this module.
#[cfg(test)]
pub(crate) use unit::PREFETCH_ASSEMBLY_AHEAD;
