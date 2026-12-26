//! The routing decision (#475): one pure function from the scheduler's
//! state to the unit that encodes a tile, tested state by state.
//!
//! A GPU's expected finish for a new tile is `L + H + P x ahead`, each
//! figure a running estimate of that unit:
//!
//! - `L`: the worker's process time for a lone tile, one begun with nothing
//!   in flight. It is sampled only by that GPU's own tiles, so it can go
//!   stale (below).
//! - `H`: the caller's time before the worker has the tile, from its upload
//!   slot granted to its request taken: the write of level 0 and the
//!   hand-off. `L` leaves it out and the CPU route has no such step, so it
//!   is the GPU's to carry; zero until a tile has given it a sample. Only a
//!   demand tile whose slot was granted as it asked and whose request
//!   reached an idle worker samples it, so it can go stale too (below).
//! - `P`: the time between finishes while the worker has more work.
//! - `ahead`: the tiles the GPU must finish first: those in flight, the
//!   demand tiles routed to it and not yet taken, and for a prefetch tile
//!   the prefetch tiles routed to it too. A demand tile waits for no
//!   prefetch tile but the one the worker may have in flight, which
//!   `in_flight` counts: the worker never preempts (#421). At the decision
//!   every tile routed there was decided before the new one. At the send,
//!   only the tiles decided before this one are counted among the waiting.
//!   Each tile decided after it counted this one when it was decided; were
//!   they counted against it in turn, the first tiles of a burst would be
//!   judged against the whole burst, so anything that moved between their
//!   decision and their send (a prefetch tile begun meanwhile, a figure
//!   sampled higher) would turn them back for tiles queued behind them. A
//!   tile in flight is ahead whenever it was decided: the worker is on it.
//!
//! `C` is one ISPC thread's compress time for a tile; the helpers a CPU
//! build may borrow are not counted (decided 2026-12-15), so a GPU takes a
//! tile whenever it is comparable. Decode is left out of both sides: both
//! routes decode on the CPU, a chunk row at a time on the tile's thread and
//! the helpers lent to it.
//!
//! `L + H` at or above `C` keeps demand tiles off a GPU, and tiles kept off
//! it give `L` and `H` no sample: one slow tile could keep them off for as
//! long as no prefetch tile ran there (a scene load, `--no-prefetch`) for
//! `L`, and for as long as only prefetch tiles ran there for `H`, which
//! prefetch tiles never sample. `L` and `H` are therefore not trusted once
//! either has had no sample for [`LATENCY_STALE_AFTER`]: a demand tile
//! goes to that GPU when nothing is ahead of it, as while `C` is unknown,
//! and gives both a fresh sample, `H` when its slot is granted as it asks
//! and its request reaches an idle worker. An `H` that has never had a
//! sample is not stale: it counts as zero. A late sample makes `L` or `H`
//! the lower of that sample and the average (`GpuUnitLoad::latency` and
//! `handoff`), so one sample undoes a figure too high, while a higher late
//! sample is averaged as any other; a figure too low corrects itself, tiles
//! going to that GPU. `P` averages every sample.

use std::time::Duration;

use crate::dds::gpu_channel::{CpuWhy, GpuLane, TileEnd};

/// How long a GPU's `L` or `H` stands without a sample before a demand
/// tile is sent to measure them again, and after which a sample lower
/// than the average is taken whole. Long enough that the tile is rare: at
/// most one demand tile in 30 s goes to a GPU the figures call slower, and
/// it costs that tile the difference once. Short enough that a wrong `L`
/// does not outlast a scene load, during which prefetch is paused and
/// nothing else would sample it, and that a wrong `H` does not outlast 30 s
/// of prefetch, which never samples it. Not a setting.
pub const LATENCY_STALE_AFTER: Duration = Duration::from_secs(30);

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
    /// How long ago `L` took its last sample, the start trial's seed
    /// included; `None` when it has taken none.
    pub latency_age: Option<Duration>,
    /// `H`; `None` until a tile has been handed off, and counted as zero
    /// until then.
    pub handoff: Option<Duration>,
    /// How long ago `H` took its last sample; `None` when it has taken
    /// none, which is not a stale `H`.
    pub handoff_age: Option<Duration>,
    /// `P`.
    pub period: Option<Duration>,
    /// Tiles routed to it and not yet taken, by lane (`GpuLane::index`).
    pub waiting: [usize; 2],
    /// Tiles begun and not finished.
    pub in_flight: usize,
}

