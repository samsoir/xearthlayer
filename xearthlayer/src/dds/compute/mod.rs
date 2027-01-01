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
//!   encoded tile. Of each GPU it holds a [`ScheduledGpu`]: its health and
//!   its load.
//! - [`ComputeSnapshot`]: what the dashboard reads every tick, made from
//!   the scheduler and the names the unit registry gives its GPUs
//!   ([`ComputeSnapshot::of`]).
//!
//! # What this module does not know
//!
//! The dependency points one way: a GPU unit's side (`dds::gpu_channel`,
//! `dds::gpu_upload`, `dds::units`) names this module's load and routing
//! types, and this module names none of theirs. It knows a tile's lane
//! (`dds::lane`), a GPU's health (`dds::gpu_health`) and what the units
//! publish here, and nothing of channels, requests, upload slots, workers
//! or adapters. So what joins the two is stated on the unit's side:
//!
//! - a GPU unit (its adapter, its channels, its load):
//!   `dds::gpu_channel` (`GpuUnit`, started by `start_gpu_unit`);
//! - the registry of the session's units, with the scheduler made over
//!   them and the names the dashboard shows: `dds::units`
//!   (`ComputeUnits`);
//! - the way from a [`GpuTicket`] to its GPU's channel, and the wait of a
//!   prefetch tile for its turn to be assembled:
//!   `ComputeUnits::channel` and `ComputeUnits::wait_to_assemble`;
//! - the routing record of a tile by how its channel ended it:
//!   `gpu_channel::TileEnd::outcome`.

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
pub use unit::{is_stuck, CpuUnitLoad, GpuUnitLoad, Reservation, ScheduledGpu, STUCK_AFTER};

/// For tests of the bound, outside this module.
#[cfg(test)]
pub(crate) use unit::PREFETCH_ASSEMBLY_AHEAD;
