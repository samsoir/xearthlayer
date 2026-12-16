//! The routing decision (#475): one pure function from the scheduler's
//! state to the unit that encodes a tile, tested state by state.
//!
//! A GPU's expected finish for a new tile is `L + P x ahead`, `ahead` being
//! the tiles it must finish first: those in flight, the demand tiles
//! routed to it and not yet taken, and for a prefetch tile the prefetch
//! tiles routed to it too. A demand tile waits for no prefetch tile but the
//! one the worker may have in flight, which `in_flight` counts: the worker
//! never preempts (#421). `C` is one ISPC thread's time for a tile; the
//! helpers a CPU build may borrow are not counted (decided 2026-12-16), so
//! a GPU takes a tile whenever it is comparable.

use std::time::Duration;

use crate::dds::gpu_channel::GpuLane;

/// `texture.compressor`'s scheduling modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMode {
    /// `auto`: the unit expected to finish first.
    Auto,
    /// `gpu`: every tile to a GPU, the CPU only after a failure or the
    /// queue-age valve.
    Forced,
}

/// One GPU unit as a decision sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GpuView {
    /// Not failed (#420).
    pub healthy: bool,
    /// Its start trial is done.
    pub ready: bool,
    /// `L`.
    pub latency: Option<Duration>,
    /// `P`.
    pub period: Option<Duration>,
    /// Tiles routed to it and not yet taken, by lane (`GpuLane::index`).
    pub waiting: [usize; 2],
    /// Tiles begun and not finished.
    pub in_flight: usize,
}

impl GpuView {
    /// Tiles a tile of `lane` waits behind. `reserved`: the tile is already
    /// counted among the waiting (the check at the send), so it is left out.
    pub fn ahead(&self, lane: GpuLane, reserved: bool) -> usize {
        let waiting = match lane {
            GpuLane::Demand => self.waiting[GpuLane::Demand.index()],
            GpuLane::Prefetch => self.waiting.iter().sum(),
        };
        (waiting + self.in_flight).saturating_sub(usize::from(reserved))
    }

    /// `L + P x ahead`; `None` without both figures.
    pub fn expected_finish(&self, lane: GpuLane, reserved: bool) -> Option<Duration> {
        let (latency, period) = (self.latency?, self.period?);
        let ahead = u32::try_from(self.ahead(lane, reserved)).unwrap_or(u32::MAX);
        Some(latency.saturating_add(period.saturating_mul(ahead)))
    }
}

/// The scheduler's state for one decision.
#[derive(Debug, Clone, Copy)]
pub struct ScheduleView<'a> {
    pub mode: RouteMode,
    /// `C`; `None` before the CPU's trial or first tile.
    pub cpu: Option<Duration>,
    /// The GPU units, in `gpu.devices` order.
    pub gpus: &'a [GpuView],
}

/// A compute unit: the CPU, or GPU unit `n` (0-based, list order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Cpu,
    Gpu(usize),
}

/// What became of a routed tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Encoded on the GPU it was routed to.
    Gpu,
    /// Encoded on the CPU because it was expected to finish first: at the
    /// decision, at the check before the send, or with every GPU still
    /// starting. With no GPU at all, every tile.
    CpuSooner,
    /// Encoded on the CPU after a GPU failure, the queue-age valve, a full
    /// channel, or a slot refused.
    CpuFallback,
}

impl Outcome {
    /// Every outcome, in [`index`](Self::index) order.
    pub const ALL: [Outcome; 3] = [Outcome::Gpu, Outcome::CpuSooner, Outcome::CpuFallback];

    /// The outcome's place in per-outcome arrays.
    pub fn index(self) -> usize {
        match self {
            Self::Gpu => 0,
            Self::CpuSooner => 1,
            Self::CpuFallback => 2,
        }
    }
}

/// One record per encoded tile (#475): the unit the router chose, the
/// tile's lane, and what became of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutingRecord {
    pub unit: Unit,
    pub lane: GpuLane,
    pub outcome: Outcome,
}

/// The decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// On the CPU, for this reason.
    Cpu(Outcome),
    /// On GPU unit `n`.
    Gpu(usize),
}