impl GpuView {
    /// Tiles a tile of `lane` waits behind: the waiting tiles of the lanes
    /// it waits for, and the tiles in flight.
    pub fn ahead(&self, lane: GpuLane) -> usize {
        let waiting: usize = match lane {
            GpuLane::Demand => self.waiting[GpuLane::Demand.index()],
            GpuLane::Prefetch => self.waiting.iter().sum(),
        };
        waiting + self.in_flight
    }

    /// `L + H + P x ahead`; `None` without `L` and `P`. `H` without a
    /// sample counts as zero.
    pub fn expected_finish(&self, lane: GpuLane) -> Option<Duration> {
        let (latency, period) = (self.latency?, self.period?);
        let ahead = u32::try_from(self.ahead(lane)).unwrap_or(u32::MAX);
        Some(
            latency
                .saturating_add(self.handoff.unwrap_or_default())
                .saturating_add(period.saturating_mul(ahead)),
        )
    }

    /// Whether `L` or `H` has gone [`LATENCY_STALE_AFTER`] without a
    /// sample. A figure that has never had one is not stale.
    pub fn latency_or_handoff_is_stale(&self) -> bool {
        [self.latency_age, self.handoff_age]
            .into_iter()
            .flatten()
            .any(|age| age >= LATENCY_STALE_AFTER)
    }

