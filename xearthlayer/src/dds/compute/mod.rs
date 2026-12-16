//! Compute scheduling (#475): which unit encodes each tile, the CPU or one
//! of the GPUs XEarthLayer was given, from figures measured in the running
//! session. See `docs/dev/compute-scheduling-design.md`.
//!
//! - [`RunningEstimate`]: `L`, `P` and `C`, following a change within about
//!   ten tiles.
//! - [`GpuUnitLoad`]: what a GPU unit's worker and callers publish (tiles
//!   waiting by lane, tiles in flight, `L`, `P`, busy time), and
//!   [`Reservation`], one tile's place in its waiting count.
//! - [`CpuUnitLoad`]: the CPU's `C`.
//! - [`route`]: the decision, a pure function of a [`ScheduleView`];
//!   [`still_sooner`], the check at the send.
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
};
pub use scheduler::{Decision, GpuTicket, Scheduler};
pub use snapshot::{ComputeSnapshot, CpuUnitSnapshot, GpuUnitSnapshot, GpuUnitState};
pub use unit::{CpuUnitLoad, GpuUnit, GpuUnitLoad, Reservation};