/// Where a tile of `lane` goes, by the spec's rules:
///
/// - No GPU: the CPU. No healthy GPU: the CPU, after a failure.
/// - `gpu` (forced): the soonest ready GPU; with none ready, the first
///   healthy one, whose tiles wait for its trial.
/// - `auto`, prefetch: the soonest ready GPU; the CPU only when none is.
/// - `auto`, demand: the soonest ready GPU when its expected finish beats
///   `C`, else the CPU. While `C` is not known yet (before the CPU's first
///   sample) the soonest ready GPU takes the tile only when nothing is
///   ahead of it, else the CPU, whose tiles give `C` its first sample: a
///   start-up burst is not queued on one GPU.
///
/// A GPU is ready only once its start trial has seeded `L` and `P`, so a
/// ready GPU without figures does not occur; were it to, it is left out.
///
/// The soonest is the lowest expected finish, the first listed of equals.
pub fn route(view: &ScheduleView<'_>, lane: GpuLane) -> Route {
    if view.gpus.is_empty() {
        return Route::Cpu(Outcome::CpuSooner);
    }
    let Some(first_healthy) = view.gpus.iter().position(|g| g.healthy) else {
        return Route::Cpu(Outcome::CpuFallback);
    };
    let soonest = view
        .gpus
        .iter()
        .enumerate()
        .filter(|(_, g)| g.healthy && g.ready)
        .filter_map(|(i, g)| g.expected_finish(lane, false).map(|finish| (finish, i)))
        .min();
    match (view.mode, lane, soonest) {
        (RouteMode::Forced, _, Some((_, gpu))) => Route::Gpu(gpu),
        (RouteMode::Forced, _, None) => Route::Gpu(first_healthy),
        (RouteMode::Auto, GpuLane::Prefetch, Some((_, gpu))) => Route::Gpu(gpu),
        (RouteMode::Auto, GpuLane::Demand, Some((finish, gpu)))
            if view.cpu.map_or_else(
                || view.gpus[gpu].ahead(lane, false) == 0,
                |cpu| finish < cpu,
            ) =>
        {
            Route::Gpu(gpu)
        }
        (RouteMode::Auto, _, _) => Route::Cpu(Outcome::CpuSooner),
    }
}