    /// Whether a demand tile is sent here for a sample of a stale `L` or
    /// `H`: nothing is ahead of it, so it is the lone tile both are taken
    /// from, and at most one such tile is out at a time.
    fn wants_a_sample_of_l_or_h(&self) -> bool {
        self.latency_or_handoff_is_stale() && self.ahead(GpuLane::Demand) == 0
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

    /// The outcome of a tile sent to a GPU, by how that GPU's channel ended
    /// it (`GpuEncoderChannel::send_tile` and `moved_at_the_send`). The one
    /// statement of how the routing records and a lane's `GPU encode
    /// sample` counters correspond: the channel counts each end as it
    /// decides it, and the record is made from the same end.
    ///
    /// | The tile's end | Record | The lane's counter |
    /// |---|---|---|
    /// | Encoded on the GPU | `Gpu` | a tile |
    /// | The CPU's, moved at the send | `CpuSooner` | `rerouted` |
    /// | The CPU's, handed back | `CpuFallback` | `fallback` |
    /// | GPU failed before the tile was assembled | `CpuFallback` | `fallback` |
    /// | Cancelled, or failed | none | `cancelled`, `failed` |
    ///
    /// A record is made once the tile is encoded, so a handed-back tile
    /// whose CPU encode fails is a `fallback` with no record. The tile of
    /// the fourth row has no [`TileEnd`]: it ended in the wait for its turn
    /// to be assembled (`GpuEncoderChannel::wait_to_assemble`, a prefetch
    /// tile's, #532), which counted it, and its caller makes the record
    /// once the CPU has built it from its chunks.
    pub fn of(end: &TileEnd) -> Option<Self> {
        match end {
            TileEnd::Encoded(_) => Some(Self::Gpu),
            TileEnd::Cpu {
                why: CpuWhy::Sooner,
                ..
            } => Some(Self::CpuSooner),
            TileEnd::Cpu {
                why: CpuWhy::HandedBack(_),
                ..
            } => Some(Self::CpuFallback),
            TileEnd::Cancelled => None,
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
///   `C`. While `C` is not known yet (before the CPU's first sample) the
///   soonest ready GPU takes the tile only when nothing is ahead of it: a
///   start-up burst is not queued on one GPU. Failing that, the soonest
///   ready GPU whose `L` or `H` is stale and which has nothing ahead of it
///   takes the tile, for a sample of `L` and `H`. Else the CPU, whose tiles
///   give `C` its samples.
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
    let ready = || {
        view.gpus
            .iter()
            .enumerate()
            .filter(|(_, g)| g.healthy && g.ready)
            .filter_map(|(i, g)| g.expected_finish(lane).map(|finish| (finish, i)))
    };
    let soonest = ready().min();
    match (view.mode, lane, soonest) {
        (RouteMode::Forced, _, Some((_, gpu))) => Route::Gpu(gpu),
        (RouteMode::Forced, _, None) => Route::Gpu(first_healthy),
        (RouteMode::Auto, GpuLane::Prefetch, Some((_, gpu))) => Route::Gpu(gpu),
        (RouteMode::Auto, GpuLane::Prefetch, None) => Route::Cpu(Outcome::CpuSooner),
        (RouteMode::Auto, GpuLane::Demand, soonest) => {
            let sooner = soonest.filter(|&(finish, gpu)| match view.cpu {
                Some(cpu) => finish < cpu,
                None => view.gpus[gpu].ahead(lane) == 0,
            });
            let to_sample = || {
                ready()
                    .filter(|&(_, gpu)| view.gpus[gpu].wants_a_sample_of_l_or_h())
                    .min()
            };
            match sooner.or_else(to_sample) {
                Some((_, gpu)) => Route::Gpu(gpu),
                None => Route::Cpu(Outcome::CpuSooner),
            }
        }
    }
}

/// Whether the check at the send judges a tile of `lane` under `mode`:
/// only an `auto` demand tile. Every other tile stays where it was routed
/// ([`still_sooner`] answers `true` for it without reading the figures).
pub fn checked_at_the_send(mode: RouteMode, lane: GpuLane) -> bool {
    mode == RouteMode::Auto && lane == GpuLane::Demand
}

/// At the send, after the image is assembled: whether a tile routed to
/// `gpu` still goes there. `before` is the tiles routed to that GPU before
/// this one and not yet taken, by lane (`GpuLane::index`): they stand in
/// for the view's `waiting`, which also counts this tile and those decided
/// after it, none of them ahead of it.
///
/// Only an `auto` demand tile is checked again. It stays when the GPU's
/// expected finish still beats `C`; with `C` unknown, or with `L` or `H`
/// stale, when nothing is ahead of it (as `route` sends it). An unhealthy
/// GPU is left to the send, which hands the tile back as a failure.
pub fn still_sooner(
    view: &ScheduleView<'_>,
    lane: GpuLane,
    gpu: usize,
    before: [usize; 2],
) -> bool {
    let Some(g) = view.gpus.get(gpu) else {
        return false;
    };
    if !checked_at_the_send(view.mode, lane) || !g.healthy {
        return true;
    }
    let g = GpuView {
        waiting: before,
        ..*g
    };
    match (g.expected_finish(lane), view.cpu) {
        (Some(finish), Some(cpu)) => finish < cpu || g.wants_a_sample_of_l_or_h(),
        (_, None) => g.ahead(lane) == 0,
        (None, Some(_)) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The join of a tile's end on a GPU's channel with its routing record,
    /// stated once: encoded is the GPU's tile, moved at the send is
    /// `CpuSooner` (the lane's `rerouted`), handed back is `CpuFallback`
    /// (its `fallback`), and a cancelled tile has no record. Catches: a
    /// hand-back recorded as a reroute, or a cancel recorded as a tile.
    #[test]
    fn a_tile_is_recorded_by_how_its_channel_ended_it() {
        let image = || image::RgbaImage::new(4, 4);
        for (end, record) in [
            (TileEnd::Encoded(vec![0; 8]), Some(Outcome::Gpu)),
            (
                TileEnd::Cpu {
                    image: image(),
                    why: CpuWhy::Sooner,
                },
                Some(Outcome::CpuSooner),
            ),
            (
                TileEnd::Cpu {
                    image: image(),
                    why: CpuWhy::HandedBack("the GPU failed".to_string()),
                },
                Some(Outcome::CpuFallback),
            ),
            (TileEnd::Cancelled, None),
        ] {
            assert_eq!(Outcome::of(&end), record, "{end:?}");
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A healthy, ready GPU with `L` and `P` in ms and `waiting` demand
    /// tiles, nothing in flight, `L` sampled just now and no `H` yet.
    fn gpu(latency: u64, period: u64, waiting: usize) -> GpuView {
        GpuView {
            healthy: true,
            ready: true,
            latency: Some(ms(latency)),
            latency_age: Some(Duration::ZERO),
            handoff: None,
            handoff_age: None,
            period: Some(ms(period)),
            waiting: [waiting, 0],
            in_flight: 0,
        }
    }

    /// `gpu` with `H` in ms, sampled just now.
    fn handing_off(handoff: u64, gpu: GpuView) -> GpuView {
        GpuView {
            handoff: Some(ms(handoff)),
            handoff_age: Some(Duration::ZERO),
            ..gpu
        }
    }

    /// `gpu` with `H` last sampled `secs` seconds ago.
    fn handed_off_ago(secs: u64, gpu: GpuView) -> GpuView {
        GpuView {
            handoff_age: Some(Duration::from_secs(secs)),
            ..gpu
        }
    }

    /// `gpu` with `L` last sampled `secs` seconds ago.
    fn sampled_ago(secs: u64, gpu: GpuView) -> GpuView {
        GpuView {
            latency_age: Some(Duration::from_secs(secs)),
            ..gpu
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
            view.ahead(GpuLane::Demand),
            3,
            "demand waits for no queued prefetch tile"
        );
        assert_eq!(view.ahead(GpuLane::Prefetch), 6);
        assert_eq!(view.expected_finish(GpuLane::Demand), Some(ms(40)));
        assert_eq!(GpuView::default().expected_finish(GpuLane::Demand), None);
    }

    /// A3: the GPU's side carries the caller's write and hand-off, `H`,
    /// once: it is not a per-tile-ahead cost, and without a sample it is
    /// zero.
    #[test]
    fn the_expected_finish_adds_the_hand_off_once() {
        let view = GpuView {
            waiting: [2, 0],
            ..handing_off(7, gpu(10, 10, 0))
        };
        assert_eq!(view.expected_finish(GpuLane::Demand), Some(ms(37)));
        assert_eq!(
            handing_off(7, gpu(10, 10, 0)).expected_finish(GpuLane::Demand),
            Some(ms(17))
        );
        assert_eq!(
            gpu(10, 10, 0).expected_finish(GpuLane::Demand),
            Some(ms(10)),
            "no sample yet: zero"
        );
        let no_figures = GpuView {
            handoff: Some(ms(7)),
            ..GpuView::default()
        };
        assert_eq!(
            no_figures.expected_finish(GpuLane::Demand),
            None,
            "H alone is no estimate"
        );
    }

    /// A3: the three-leg flight's figures. The worker's 17 ms for a lone
    /// tile beat a CPU at 22 ms, but the tile reached the worker 7 ms after
    /// its slot was granted: 24 ms on the GPU against 22 on the CPU.
    /// Catches: `L` alone compared with `C`.
    #[test]
    fn the_hand_off_moves_a_borderline_demand_tile_to_the_cpu() {
        assert_eq!(
            route(&auto(22, &[gpu(17, 17, 0)]), GpuLane::Demand),
            Route::Gpu(0),
            "by the worker's time alone the GPU is sooner"
        );
        assert_eq!(
            route(
                &auto(22, &[handing_off(7, gpu(17, 17, 0))]),
                GpuLane::Demand
            ),
            Route::Cpu(Outcome::CpuSooner),
            "17 + 7 does not beat 22"
        );
        assert_eq!(
            route(
                &auto(33, &[handing_off(7, gpu(17, 17, 0))]),
                GpuLane::Demand
            ),
            Route::Gpu(0),
            "17 + 7 beats 33"
        );
        assert!(!still_sooner(
            &auto(22, &[handing_off(7, gpu(17, 17, 1))]),
            GpuLane::Demand,
            0,
            [0, 0]
        ));
        assert!(still_sooner(
            &auto(33, &[handing_off(7, gpu(17, 17, 1))]),
            GpuLane::Demand,
            0,
            [0, 0]
        ));
    }

    /// `H` is part of each GPU's finish, so it chooses between GPUs too.
    #[test]
    fn the_hand_off_counts_in_choosing_the_soonest_gpu() {
        let gpus = [handing_off(9, gpu(10, 10, 0)), gpu(15, 15, 0)];
        assert_eq!(route(&auto(40, &gpus), GpuLane::Demand), Route::Gpu(1));
        assert_eq!(route(&auto(40, &gpus), GpuLane::Prefetch), Route::Gpu(1));
    }

    /// A4: `L` at or above `C` keeps demand tiles off the GPU, and only the
    /// GPU's own tiles sample `L`. After 30 s without a sample one demand
    /// tile goes there with nothing ahead of it; a fresh `L` is believed.
    /// Catches: an `L` that can never come back down.
    #[test]
    fn a_stale_latency_above_c_sends_one_demand_tile_to_sample_it() {
        assert_eq!(
            route(
                &auto(40, &[sampled_ago(29, gpu(50, 50, 0))]),
                GpuLane::Demand
            ),
            Route::Cpu(Outcome::CpuSooner),
            "sampled 29 s ago: believed"
        );
        assert_eq!(
            route(&auto(40, &[gpu(50, 50, 0)]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuSooner),
            "sampled just now: believed"
        );
        assert_eq!(
            route(
                &auto(40, &[sampled_ago(30, gpu(50, 50, 0))]),
                GpuLane::Demand
            ),
            Route::Gpu(0),
            "30 s without a sample"
        );
        assert_eq!(
            route(
                &auto(40, &[sampled_ago(3600, gpu(50, 50, 0))]),
                GpuLane::Demand
            ),
            Route::Gpu(0)
        );
    }

    /// `H` goes stale as `L` does: an `H` too high keeps demand tiles off
    /// the GPU, and only demand tiles sample it. With `L` kept fresh by
    /// prefetch tiles, an `H` with no sample for 30 s sends one demand tile
    /// there, nothing ahead of it. The flight's figures: `C` 33 ms, `L` 17
    /// ms, `H` 64.8 ms after one 300 ms hand-off.
    /// Catches: the sampling rule reading `L`'s age alone.
    #[test]
    fn a_stale_hand_off_that_keeps_demand_off_sends_one_tile_to_sample_it() {
        let locked_out = handing_off(65, gpu(17, 17, 0));
        assert_eq!(
            route(&auto(33, &[locked_out]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuSooner),
            "both sampled just now: believed"
        );
        assert_eq!(
            route(
                &auto(33, &[handed_off_ago(29, locked_out)]),
                GpuLane::Demand
            ),
            Route::Cpu(Outcome::CpuSooner),
            "H sampled 29 s ago: believed"
        );
        assert_eq!(
            route(
                &auto(33, &[handed_off_ago(30, locked_out)]),
                GpuLane::Demand
            ),
            Route::Gpu(0),
            "a fresh L and an H 30 s without a sample"
        );
        assert_eq!(
            route(
                &auto(33, &[handed_off_ago(30, gpu(17, 17, 1))]),
                GpuLane::Demand
            ),
            Route::Cpu(Outcome::CpuSooner),
            "the sampling tile is a lone one"
        );
    }

    /// A stale `L` is sampled whatever `H`'s age: a fresh `H` does not
    /// make a stale `L` trusted.
    #[test]
    fn a_stale_latency_is_sampled_beside_a_fresh_hand_off() {
        let stale_l = sampled_ago(30, handing_off(20, gpu(50, 50, 0)));
        assert_eq!(route(&auto(40, &[stale_l]), GpuLane::Demand), Route::Gpu(0));
    }

    /// An `H` that has never had a sample is not a stale one: it counts as
    /// zero, and its first sample will be taken as it is.
    #[test]
    fn an_unsampled_hand_off_sends_no_tile_to_sample_it() {
        let never = gpu(50, 50, 0);
        assert_eq!((never.handoff, never.handoff_age), (None, None));
        assert_eq!(
            route(&auto(40, &[never]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuSooner)
        );
        assert!(!still_sooner(
            &auto(40, &[never]),
            GpuLane::Demand,
            0,
            [0, 0]
        ));
    }

    /// The tile sent to sample a stale `H` is kept at the send while
    /// nothing is ahead of it and `H` has had no sample meanwhile, as the
    /// one sent for a stale `L` is.
    #[test]
    fn the_check_at_the_send_keeps_the_tile_sent_to_sample_a_stale_hand_off() {
        let stale = [handed_off_ago(60, handing_off(65, gpu(17, 17, 1)))];
        assert!(still_sooner(&auto(33, &stale), GpuLane::Demand, 0, [0, 0]));
        assert!(
            !still_sooner(&auto(33, &stale), GpuLane::Demand, 0, [1, 0]),
            "a tile ahead of it: no lone sample"
        );
        let sampled_meanwhile = [handing_off(65, gpu(17, 17, 1))];
        assert!(
            !still_sooner(&auto(33, &sampled_meanwhile), GpuLane::Demand, 0, [0, 0]),
            "another tile sampled H, which still does not beat C"
        );
    }

    /// The sampling tile is a lone tile, as `L`'s samples are, and one at a
    /// time: with a tile waiting or in flight the GPU's figure stands.
    #[test]
    fn a_stale_latency_is_not_sampled_with_something_ahead() {
        assert_eq!(
            route(
                &auto(40, &[sampled_ago(60, gpu(50, 50, 1))]),
                GpuLane::Demand
            ),
            Route::Cpu(Outcome::CpuSooner),
            "the tile sent to sample it is still waiting"
        );
        let in_flight = GpuView {
            in_flight: 1,
            ..sampled_ago(60, gpu(50, 50, 0))
        };
        assert_eq!(
            route(&auto(40, &[in_flight]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuSooner)
        );
        let prefetch_queued = GpuView {
            waiting: [0, 3],
            ..sampled_ago(60, gpu(50, 50, 0))
        };
        assert_eq!(
            route(&auto(40, &[prefetch_queued]), GpuLane::Demand),
            Route::Gpu(0),
            "queued prefetch tiles are not ahead of a demand tile"
        );
    }

    /// Staleness changes nothing where `L` is not what keeps the tile off:
    /// a failed or starting GPU, a GPU that is sooner anyway, a forced
    /// route, a prefetch tile.
    #[test]
    fn a_stale_latency_changes_nothing_else() {
        let stale = sampled_ago(60, gpu(50, 50, 0));
        let failed = GpuView {
            healthy: false,
            ..stale
        };
        let starting = GpuView {
            ready: false,
            ..stale
        };
        assert_eq!(
            route(&auto(40, &[failed]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuFallback)
        );
        assert_eq!(
            route(&auto(40, &[starting]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuSooner)
        );
        assert_eq!(
            route(&auto(40, &[stale, gpu(10, 10, 0)]), GpuLane::Demand),
            Route::Gpu(1),
            "a GPU that beats C takes the tile before a stale one"
        );
        assert_eq!(
            route(&auto(40, &[gpu(45, 45, 0), stale]), GpuLane::Demand),
            Route::Gpu(1),
            "the stale GPU, not the sooner fresh one that does not beat C"
        );
        let both = [sampled_ago(60, gpu(60, 60, 0)), stale];
        assert_eq!(
            route(&auto(40, &both), GpuLane::Demand),
            Route::Gpu(1),
            "of two stale GPUs, the sooner"
        );
        assert_eq!(
            route(&auto(40, &[stale]), GpuLane::Prefetch),
            Route::Gpu(0),
            "prefetch goes to the GPU as before"
        );
        let never = GpuView {
            latency_age: None,
            ..gpu(50, 50, 0)
        };
        assert_eq!(
            route(&auto(40, &[never]), GpuLane::Demand),
            Route::Cpu(Outcome::CpuSooner),
            "no sample time is not a stale one"
        );
    }

    /// The tile sent to sample a stale `L` is not turned back at the send,
    /// where `L` still does not beat `C`: it stays while nothing is ahead
    /// of it and `L` has had no sample meanwhile.
    #[test]
    fn the_check_at_the_send_keeps_the_tile_sent_to_sample_a_stale_latency() {
        let stale = [sampled_ago(60, gpu(50, 50, 1))];
        assert!(still_sooner(&auto(40, &stale), GpuLane::Demand, 0, [0, 0]));
        assert!(
            !still_sooner(&auto(40, &stale), GpuLane::Demand, 0, [1, 0]),
            "a tile ahead of it: no lone sample"
        );
        let overtaken = [GpuView {
            in_flight: 1,
            ..stale[0]
        }];
        assert!(!still_sooner(
            &auto(40, &overtaken),
            GpuLane::Demand,
            0,
            [0, 0]
        ));
        let sampled_meanwhile = [gpu(50, 50, 1)];
        assert!(
            !still_sooner(&auto(40, &sampled_meanwhile), GpuLane::Demand, 0, [0, 0]),
            "another tile sampled L, which still does not beat C"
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
        let gpus = [gpu(10, 10, 2)];
        assert!(still_sooner(&no_c(&gpus), GpuLane::Demand, 0, [0, 0]));
        assert!(!still_sooner(&no_c(&gpus), GpuLane::Demand, 0, [1, 0]));
    }

    /// B7: the view's waiting count holds this tile and the tiles decided
    /// after it; only those decided before it are ahead of it. A 4 ms GPU
    /// with a 6 ms `P` against a 25 ms CPU takes four of a burst (4, 10, 16
    /// and 22 ms; a fifth would finish at 28); the first of them, at the
    /// send, has the other three behind it, and a tile with four decided
    /// before it is turned back.
    /// Catches: every waiting tile but its own counted as ahead.
    #[test]
    fn tiles_decided_later_do_not_turn_a_routed_tile_back_at_the_send() {
        let burst = [gpu(4, 6, 5)];
        assert!(
            still_sooner(&auto(25, &burst), GpuLane::Demand, 0, [0, 0]),
            "the first of the burst: 4 + 6 x 0"
        );
        assert!(
            still_sooner(&auto(25, &burst), GpuLane::Demand, 0, [3, 0]),
            "the fourth: 4 + 6 x 3 = 22"
        );
        assert!(
            !still_sooner(&auto(25, &burst), GpuLane::Demand, 0, [4, 0]),
            "four decided before it: 4 + 6 x 4 = 28"
        );
        assert!(
            still_sooner(&auto(25, &burst), GpuLane::Demand, 0, [0, 9]),
            "prefetch tiles decided before a demand tile are not ahead of it"
        );
    }

    /// Only an `auto` demand tile is judged at the send; the scheduler
    /// skips the count of the tiles before any other.
    #[test]
    fn only_an_auto_demand_tile_is_checked_at_the_send() {
        assert!(checked_at_the_send(RouteMode::Auto, GpuLane::Demand));
        assert!(!checked_at_the_send(RouteMode::Auto, GpuLane::Prefetch));
        assert!(!checked_at_the_send(RouteMode::Forced, GpuLane::Demand));
        assert!(!checked_at_the_send(RouteMode::Forced, GpuLane::Prefetch));
    }

    /// A tile in flight is ahead of the tile at the send whenever it was
    /// decided: the worker is on it.
    #[test]
    fn a_tile_in_flight_is_ahead_at_the_send() {
        let busy = [GpuView {
            in_flight: 2,
            ..gpu(10, 10, 1)
        }];
        assert!(!still_sooner(&auto(25, &busy), GpuLane::Demand, 0, [0, 0]));
        assert!(still_sooner(&auto(35, &busy), GpuLane::Demand, 0, [0, 0]));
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
    /// GPU stays there while what was ahead of it at the decision still is,
    /// and leaves when more is (a tile that overtook it is in flight too).
    #[test]
    fn the_check_at_the_send_agrees_with_the_route() {
        assert_eq!(
            route(&auto(25, &[gpu(10, 10, 1)]), GpuLane::Demand),
            Route::Gpu(0)
        );
        let reserved = [gpu(10, 10, 2)];
        assert!(
            still_sooner(&auto(25, &reserved), GpuLane::Demand, 0, [1, 0]),
            "10 + 10 x 1, its own place left out"
        );
        let overtaken = [GpuView {
            in_flight: 1,
            ..gpu(10, 10, 2)
        }];
        assert!(!still_sooner(
            &auto(25, &overtaken),
            GpuLane::Demand,
            0,
            [1, 0]
        ));
        assert!(
            !still_sooner(&auto(30, &overtaken), GpuLane::Demand, 0, [1, 0]),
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

    /// The check at the send is for `auto` demand tiles on a healthy GPU:
    /// three tiles before this one, at 10 + 10 x 3 = 40, no longer beat a
    /// CPU at 25, and every other tile stays where it was routed.
    #[test]
    fn the_check_at_the_send_is_for_auto_demand_tiles() {
        let gpus = [gpu(10, 10, 4)];
        assert!(
            still_sooner(&auto(25, &gpus), GpuLane::Demand, 0, [0, 0]),
            "10 + 0 beats 25"
        );
        assert!(!still_sooner(&auto(25, &gpus), GpuLane::Demand, 0, [3, 0]));
        let forced = ScheduleView {
            mode: RouteMode::Forced,
            ..auto(25, &gpus)
        };
        assert!(
            still_sooner(&forced, GpuLane::Demand, 0, [3, 0]),
            "gpu forces the GPU"
        );
        assert!(still_sooner(&auto(25, &gpus), GpuLane::Prefetch, 0, [3, 0]));
        let failed = [GpuView {
            healthy: false,
            ..gpu(10, 10, 4)
        }];
        assert!(
            still_sooner(&auto(25, &failed), GpuLane::Demand, 0, [3, 0]),
            "a failed GPU hands the tile back at the send"
        );
        assert!(
            !still_sooner(&auto(25, &gpus), GpuLane::Demand, 4, [0, 0]),
            "no such GPU"
        );
    }

    #[test]
    fn outcomes_index_their_arrays() {
        let indices: Vec<usize> = Outcome::ALL.iter().map(|o| o.index()).collect();
        assert_eq!(indices, vec![0, 1, 2]);
    }
}