/// At the send, after the image is assembled: whether a tile routed to
/// `gpu` still goes there. Only an `auto` demand tile is checked again, its
/// own reservation left out of `ahead`; with `C` unknown it stays only when
/// nothing else is ahead (as `route` sends it); an unhealthy GPU is left to the send,
/// which hands the tile back as a failure.
pub fn still_sooner(view: &ScheduleView<'_>, lane: GpuLane, gpu: usize) -> bool {
    let Some(g) = view.gpus.get(gpu) else {
        return false;
    };
    if view.mode == RouteMode::Forced || lane == GpuLane::Prefetch || !g.healthy {
        return true;
    }
    match (g.expected_finish(lane, true), view.cpu) {
        (Some(finish), Some(cpu)) => finish < cpu,
        (_, None) => g.ahead(lane, true) == 0,
        (None, Some(_)) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A healthy, ready GPU with `L` and `P` in ms and `waiting` demand
    /// tiles, nothing in flight.
    fn gpu(latency: u64, period: u64, waiting: usize) -> GpuView {
        GpuView {
            healthy: true,
            ready: true,
            latency: Some(ms(latency)),
            period: Some(ms(period)),
            waiting: [waiting, 0],
            in_flight: 0,
        }
    }

    fn auto(cpu: u64, gpus: &[GpuView]) -> ScheduleView<'_> {
        ScheduleView {
            mode: RouteMode::Auto,
            cpu: Some(ms(cpu)),
            gpus,
        }
    }

    #[test]
    fn ahead_counts_what_a_tile_waits_behind() {
        let view = GpuView {
            waiting: [2, 3],
            in_flight: 1,
            ..gpu(10, 10, 0)
        };
        assert_eq!(
            view.ahead(GpuLane::Demand, false),
            3,
            "demand waits for no queued prefetch tile"
        );
        assert_eq!(view.ahead(GpuLane::Prefetch, false), 6);
        assert_eq!(
            view.ahead(GpuLane::Demand, true),
            2,
            "its own reservation left out"
        );
        assert_eq!(view.expected_finish(GpuLane::Demand, false), Some(ms(40)));
        assert_eq!(
            GpuView::default().expected_finish(GpuLane::Demand, false),
            None
        );
    }

    #[test]
    fn with_no_gpu_every_tile_is_the_cpus() {
        for lane in GpuLane::ALL {
            assert_eq!(route(&auto(30, &[]), lane), Route::Cpu(Outcome::CpuSooner));
        }
    }

    /// The spec's motivation, in two GPUs: an iGPU that is slower than the
    /// CPU once it has a backlog, and a 5090 that finishes a lone tile in 4
    /// ms against the CPU's 30.
    #[test]
    fn a_demand_tile_goes_to_the_gpu_only_when_it_finishes_first() {
        assert_eq!(
            route(&auto(30, &[gpu(10, 10, 0)]), GpuLane::Demand),
            Route::Gpu(0)
        );
        assert_eq!(
            route(&auto(30, &[gpu(10, 10, 1)]), GpuLane::Demand),
            Route::Gpu(0)
        );
        assert_eq!(
            route(&auto(30, &[gpu(10, 10, 2)]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuSooner),
            "10 + 10 x 2 = 30 does not beat 30"
        );
        assert_eq!(
            route(&auto(30, &[gpu(4, 4, 6)]), GpuLane::Demand),
            Route::Gpu(0)
        );
    }

    #[test]
    fn the_soonest_gpu_takes_the_tile_and_the_first_of_equals() {
        let gpus = [gpu(10, 10, 1), gpu(4, 4, 1)];
        assert_eq!(route(&auto(30, &gpus), GpuLane::Demand), Route::Gpu(1));
        let equal = [gpu(10, 10, 0), gpu(10, 10, 0)];
        assert_eq!(route(&auto(30, &equal), GpuLane::Demand), Route::Gpu(0));
    }

    #[test]
    fn failed_and_starting_gpus_are_left_out() {
        let failed = GpuView {
            healthy: false,
            ..gpu(1, 1, 0)
        };
        let starting = GpuView {
            ready: false,
            ..gpu(1, 1, 0)
        };
        assert_eq!(
            route(&auto(30, &[failed, gpu(10, 10, 0)]), GpuLane::Demand),
            Route::Gpu(1)
        );
        assert_eq!(
            route(&auto(30, &[failed]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuFallback),
            "no healthy GPU: after a failure"
        );
        assert_eq!(
            route(&auto(30, &[starting]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuSooner),
            "a starting GPU's share is the CPU's"
        );
        assert_eq!(
            route(&auto(30, &[starting]), GpuLane::Prefetch),
            Route::Cpu(Outcome::CpuSooner)
        );
    }

    #[test]
    fn a_prefetch_tile_waits_for_the_soonest_gpu_however_slow() {
        assert_eq!(
            route(&auto(5, &[gpu(100, 100, 9)]), GpuLane::Prefetch),
            Route::Gpu(0)
        );
        let gpus = [gpu(50, 50, 0), gpu(20, 20, 0)];
        assert_eq!(route(&auto(5, &gpus), GpuLane::Prefetch), Route::Gpu(1));
        let failed = GpuView {
            healthy: false,
            ..gpu(1, 1, 0)
        };
        assert_eq!(
            route(&auto(5, &[failed]), GpuLane::Prefetch),
            Route::Cpu(Outcome::CpuFallback)
        );
    }

    fn no_c(gpus: &[GpuView]) -> ScheduleView<'_> {
        ScheduleView {
            mode: RouteMode::Auto,
            cpu: None,
            gpus,
        }
    }

    /// Ruling 8: until `C` has a sample, a GPU takes a demand tile only
    /// when nothing is ahead of it, so a start-up burst is not queued on
    /// one GPU.
    #[test]
    fn without_c_an_idle_gpu_takes_the_demand_tile_and_a_busy_one_does_not() {
        assert_eq!(
            route(&no_c(&[gpu(500, 500, 0)]), GpuLane::Demand),
            Route::Gpu(0)
        );
        assert_eq!(
            route(&no_c(&[gpu(500, 500, 1)]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuSooner)
        );
        assert_eq!(
            route(&no_c(&[gpu(500, 500, 9)]), GpuLane::Prefetch),
            Route::Gpu(0),
            "prefetch is unchanged"
        );
    }

    #[test]
    fn without_c_the_check_at_the_send_wants_nothing_else_ahead() {
        assert!(still_sooner(&no_c(&[gpu(10, 10, 1)]), GpuLane::Demand, 0));
        assert!(!still_sooner(&no_c(&[gpu(10, 10, 2)]), GpuLane::Demand, 0));
    }

    /// The tile's own lane reaches `expected_finish`: queued prefetch tiles
    /// are nothing to a demand tile.
    #[test]
    fn the_tiles_lane_decides_what_is_ahead() {
        let g = GpuView {
            waiting: [0, 5],
            ..gpu(10, 10, 0)
        };
        assert_eq!(route(&auto(30, &[g]), GpuLane::Demand), Route::Gpu(0));
    }

    /// `route` and the check at the send agree: the tile `route` sent to a
    /// GPU stays there with only its own reservation added, and leaves when
    /// one more tile has been routed.
    #[test]
    fn the_check_at_the_send_agrees_with_the_route() {
        assert_eq!(
            route(&auto(25, &[gpu(10, 10, 1)]), GpuLane::Demand),
            Route::Gpu(0)
        );
        assert!(still_sooner(
            &auto(25, &[gpu(10, 10, 2)]),
            GpuLane::Demand,
            0
        ));
        assert!(!still_sooner(
            &auto(25, &[gpu(10, 10, 3)]),
            GpuLane::Demand,
            0
        ));
        assert!(
            still_sooner(&auto(25, &[gpu(10, 10, 2)]), GpuLane::Demand, 0),
            "20 with the reservation left out, 30 without"
        );
        assert!(
            !still_sooner(&auto(30, &[gpu(10, 10, 3)]), GpuLane::Demand, 0),
            "exactly C is not below C"
        );
    }

    #[test]
    fn forced_sends_every_tile_to_a_gpu_until_none_is_healthy() {
        fn forced(gpus: &[GpuView]) -> ScheduleView<'_> {
            ScheduleView {
                mode: RouteMode::Forced,
                cpu: Some(Duration::from_millis(1)),
                gpus,
            }
        }
        let starting = GpuView {
            ready: false,
            ..gpu(1, 1, 0)
        };
        let failed = GpuView {
            healthy: false,
            ..gpu(1, 1, 0)
        };
        assert_eq!(
            route(&forced(&[gpu(900, 900, 9)]), GpuLane::Demand),
            Route::Gpu(0)
        );
        assert_eq!(
            route(&forced(&[starting, gpu(50, 50, 0)]), GpuLane::Demand),
            Route::Gpu(1),
            "a ready GPU first"
        );
        assert_eq!(
            route(&forced(&[failed, starting]), GpuLane::Demand),
            Route::Gpu(1)
        );
        assert_eq!(
            route(&forced(&[failed]), GpuLane::Prefetch),
            Route::Cpu(Outcome::CpuFallback)
        );
    }

    /// The check at the send leaves the tile's own reservation out: three
    /// routed tiles of which this is one, at 10 + 10 x 2 = 30, no longer beat
    /// a CPU at 25.
    #[test]
    fn the_check_at_the_send_counts_the_others_only() {
        let gpus = [gpu(10, 10, 1)];
        assert!(
            still_sooner(&auto(25, &gpus), GpuLane::Demand, 0),
            "10 + 0 beats 25"
        );
        let busier = [gpu(10, 10, 3)];
        assert!(!still_sooner(&auto(25, &busier), GpuLane::Demand, 0));
        let forced = ScheduleView {
            mode: RouteMode::Forced,
            ..auto(25, &busier)
        };
        assert!(
            still_sooner(&forced, GpuLane::Demand, 0),
            "gpu forces the GPU"
        );
        assert!(still_sooner(&auto(25, &busier), GpuLane::Prefetch, 0));
        let failed = [GpuView {
            healthy: false,
            ..gpu(10, 10, 3)
        }];
        assert!(
            still_sooner(&auto(25, &failed), GpuLane::Demand, 0),
            "a failed GPU hands the tile back at the send"
        );
        assert!(!still_sooner(&auto(25, &gpus), GpuLane::Demand, 4));
    }

    #[test]
    fn outcomes_index_their_arrays() {
        let indices: Vec<usize> = Outcome::ALL.iter().map(|o| o.index()).collect();
        assert_eq!(indices, vec![0, 1, 2]);
    }
}
