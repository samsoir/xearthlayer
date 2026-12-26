//! The frame-rate governor (#475): while X-Plane runs short of frames it
//! limits the rate prefetch tiles enter the prefetch lane, and lets go as
//! the frame rate recovers. Fixed constants, no settings.
//!
//! Short of frames is below [`FRAME_RATE_THRESHOLD`], 30 fps, unless the
//! limit has shown that it does not help: a simulator that stays below
//! 30 fps with prefetch held at its floor (VR, heavy scenery) runs at its
//! own rate, not at one prefetch costs it, and is judged against that from
//! then on (`FrameRateGovernor::threshold`).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{GovernorLight, GovernorStatus, Limit, Observation, PrefetchGovernor, DRIVER_PERIOD};

/// Below this, X-Plane is short of frames, unless it has shown a lower
/// rate of its own ([`FLOOR_HOLD`]).
pub const FRAME_RATE_THRESHOLD: u16 = 30;
/// Below the threshold this long without a break, it cuts; and again each
/// time as long.
pub const CUT_AFTER: Duration = Duration::from_secs(2);
/// With this much on the raise clock, it raises; and again each time. The
/// clock is the time at or above the threshold since the last cut or
/// raise, counted an observation at a time: each observation at or above
/// the threshold adds the time since the observation before it
/// ([`RAISE_CREDIT_CAP`] at most), whatever that one was, and an
/// observation below adds nothing. Also how long 30 fps or more must hold
/// without a break for X-Plane's own rate to be forgotten.
pub const RAISE_EVERY: Duration = Duration::from_secs(10);
/// The most one observation adds to the raise clock: two of the driver's
/// periods. An observation speaks for the time since the one before it,
/// which is one period; when the driver stalled (a suspended machine, a
/// starved runtime) nobody watched the frame rate in between, and without
/// a cap one observation after 10 s would be a raise in one step. Two
/// periods and not one, so that a tick the runtime delivers late is still
/// counted whole.
pub const RAISE_CREDIT_CAP: Duration = DRIVER_PERIOD.saturating_mul(2);
/// The admission rate over this long, while open, is the reference.
pub const REFERENCE_WINDOW: Duration = Duration::from_secs(10);
/// Each raise, as a share of the reference.
pub const RAISE_STEP: f64 = 0.10;
/// The lowest limit, as a share of the reference.
pub const FLOOR: f64 = 0.10;
/// At the floor this long with the frame rate still below the threshold,
/// the limit is not what holds X-Plane back: the frame rate it ran at
/// there when it was short of frames is its own. 30 s because the floor is
/// reached 8 s after the frame rate falls and a scene's worst passes in a
/// few seconds, so half a minute below with prefetch at a tenth is the
/// simulator and not a moment; and longer would keep prefetch at a tenth
/// for that long on every simulator that never reaches the threshold,
/// whose tiles then arrive on demand.
pub const FLOOR_HOLD: Duration = Duration::from_secs(30);
/// X-Plane is short of frames below this share of its own rate. A tenth
/// under it, so that the frame rate's own wander (a frame or two at
/// 25 fps) is not read as prefetch costing frames, while a fifth lost to
/// prefetch (25 fps to 20) is. The own rate is the mean of frame rates
/// below the threshold, so this share of it is always below the threshold
/// it was learned under: learning one always lowers the threshold, by a
/// tenth at least (and by a quarter at most, [`FLOOR_HOLD_STEP`]).
pub const OWN_RATE_MARGIN: f64 = 0.9;
/// The least one floor hold leaves of the threshold in use: it lowers it
/// by a quarter at most, whatever frame rate it saw. A stall (VRAM paging,
/// demand encoding at a boundary crossing: 5 fps, or 0, for half a minute
/// with the frame rate still trusted) would otherwise put the threshold at
/// the stall's own rate, and prefetch that costs the simulator half its
/// frames would never be limited again in a session that does not reach
/// 30 fps, where nothing forgets the own rate. So a stall costs one step,
/// and a simulator that really is slower is reached over two or three
/// holds (30, 22.5, 16.9, 12.7 fps), 30 s more at the floor for each.
pub const FLOOR_HOLD_STEP: f64 = 0.75;
/// Rates this close are equal: limits are sums of tenths.
const EPSILON: f64 = 1e-9;

/// `threshold` as the log messages name it, to a tenth of a frame: `30`
/// for the fixed one, so those messages read as they always have, and
/// `22.5` for nine tenths of 25 fps.
fn shown(threshold: f64) -> f64 {
    (threshold * 10.0).round() / 10.0
}

/// The time at the floor, and the frame rate X-Plane ran at there when it
/// was short of frames.
#[derive(Debug, Clone, Copy)]
struct FloorHold {
    /// When the limit reached the floor, or the last hold ended.
    since: Instant,
    /// The frame rates observed since that were below the threshold,
    /// summed, and how many.
    frames: u64,
    samples: u32,
}

impl FloorHold {
    fn starting(now: Instant) -> Self {
        Self {
            since: now,
            frames: 0,
            samples: 0,
        }
    }
}

/// A limit in force.
#[derive(Debug, Clone, Copy)]
struct Limiting {
    /// The session's high-water mark when it engaged: the highest rate,
    /// tiles a second, admitted over a full window while open.
    reference: f64,
    /// Tiles a second admitted now at most.
    limit: f64,
    /// The last cut or raise.
    changed_at: Instant,
    /// Tiles admitted since `changed_at`: the rate prefetch actually runs at.
    admitted: u64,
    /// The raise clock: for each observation at or above the threshold
    /// since the last cut or raise, the time since the observation before
    /// it ([`RAISE_CREDIT_CAP`] at most). An observation below adds
    /// nothing, so a dip costs its own length; only a cut sets it back.
    above_for: Duration,
    /// While the limit is the floor.
    floor_hold: Option<FloorHold>,
}

impl Limiting {
    fn share(&self) -> f64 {
        self.limit / self.reference
    }

    fn at_floor(&self) -> bool {
        self.share() <= FLOOR + EPSILON
    }

    /// The limit is now `limit`: the raise clock, the running rate and the
    /// wait for the next cut start again.
    fn change(&mut self, limit: f64, now: Instant) {
        self.limit = limit;
        self.changed_at = now;
        self.admitted = 0;
        self.above_for = Duration::ZERO;
    }
}

/// Limits prefetch while X-Plane runs below the threshold (spec,
/// "Frame-rate governor").
///
/// **The reference** is the session's high-water mark: the highest
/// admission rate over any full [`REFERENCE_WINDOW`] measured while open,
/// kept for the session (a pause, a scene load, an untrusted tick or a
/// reopen does not forget it, and a higher window raises it; it never
/// falls). A window begins at an admission: the time before prefetch ran is
/// no part of one, the idle time after it is. Before one full window has
/// been measured it does not cut. The mark counts admissions, which
/// include the tiles the lane's cached-tile probe then finds cached: the
/// limit meters admissions too (the executor's token bucket), so the
/// reference and the limit are in the same unit.
///
/// **Cuts.** Below the threshold for [`CUT_AFTER`] without a break, it
/// halves the reference, then every [`CUT_AFTER`] while still below halves
/// the rate prefetch ran at, never below [`FLOOR`] of the reference.
///
/// **Raises.** Each [`RAISE_EVERY`] at or above the threshold, counted in
/// all since the last cut or raise, it raises by [`RAISE_STEP`] of the
/// reference, and opens on reaching or passing it. Every observation at or
/// above the threshold counts for the time since the one before it, so a
/// dip too short to cut costs its own length and no more, and a frame rate
/// alternating about the threshold earns the share of the time it spends
/// at or above it.
///
/// **The threshold** is [`FRAME_RATE_THRESHOLD`], until the limit has
/// shown that it does not help: at the floor for [`FLOOR_HOLD`] with the
/// frame rate still below the threshold, the mean of the frame rates seen
/// there that were below the threshold is X-Plane's own rate, what it
/// manages when it is short of frames with prefetch at its floor (the
/// observations at or above the threshold are not short of frames, and
/// are left out), and the threshold is [`OWN_RATE_MARGIN`] of it. One
/// hold lowers the threshold by a quarter at most ([`FLOOR_HOLD_STEP`]):
/// when the mean asks for more, the own rate recorded is the one that
/// gives three quarters of the threshold in use, and the next hold takes
/// the next step. So the limit steps back up, and is cut again only when
/// prefetch takes the simulator below what it manages without prefetch.
/// The own rate is kept across untrusted periods and while open, learned
/// downward by another floor hold (never upward: see `hold_at_floor`),
/// and forgotten when the frame rate holds [`FRAME_RATE_THRESHOLD`] or
/// more for [`RAISE_EVERY`].
///
/// An untrusted or missing frame rate opens it at once.
#[derive(Debug, Default)]
pub struct FrameRateGovernor {
    /// While open: each observation's time and tiles admitted, from the
    /// observation before the window's first admission (its own tiles came
    /// before the window began), [`REFERENCE_WINDOW`] at most.
    window: VecDeque<(Instant, u64)>,
    /// The highest admission rate over a full window while open, tiles a
    /// second, kept for the session.
    high_water: Option<f64>,
    /// The frame rate X-Plane ran at when short of frames with prefetch at
    /// the floor, once a floor hold has shown one.
    own_rate: Option<f64>,
    /// Since when the frame rate has been below the threshold.
    below_since: Option<Instant>,
    /// The last trusted observation: the time since it is what the next
    /// one at or above the threshold adds to the raise clock.
    seen_at: Option<Instant>,
    /// Since when the frame rate has been [`FRAME_RATE_THRESHOLD`] or more.
    full_rate_since: Option<Instant>,
    limiting: Option<Limiting>,
    /// Reading a trusted frame rate.
    active: bool,
}

impl FrameRateGovernor {
    /// Open and waiting for a frame rate.
    pub fn new() -> Self {
        Self::default()
    }

    /// The frame rate below which X-Plane is short of frames now:
    /// [`FRAME_RATE_THRESHOLD`], or [`OWN_RATE_MARGIN`] of its own rate
    /// once it has shown a lower one. The one statement of it: the cut,
    /// the raise, the floor hold and the log read it here.
    fn threshold(&self) -> f64 {
        let fixed = f64::from(FRAME_RATE_THRESHOLD);
        self.own_rate
            .map_or(fixed, |own| (own * OWN_RATE_MARGIN).min(fixed))
    }

    /// Tiles a second admitted over the window, `None` until it spans a
    /// full [`REFERENCE_WINDOW`]. The first observation's tiles came before
    /// the window began.
    fn full_window_rate(&self) -> Option<f64> {
        let (first, last) = (self.window.front()?, self.window.back()?);
        let span = last.0.saturating_duration_since(first.0);
        let admitted: u64 = self.window.iter().skip(1).map(|(_, n)| n).sum();
        (span >= REFERENCE_WINDOW).then(|| admitted as f64 / span.as_secs_f64())
    }

    /// Adds an observation to the window and drops what is no longer part
    /// of one: observations older than [`REFERENCE_WINDOW`], then those
    /// before the first admission left, so that a window begins at an
    /// admission. Without the second, a window measured as prefetch starts
    /// after idle time is mostly that idle time, and a reference taken
    /// from it puts the limit near zero.
    fn slide_window(&mut self, now: Instant, admitted: u64) {
        self.window.push_back((now, admitted));
        while self
            .window
            .get(1)
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= REFERENCE_WINDOW)
        {
            self.window.pop_front();
        }
        while self.window.get(1).is_some_and(|(_, tiles)| *tiles == 0) {
            self.window.pop_front();
        }
    }

    /// Open again. The measurement starts afresh; the high-water mark and
    /// the own rate stay.
    fn open(&mut self) {
        self.limiting = None;
        self.window.clear();
    }

    /// [`FRAME_RATE_THRESHOLD`] or more for [`RAISE_EVERY`] without a
    /// break: X-Plane manages it after all, and its own rate is forgotten.
    fn forget_own_rate_at_full_rate(&mut self, now: Instant, fps: u16) {
        if fps < FRAME_RATE_THRESHOLD {
            self.full_rate_since = None;
            return;
        }
        let since = *self.full_rate_since.get_or_insert(now);
        if now.saturating_duration_since(since) < RAISE_EVERY {
            return;
        }
        if let Some(own_rate) = self.own_rate.take() {
            tracing::info!(
                frame_rate = fps,
                own_rate,
                threshold = shown(self.threshold()),
                "Prefetch governor: X-Plane holds {FRAME_RATE_THRESHOLD} fps or more, its own rate is forgotten"
            );
        }
    }

    /// Whether `fps` is below the threshold, and the time it adds to the
    /// raise clock: none when it is below, else the time since the last
    /// trusted observation, whatever that one was, [`RAISE_CREDIT_CAP`] at
    /// most.
    fn judge(&mut self, now: Instant, fps: u16) -> (bool, Duration) {
        let since_last = self
            .seen_at
            .replace(now)
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
            .min(RAISE_CREDIT_CAP);
        if f64::from(fps) < self.threshold() {
            self.below_since.get_or_insert(now);
            return (true, Duration::ZERO);
        }
        self.below_since = None;
        (false, since_last)
    }

    /// While open: measure the window, raise the high-water mark if it is
    /// beaten, and, below the threshold for [`CUT_AFTER`] with a mark above
    /// zero, make the first cut, to half the reference.
    fn measure_and_engage(&mut self, now: Instant, fps: u16, admitted: u64) {
        self.slide_window(now, admitted);
        if let Some(rate) = self.full_window_rate() {
            if self.high_water.is_none_or(|mark| rate > mark) {
                self.high_water = Some(rate);
            }
        }
        let long_enough = self
            .below_since
            .is_some_and(|since| now.saturating_duration_since(since) >= CUT_AFTER);
        let Some(reference) = self.high_water.filter(|r| *r > 0.0) else {
            return;
        };
        if !long_enough {
            return;
        }
        let limit = (reference / 2.0).max(reference * FLOOR);
        let threshold = shown(self.threshold());
        tracing::info!(
            frame_rate = fps,
            limit,
            reference,
            threshold,
            "Prefetch governor engaged: X-Plane below {threshold} fps, prefetch limited"
        );
        self.limiting = Some(Limiting {
            reference,
            limit,
            changed_at: now,
            admitted: 0,
            above_for: Duration::ZERO,
            floor_hold: None,
        });
        self.window.clear();
    }

    /// While limiting and below the threshold: after [`CUT_AFTER`] below
    /// without a break, and as long since the last cut or raise, halve the
    /// rate prefetch ran at. A cut that lowers nothing (the limit at the
    /// floor already, or prefetch running at twice the limit) is a cut all
    /// the same: the raise clock starts again.
    fn cut(&self, limiting: &mut Limiting, below_since: Instant, now: Instant, fps: u16) {
        if now.saturating_duration_since(below_since.max(limiting.changed_at)) < CUT_AFTER {
            return;
        }
        // At least CUT_AFTER since the last change: never a zero span.
        let span = now
            .saturating_duration_since(limiting.changed_at)
            .as_secs_f64();
        let running = limiting.admitted as f64 / span;
        let limit = (running / 2.0)
            .min(limiting.limit)
            .max(limiting.reference * FLOOR);
        if limit < limiting.limit - EPSILON {
            let threshold = shown(self.threshold());
            tracing::info!(
                frame_rate = fps,
                limit,
                reference = limiting.reference,
                threshold,
                "Prefetch governor: still below {threshold} fps, prefetch limited further"
            );
        }
        limiting.change(limit, now);
    }

    /// While limiting and at or above the threshold: `above_for` more on
    /// the raise clock, and at [`RAISE_EVERY`] a raise. `false` when the
    /// raise reaches the reference: open.
    fn raise(&self, limiting: &mut Limiting, above_for: Duration, now: Instant, fps: u16) -> bool {
        limiting.above_for += above_for;
        if limiting.above_for < RAISE_EVERY {
            return true;
        }
        let raised = limiting.limit + limiting.reference * RAISE_STEP;
        if raised >= limiting.reference * (1.0 - EPSILON) {
            let threshold = shown(self.threshold());
            tracing::info!(
                frame_rate = fps,
                reference = limiting.reference,
                threshold,
                "Prefetch governor: X-Plane at {threshold} fps or more, prefetch open again"
            );
            return false;
        }
        tracing::debug!(
            frame_rate = fps,
            limit = raised,
            reference = limiting.reference,
            "Prefetch governor: raised"
        );
        limiting.change(raised, now);
        true
    }

    /// The floor hold: while the limit is the floor, the frame rates below
    /// the threshold seen there; and on the first observation below the
    /// threshold once it has been there [`FLOOR_HOLD`], their mean is
    /// X-Plane's own rate, unless that takes more than a quarter off the
    /// threshold ([`FLOOR_HOLD_STEP`]): then the own rate is the one that
    /// leaves three quarters of it. Then the hold starts again.
    ///
    /// The hold ends on an observation below the threshold, which is in
    /// the mean: never a mean over nothing. And every frame rate in the
    /// mean was below the threshold in use when it was seen, which cannot
    /// have fallen since (it falls only here, where the hold starts again;
    /// forgetting the own rate raises it), so the mean is below the
    /// threshold in use now, and so is the own rate that leaves three
    /// quarters of it (five sixths of the threshold). A hold therefore
    /// always lowers the threshold, between a tenth and a quarter: the own
    /// rate is learned downward only, with no check to make it so, and
    /// the threshold, a product of positive shares of 30 fps, never
    /// reaches zero.
    fn hold_at_floor(&mut self, limiting: &mut Limiting, below: bool, now: Instant, fps: u16) {
        if !limiting.at_floor() {
            limiting.floor_hold = None;
            return;
        }
        let Some(hold) = limiting.floor_hold.as_mut() else {
            limiting.floor_hold = Some(FloorHold::starting(now));
            return;
        };
        if !below {
            return;
        }
        hold.frames += u64::from(fps);
        hold.samples += 1;
        if now.saturating_duration_since(hold.since) < FLOOR_HOLD {
            return;
        }
        let seen = hold.frames as f64 / f64::from(hold.samples);
        limiting.floor_hold = Some(FloorHold::starting(now));
        // The mean itself when it keeps to the step (and on a tie, where
        // both give the same threshold), so that a simulator steady at
        // 25 fps has an own rate of exactly 25.
        let least = self.threshold() * FLOOR_HOLD_STEP;
        let own_rate = if seen * OWN_RATE_MARGIN >= least {
            seen
        } else {
            least / OWN_RATE_MARGIN
        };
        debug_assert!(
            own_rate < self.threshold(),
            "the mean of rates below it, or five sixths of it"
        );
        self.own_rate = Some(own_rate);
        tracing::info!(
            frame_rate = fps,
            seen,
            own_rate,
            threshold = shown(self.threshold()),
            limit = limiting.limit,
            reference = limiting.reference,
            "Prefetch governor: X-Plane stays short of frames with prefetch at its floor, the frame rate there is taken as its own"
        );
    }

    /// The limit in force.
    fn limit(&self) -> Limit {
        self.limiting.map_or(Limit::Open, |limiting| {
            Limit::TilesPerSecond(limiting.limit)
        })
    }
}

impl PrefetchGovernor for FrameRateGovernor {
    fn name(&self) -> &'static str {
        "frame rate"
    }

    fn observe(&mut self, observation: &Observation) -> Limit {
        let now = observation.at;
        let Some(fps) = observation.frame_rate.filter(|_| observation.trusted) else {
            if let Some(limiting) = self.limiting {
                tracing::info!(
                    limit = limiting.limit,
                    reference = limiting.reference,
                    "Prefetch governor: no frame rate to trust, prefetch open again"
                );
            }
            self.open();
            self.below_since = None;
            self.seen_at = None;
            self.full_rate_since = None;
            self.active = false;
            return Limit::Open;
        };
        self.active = true;
        self.forget_own_rate_at_full_rate(now, fps);
        let (below, above_for) = self.judge(now, fps);
        let Some(mut limiting) = self.limiting else {
            self.measure_and_engage(now, fps, observation.admitted);
            return self.limit();
        };
        limiting.admitted += observation.admitted;
        if let Some(below_since) = self.below_since {
            self.cut(&mut limiting, below_since, now, fps);
        } else if !self.raise(&mut limiting, above_for, now, fps) {
            self.open();
            return Limit::Open;
        }
        self.hold_at_floor(&mut limiting, below, now, fps);
        self.limiting = Some(limiting);
        self.limit()
    }

    fn status(&self) -> GovernorStatus {
        if !self.active {
            return GovernorStatus::waiting();
        }
        match &self.limiting {
            None => GovernorStatus {
                light: GovernorLight::Green,
                ..GovernorStatus::default()
            },
            Some(limiting) => GovernorStatus {
                light: if limiting.at_floor() {
                    GovernorLight::Red
                } else {
                    GovernorLight::Yellow
                },
                limit: Some(limiting.limit),
                share: Some(limiting.share()),
                note: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefetch::governor::WAITING_NOTE;

    const TICK: Duration = Duration::from_millis(500);

    /// The governor on a fake clock, one observation every 500 ms as the
    /// driver makes them.
    struct Run {
        governor: FrameRateGovernor,
        t0: Instant,
        ticks: u32,
    }

    impl Run {
        fn new() -> Self {
            Self {
                governor: FrameRateGovernor::new(),
                t0: Instant::now(),
                ticks: 0,
            }
        }

        /// `n` ticks at a trusted `fps`, `admitted` prefetch tiles each;
        /// the last limit.
        fn ticks(&mut self, n: u32, fps: u16, admitted: u64) -> Limit {
            let mut limit = Limit::Open;
            for _ in 0..n {
                self.ticks += 1;
                let at = self.t0 + TICK * self.ticks;
                limit = self
                    .governor
                    .observe(&Observation::new(at, admitted).with_frame_rate(Some(fps), true));
            }
            limit
        }

        /// One tick with `frame_rate`, `trusted` or not.
        fn tick_with(&mut self, frame_rate: Option<u16>, trusted: bool) -> Limit {
            self.ticks += 1;
            let at = self.t0 + TICK * self.ticks;
            self.governor
                .observe(&Observation::new(at, 40).with_frame_rate(frame_rate, trusted))
        }

        fn status(&self) -> GovernorStatus {
            self.governor.status()
        }

        /// `n` ticks' time passes with no observation: a stalled driver.
        fn stall(&mut self, n: u32) {
            self.ticks += n;
        }

        /// Open at 60 fps for 10 s, admitting 40 tiles a tick (a reference
        /// of 80 tiles a second), then at `fps`, below 30, until it cuts:
        /// the cut comes on the fifth tick below (2 s after the first), at
        /// half the reference.
        fn engaged_at(fps: u16) -> Self {
            let mut run = Self::new();
            assert_eq!(run.ticks(20, 60, 40), Limit::Open);
            assert_eq!(run.ticks(4, fps, 40), Limit::Open, "below for 1.5 s");
            assert_eq!(run.ticks(1, fps, 40), Limit::TilesPerSecond(40.0));
            run
        }

        /// Engaged at 25 fps.
        fn engaged() -> Self {
            Self::engaged_at(25)
        }

        /// Engaged, then held at `fps` with prefetch running at its limit
        /// until the third cut lands on the floor, 8 tiles a second, 8 s
        /// after the frame rate fell.
        fn floored_at(fps: u16) -> Self {
            let mut run = Self::engaged_at(fps);
            assert_eq!(run.ticks(4, fps, 20), Limit::TilesPerSecond(20.0));
            assert_eq!(run.ticks(4, fps, 10), Limit::TilesPerSecond(10.0));
            assert_eq!(run.ticks(4, fps, 5), Limit::TilesPerSecond(8.0));
            assert_eq!(run.status().light, GovernorLight::Red);
            run
        }

        /// At the floor, at 25 fps.
        fn floored() -> Self {
            Self::floored_at(25)
        }

        /// At the floor for 30 s with X-Plane still at 25 fps: 25 fps is
        /// taken as its own rate on the 60th tick after the floor was
        /// reached, and the limit is still the floor on that tick. Nine
        /// tenths of 25 fps are 22.5, exactly the least a hold leaves of a
        /// threshold of 30 (`FLOOR_HOLD_STEP`): a tie, which keeps the
        /// mean as it is, with the same threshold either way.
        fn released_at_25() -> Self {
            let mut run = Self::floored();
            assert_eq!(run.ticks(59, 25, 4), Limit::TilesPerSecond(8.0));
            assert_eq!(run.governor.threshold(), 30.0, "29.5 s at the floor");
            assert_eq!(run.ticks(1, 25, 4), Limit::TilesPerSecond(8.0));
            assert_eq!(run.governor.threshold(), 22.5, "nine tenths of 25 fps");
            assert_eq!(run.governor.own_rate, Some(25.0), "the mean itself");
            run
        }

        /// Released at 25 fps, then raised a tenth of the reference every
        /// 10 s at 25 fps until it opens.
        fn reopened_at_25() -> Self {
            let mut run = Self::released_at_25();
            // Each tick at or above counts for the half second before it:
            // 10 s on the 20th.
            assert_eq!(run.ticks(19, 25, 4), Limit::TilesPerSecond(8.0));
            assert_eq!(run.ticks(1, 25, 4), Limit::TilesPerSecond(16.0));
            for expected in [24.0, 32.0, 40.0, 48.0, 56.0, 64.0, 72.0] {
                assert_eq!(run.ticks(19, 25, 4), Limit::TilesPerSecond(expected - 8.0));
                assert_eq!(run.ticks(1, 25, 4), Limit::TilesPerSecond(expected));
            }
            assert_eq!(run.ticks(19, 25, 4), Limit::TilesPerSecond(72.0));
            assert_eq!(run.ticks(1, 25, 4), Limit::Open, "80 is the reference");
            run
        }
    }

    /// The log names the threshold to a tenth of a frame, and the fixed
    /// one as it always has: `below 30 fps`.
    #[test]
    fn the_log_names_the_threshold_to_a_tenth() {
        assert_eq!(shown(30.0).to_string(), "30");
        assert_eq!(shown(25.0 * OWN_RATE_MARGIN).to_string(), "22.5");
        assert_eq!(shown(29.5 * OWN_RATE_MARGIN).to_string(), "26.6");
    }

    /// At 30 fps or more nothing happens, whatever prefetch admits. Catches:
    /// a threshold read as "30 or less".
    #[test]
    fn nothing_while_open_at_30_fps_or_more() {
        let mut run = Run::new();
        assert_eq!(run.ticks(60, 30, 40), Limit::Open);
        assert_eq!(run.ticks(60, 144, 40), Limit::Open);
        let status = run.status();
        assert_eq!(status.light, GovernorLight::Green);
        assert!(!status.is_limiting() && status.limit.is_none());
        assert_eq!(status.summary(), "active, open");
    }

    /// Below 30 fps for 2 s, it halves from the reference; then, every 2 s
    /// while below, from the rate prefetch actually ran at, down to the
    /// floor, 10% of the reference, and red there. Catches: a cut before
    /// 2 s, a cut from the limit rather than the running rate, a limit
    /// under the floor.
    #[test]
    fn it_halves_every_two_seconds_below_30_fps_down_to_the_floor() {
        let mut run = Run::engaged();
        let status = run.status();
        assert_eq!(
            (status.light, status.share, status.limit),
            (GovernorLight::Yellow, Some(0.5), Some(40.0))
        );
        assert_eq!(status.summary(), "active, limiting 50%");
        // Running at the limit, 40 a second: halved to 20 after 2 s.
        assert_eq!(run.ticks(3, 25, 20), Limit::TilesPerSecond(40.0));
        assert_eq!(run.ticks(1, 25, 20), Limit::TilesPerSecond(20.0));
        // Running at 20 a second: 10.
        assert_eq!(run.ticks(4, 25, 10), Limit::TilesPerSecond(10.0));
        // Running at 10 a second: 5 would be below the floor of 8.
        assert_eq!(run.ticks(4, 25, 5), Limit::TilesPerSecond(8.0));
        let floor = run.status();
        assert_eq!(floor.light, GovernorLight::Red);
        assert_eq!(floor.summary(), "active, limiting 10%");
        assert_eq!(floor.sample_state(), "maximum");
        assert_eq!(run.ticks(8, 25, 4), Limit::TilesPerSecond(8.0), "it stays");
    }

    /// The cut halves what prefetch actually ran at, so a lane with less
    /// work than its limit is cut below half its limit.
    #[test]
    fn a_cut_halves_the_rate_prefetch_ran_at() {
        let mut run = Run::engaged();
        assert_eq!(run.ticks(4, 25, 15), Limit::TilesPerSecond(15.0));
    }

    /// At 30 fps or more, every 10 s it raises by a tenth of the reference,
    /// and opens when it reaches the reference. Catches: a raise before
    /// 10 s, a step of a tenth of the limit, a limit left at the reference.
    #[test]
    fn it_raises_a_tenth_every_ten_seconds_and_opens_at_the_reference() {
        let mut run = Run::engaged();
        // Above from the next tick, each counting for the half second
        // before it: 19 ticks are 9.5 s, the 20th is 10 s.
        assert_eq!(run.ticks(19, 45, 20), Limit::TilesPerSecond(40.0));
        assert_eq!(run.ticks(1, 45, 20), Limit::TilesPerSecond(48.0));
        // Each later raise 10 s after the last: 19 ticks, then the 20th.
        for expected in [56.0, 64.0, 72.0] {
            assert_eq!(run.ticks(19, 45, 20), Limit::TilesPerSecond(expected - 8.0));
            assert_eq!(run.ticks(1, 45, 20), Limit::TilesPerSecond(expected));
        }
        assert_eq!(run.ticks(19, 45, 20), Limit::TilesPerSecond(72.0));
        assert_eq!(run.ticks(1, 45, 20), Limit::Open, "80 is the reference");
        assert_eq!(run.status().light, GovernorLight::Green);
    }

    /// A dip below 30 fps shorter than 2 s cuts nothing and only pauses the
    /// wait for a raise: the 10 s are the time at or above 30 fps since the
    /// last cut or raise, 8 s before the dip and 2 s after it, the 1.5 s
    /// of the dip's three observations left out. Catches: a raise clock a
    /// dip sets back to zero, and one that counts the dip.
    #[test]
    fn a_short_dip_pauses_the_wait_for_a_raise() {
        let mut run = Run::engaged();
        assert_eq!(run.ticks(16, 45, 20), Limit::TilesPerSecond(40.0));
        assert_eq!(
            run.ticks(3, 25, 20),
            Limit::TilesPerSecond(40.0),
            "1 s below: no cut"
        );
        assert_eq!(
            run.ticks(3, 45, 20),
            Limit::TilesPerSecond(40.0),
            "1.5 s back above, 9.5 s in all"
        );
        assert_eq!(run.ticks(1, 45, 20), Limit::TilesPerSecond(48.0));
    }

    /// A cut sets the wait for a raise back to zero: 8 s at or above,
    /// then 2 s below (a cut), then a full 10 s before the raise. Catches:
    /// time at or above kept across a cut.
    #[test]
    fn a_cut_restarts_the_wait_for_a_raise() {
        let mut run = Run::engaged();
        assert_eq!(run.ticks(16, 45, 20), Limit::TilesPerSecond(40.0));
        assert_eq!(run.ticks(4, 25, 20), Limit::TilesPerSecond(40.0));
        assert_eq!(run.ticks(1, 25, 20), Limit::TilesPerSecond(20.0), "a cut");
        assert_eq!(run.ticks(19, 45, 10), Limit::TilesPerSecond(20.0));
        assert_eq!(run.ticks(1, 45, 10), Limit::TilesPerSecond(28.0));
    }

    /// X-Plane hovering at 29, 29 and 30 fps, over and over: never 2 s
    /// below, so nothing is cut, and every observation at 30 fps adds the
    /// half second since the one before it to the raise clock, a third of
    /// the time. A raise every 30 s (20 rounds), open after 150 s (100
    /// rounds). Catches: a raise clock that a dip sets back, and one that
    /// counts only the time between two observations at or above, which
    /// here is none: either leaves the limit at 40 for as long as the
    /// hovering lasts.
    #[test]
    fn hovering_at_the_threshold_still_raises() {
        let mut run = Run::engaged();
        for round in 1..=100 {
            run.ticks(2, 29, 20);
            let expected = match 40.0 + 8.0 * f64::from(round / 20) {
                raised if raised < 80.0 => Limit::TilesPerSecond(raised),
                _ => Limit::Open,
            };
            assert_eq!(run.ticks(1, 30, 20), expected, "round {round}");
        }
        assert_eq!(run.status().light, GovernorLight::Green);
    }

    /// Strictly alternating 29 and 30 fps earns half the time: a raise
    /// every 20 s, open after 100 s.
    #[test]
    fn alternating_about_the_threshold_earns_half_the_time() {
        let mut run = Run::engaged();
        for round in 1..=100 {
            run.ticks(1, 29, 20);
            let expected = match 40.0 + 8.0 * f64::from(round / 20) {
                raised if raised < 80.0 => Limit::TilesPerSecond(raised),
                _ => Limit::Open,
            };
            assert_eq!(run.ticks(1, 30, 20), expected, "round {round}");
        }
    }

    /// At the floor, X-Plane alternating 25 and 35 fps every observation:
    /// no dip lasts 2 s, so nothing is cut, and the observations at 35 fps
    /// earn half the time: the limit leaves the floor after 20 s, before a
    /// floor hold completes, rises every 20 s and opens 180 s after the
    /// floor was reached, with no own rate learned on the way. Catches: a
    /// raise clock that earns nothing from alternation, which leaves the
    /// limit at the floor until a floor hold releases it.
    #[test]
    fn alternating_at_the_floor_raises_and_opens() {
        let mut run = Run::floored();
        let alternate = |run: &mut Run, rounds: u32| {
            let mut limit = Limit::Open;
            for _ in 0..rounds {
                run.ticks(1, 25, 4);
                limit = run.ticks(1, 35, 4);
            }
            limit
        };
        assert_eq!(alternate(&mut run, 19), Limit::TilesPerSecond(8.0), "19 s");
        assert_eq!(alternate(&mut run, 1), Limit::TilesPerSecond(16.0), "20 s");
        assert_eq!(run.status().light, GovernorLight::Yellow);
        assert_eq!(alternate(&mut run, 140), Limit::TilesPerSecond(72.0));
        assert_eq!(alternate(&mut run, 19), Limit::TilesPerSecond(72.0));
        assert_eq!(alternate(&mut run, 1), Limit::Open, "180 s");
        assert!(run.governor.own_rate.is_none());
        assert_eq!(run.governor.threshold(), 30.0);
    }

    /// One observation adds a second to the raise clock at most
    /// (`RAISE_CREDIT_CAP`): after 30 s with no observation, a stalled
    /// driver, the next one at 45 fps counts for 1 s, and the raise comes
    /// 9 s later. Catches: a raise granted for time nobody watched the
    /// frame rate.
    #[test]
    fn a_stalled_driver_earns_a_second_at_most() {
        let mut run = Run::engaged();
        run.stall(60);
        assert_eq!(run.ticks(1, 45, 20), Limit::TilesPerSecond(40.0), "1 s");
        assert_eq!(run.ticks(17, 45, 20), Limit::TilesPerSecond(40.0), "9.5 s");
        assert_eq!(run.ticks(1, 45, 20), Limit::TilesPerSecond(48.0));
    }

    /// An untrusted or missing frame rate opens it at once, and it waits,
    /// grey, until it reads one again; then it starts over. Catches: a
    /// limit kept while X-Plane is paused, a frame rate read while it is
    /// untrusted.
    #[test]
    fn an_untrusted_or_missing_frame_rate_opens_it_at_once() {
        for (frame_rate, trusted) in [(Some(12), false), (None, true), (None, false)] {
            let mut run = Run::engaged();
            assert_eq!(run.tick_with(frame_rate, trusted), Limit::Open);
            let status = run.status();
            assert_eq!(status.light, GovernorLight::Grey);
            assert!(!status.is_limiting() && status.limit.is_none());
            assert_eq!(status.summary(), WAITING_NOTE);
            assert_eq!(status.sample_state(), "waiting");
            // Trusted again and below: a fresh 2 s, the reference kept (80).
            assert_eq!(run.ticks(4, 25, 30), Limit::Open);
            assert_eq!(run.ticks(1, 25, 30), Limit::TilesPerSecond(40.0));
        }
    }

    /// Below 30 fps from the start, it does not cut before one full 10 s
    /// window of admissions has been measured: 20 ticks span 9.5 s, the
    /// 21st completes the window. Catches: a cut from a part window.
    #[test]
    fn it_does_not_cut_before_a_full_window() {
        let mut run = Run::new();
        assert_eq!(run.ticks(20, 20, 40), Limit::Open);
        assert_eq!(run.status().light, GovernorLight::Green);
        assert_eq!(run.ticks(1, 20, 40), Limit::TilesPerSecond(40.0));
    }

    /// With no prefetch running there is nothing to limit: it does not
    /// engage, so a zero limit never stops prefetch for good. And the idle
    /// time is no part of a window: once prefetch runs, below 30 fps, the
    /// reference is still unknown, so nothing is cut until 10 s have passed
    /// from the first admission, and then from the rate prefetch ran at, 80
    /// tiles a second. Catches: a reference of 4 a second, 40 tiles over
    /// the 10 idle seconds before them, and a limit of 2 from it.
    #[test]
    fn without_prefetch_running_it_does_not_engage() {
        let mut run = Run::new();
        assert_eq!(run.ticks(40, 20, 0), Limit::Open);
        assert_eq!(run.status().light, GovernorLight::Green);
        assert_eq!(run.ticks(19, 20, 40), Limit::Open, "9.5 s of prefetch");
        assert_eq!(run.status().light, GovernorLight::Green);
        assert_eq!(run.ticks(1, 20, 40), Limit::TilesPerSecond(40.0));
    }

    /// A window begins at an admission and is 10 s long, so the idle time
    /// after a burst is part of it and the idle time before it is not: 400
    /// tiles in 2 s, then nothing, are 40 tiles a second over the window
    /// that began with them, and no later window is full. Catches: a
    /// window cut short at its last admission (200 tiles a second).
    #[test]
    fn idle_time_counts_after_the_first_admission_and_not_before() {
        let mut run = Run::new();
        run.ticks(30, 60, 0);
        run.ticks(4, 60, 100);
        run.ticks(60, 60, 0);
        assert_eq!(run.ticks(4, 25, 0), Limit::Open);
        assert_eq!(run.ticks(1, 25, 0), Limit::TilesPerSecond(20.0));
    }

    /// The reference is the highest full window seen while open, not the
    /// last one. Catches: a reference taken from the latest trickle.
    #[test]
    fn the_reference_is_the_highest_full_window_not_the_last() {
        let mut run = Run::new();
        run.ticks(40, 60, 30); // 60 tiles a second
        run.ticks(40, 60, 10); // then 20
        assert_eq!(run.ticks(4, 25, 10), Limit::Open);
        assert_eq!(run.ticks(1, 25, 10), Limit::TilesPerSecond(30.0));
    }

    /// A pause (an untrusted tick) does not forget the reference.
    /// Catches: a window re-measured from a trickle after a pause.
    #[test]
    fn a_pause_keeps_the_reference() {
        let mut run = Run::new();
        run.ticks(22, 60, 40); // 80 a second
        assert_eq!(run.tick_with(None, false), Limit::Open);
        // Prefetch trickles after the pause: 4 a second for 15 s.
        assert_eq!(run.ticks(30, 60, 2), Limit::Open);
        assert_eq!(run.ticks(4, 25, 2), Limit::Open);
        assert_eq!(run.ticks(1, 25, 2), Limit::TilesPerSecond(40.0));
    }

    /// Opening again after a raise reached the reference keeps it too.
    #[test]
    fn a_reopen_keeps_the_reference() {
        let mut run = Run::engaged();
        assert_eq!(run.ticks(20, 45, 20), Limit::TilesPerSecond(48.0));
        for expected in [56.0, 64.0, 72.0] {
            assert_eq!(run.ticks(20, 45, 20), Limit::TilesPerSecond(expected));
        }
        assert_eq!(run.ticks(20, 45, 20), Limit::Open);
        // Trickle while open, then below 30 fps: cut from the mark, 80.
        run.ticks(30, 45, 1);
        assert_eq!(run.ticks(4, 25, 1), Limit::Open);
        assert_eq!(run.ticks(1, 25, 1), Limit::TilesPerSecond(40.0));
    }

    /// A later window above the mark raises it; one below does not.
    #[test]
    fn a_higher_window_raises_the_reference_and_a_lower_one_does_not() {
        let mut run = Run::new();
        run.ticks(21, 60, 40); // 80
        run.ticks(40, 60, 60); // 120
        run.ticks(40, 60, 20); // 40, below the mark
        assert_eq!(run.ticks(4, 25, 20), Limit::Open);
        assert_eq!(run.ticks(1, 25, 20), Limit::TilesPerSecond(60.0));
    }

    /// A cut never raises the limit: engaged at 40, a lane running far
    /// above it still gets at most 40. Catches: the `min` with the limit.
    #[test]
    fn a_cut_is_never_above_the_limit_in_force() {
        let mut run = Run::engaged();
        assert_eq!(run.ticks(4, 25, 200), Limit::TilesPerSecond(40.0));
    }

    /// A raise that passes the reference without landing on it opens.
    #[test]
    fn a_raise_past_the_reference_opens() {
        let mut run = Run::engaged();
        assert_eq!(run.ticks(4, 25, 15), Limit::TilesPerSecond(15.0));
        assert_eq!(run.ticks(20, 45, 0), Limit::TilesPerSecond(23.0));
        for expected in [31.0, 39.0, 47.0, 55.0, 63.0, 71.0, 79.0] {
            assert_eq!(run.ticks(20, 45, 0), Limit::TilesPerSecond(expected));
        }
        // 79 + 8 = 87 is past 80.
        assert_eq!(run.ticks(20, 45, 0), Limit::Open);
        assert_eq!(run.status().light, GovernorLight::Green);
    }

    /// A limit that does not help is released (A2b): X-Plane steady at
    /// 25 fps is cut to the floor, and after 30 s there, still below
    /// 30 fps, 25 fps is taken as its own rate and it is judged against
    /// nine tenths of it, 22.5 fps. From then on 25 fps raises the limit a
    /// tenth every 10 s until it opens, and it stays open at 25 fps.
    /// Catches: prefetch held at 10% for the whole flight on a sim that
    /// never reaches 30 fps.
    #[test]
    fn a_sim_that_stays_below_30_fps_is_released_from_the_floor() {
        let mut run = Run::reopened_at_25();
        assert_eq!(run.status().light, GovernorLight::Green);
        assert_eq!(run.ticks(120, 25, 40), Limit::Open, "a minute at 25 fps");
        assert_eq!(run.governor.threshold(), 22.5);
    }

    /// With an own rate of 25 fps a drop to 20 fps is below what the sim
    /// manages without prefetch: it cuts again after 2 s, from the
    /// reference, and at the floor for another 30 s the own rate is learned
    /// downward, 20 fps, judged against 18. Catches: an own rate that ends
    /// the governor's work, and one that cannot fall.
    #[test]
    fn below_its_own_rate_it_cuts_again_and_learns_it_downward() {
        let mut run = Run::reopened_at_25();
        assert_eq!(run.ticks(4, 20, 40), Limit::Open, "below for 1.5 s");
        assert_eq!(run.ticks(1, 20, 40), Limit::TilesPerSecond(40.0));
        assert_eq!(run.ticks(4, 20, 20), Limit::TilesPerSecond(20.0));
        assert_eq!(run.ticks(4, 20, 10), Limit::TilesPerSecond(10.0));
        assert_eq!(run.ticks(4, 20, 5), Limit::TilesPerSecond(8.0));
        assert_eq!(run.ticks(59, 20, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.threshold(), 22.5);
        assert_eq!(run.ticks(1, 20, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.threshold(), 18.0, "nine tenths of 20 fps");
        // And 20 fps now raises it.
        assert_eq!(run.ticks(19, 20, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.ticks(1, 20, 4), Limit::TilesPerSecond(16.0));
    }

    /// With 25 fps learned, 24 fps is within a tenth of it and not short
    /// of frames: the limit rises and no floor hold runs. 22 fps is: cut
    /// to the floor, and 30 s there teach 22 fps, judged against 19.8.
    /// Catches: a frame rate within the margin read as short of frames.
    #[test]
    fn the_own_rate_is_only_learned_downward() {
        let mut run = Run::released_at_25();
        // 24 fps is at or above 22.5: the limit rises off the floor.
        assert_eq!(run.ticks(20, 24, 4), Limit::TilesPerSecond(16.0));
        assert_eq!(run.governor.threshold(), 22.5);
        // 22 fps is below it: cut to the floor, held 30 s, learned.
        assert_eq!(run.ticks(4, 22, 4), Limit::TilesPerSecond(16.0));
        assert_eq!(run.ticks(1, 22, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.ticks(59, 22, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.threshold(), 22.5);
        run.ticks(1, 22, 4);
        assert!((run.governor.threshold() - 19.8).abs() < 1e-9);
    }

    /// 30 fps or more for 10 s forgets the own rate: the sim manages
    /// 30 fps after all, so 25 fps is short of frames again. Catches: an
    /// own rate kept for the session, and one forgotten at the first good
    /// frame.
    #[test]
    fn thirty_fps_for_ten_seconds_forgets_the_own_rate() {
        let mut run = Run::reopened_at_25();
        // 9.5 s at 30 fps, a dip, and 9.5 s again: never 10 s.
        for _ in 0..2 {
            assert_eq!(run.ticks(20, 30, 40), Limit::Open);
            assert_eq!(run.governor.threshold(), 22.5);
            assert_eq!(run.ticks(1, 29, 40), Limit::Open);
        }
        assert_eq!(run.ticks(20, 45, 40), Limit::Open);
        assert_eq!(run.governor.threshold(), 22.5, "9.5 s");
        assert_eq!(run.ticks(1, 45, 40), Limit::Open);
        assert_eq!(run.governor.threshold(), 30.0, "10 s at 30 fps or more");
        // 25 fps is below the threshold again.
        assert_eq!(run.ticks(4, 25, 40), Limit::Open);
        assert_eq!(run.ticks(1, 25, 40), Limit::TilesPerSecond(40.0));
    }

    /// It is forgotten while limiting too: released at 25 fps and still
    /// stepping up, 10 s at 30 fps or more put the threshold back.
    #[test]
    fn the_own_rate_is_forgotten_while_limiting_too() {
        let mut run = Run::released_at_25();
        // The raise comes first: 10 s on the raise clock at the 20th
        // observation, which is 9.5 s after the first at 40 fps.
        assert_eq!(run.ticks(20, 40, 4), Limit::TilesPerSecond(16.0));
        assert_eq!(run.governor.threshold(), 22.5, "9.5 s");
        assert_eq!(run.ticks(1, 40, 4), Limit::TilesPerSecond(16.0));
        assert_eq!(run.governor.threshold(), 30.0);
    }

    /// An untrusted period (a pause, a scene load) opens the governor and
    /// keeps the own rate: 25 fps after it stays open, and 20 fps cuts.
    /// Catches: an own rate lost at every pause, so each pause costs
    /// another descent to the floor and 30 s there.
    #[test]
    fn an_untrusted_period_keeps_the_own_rate() {
        let mut run = Run::released_at_25();
        assert_eq!(run.tick_with(Some(25), false), Limit::Open);
        assert_eq!(run.status().light, GovernorLight::Grey);
        assert_eq!(run.governor.threshold(), 22.5);
        assert_eq!(run.ticks(60, 25, 40), Limit::Open, "30 s at 25 fps");
        assert_eq!(run.status().light, GovernorLight::Green);
        assert_eq!(run.ticks(4, 20, 40), Limit::Open);
        assert_eq!(run.ticks(1, 20, 40), Limit::TilesPerSecond(40.0));
    }

    /// At a floor that helps, X-Plane at 60 fps between dips of 2.5 s to
    /// 29 fps that keep the limit there, the hold completes on a dip and
    /// learns from the dips alone: 29 fps, judged against 26.1, so the dips
    /// stop being cuts. And 10 s at 30 fps or more forget it: 25 fps then
    /// cuts as ever. Catches: an own rate from the mean of everything seen
    /// at the floor (47 fps here, which lowers no threshold and keeps the
    /// dips cutting), and one kept once X-Plane holds 30 fps.
    #[test]
    fn a_floor_that_helps_learns_from_its_dips_and_30_fps_forgets_it() {
        let mut run = Run::floored();
        // Dips of 2 s keep it at the floor: five rounds are the 30 s.
        for round in 1..=6 {
            assert_eq!(run.ticks(7, 60, 4), Limit::TilesPerSecond(8.0));
            assert_eq!(run.ticks(5, 29, 4), Limit::TilesPerSecond(8.0));
            let learned = (round >= 5).then_some(29.0);
            assert_eq!(run.governor.own_rate, learned, "round {round}");
        }
        assert!((run.governor.threshold() - 26.1).abs() < 1e-9);
        // The sixth round's 6 s were all at or above 26.1 fps: 4 s more.
        assert_eq!(run.ticks(7, 60, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.ticks(1, 60, 4), Limit::TilesPerSecond(16.0));
        // 10 s at 60 fps, on the 21st observation there.
        assert_eq!(run.ticks(12, 60, 4), Limit::TilesPerSecond(16.0));
        assert_eq!(run.governor.own_rate, Some(29.0), "9.5 s");
        assert_eq!(run.ticks(1, 60, 4), Limit::TilesPerSecond(16.0));
        assert_eq!(run.governor.own_rate, None, "10 s at 30 fps or more");
        assert_eq!(run.governor.threshold(), 30.0);
        assert_eq!(run.ticks(4, 25, 4), Limit::TilesPerSecond(16.0));
        assert_eq!(run.ticks(1, 25, 4), Limit::TilesPerSecond(8.0));
    }

    /// A later floor hold only lowers the own rate. With 25 fps learned
    /// (judged against 22.5), 30 s at the floor in rounds of 3.5 s at
    /// 60 fps and 2.5 s at 20 fps (dips long enough to cut, so the limit
    /// stays at the floor; runs too short to raise it or to forget the own
    /// rate) teach what X-Plane ran at when it was short of frames there,
    /// 20 fps, judged against 18: not the 43 fps it averaged, which would
    /// put the threshold back at 30 fps. Then 20 fps raises the limit.
    #[test]
    fn a_later_floor_hold_only_lowers_the_own_rate() {
        let mut run = Run::released_at_25();
        for round in 1..=5 {
            assert_eq!(run.ticks(7, 60, 4), Limit::TilesPerSecond(8.0));
            assert_eq!(run.ticks(5, 20, 4), Limit::TilesPerSecond(8.0));
            let own_rate = if round < 5 { 25.0 } else { 20.0 };
            assert_eq!(run.governor.own_rate, Some(own_rate), "round {round}");
        }
        assert_eq!(run.governor.threshold(), 18.0);
        assert_eq!(run.ticks(19, 20, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.ticks(1, 20, 4), Limit::TilesPerSecond(16.0));
    }

    /// At the floor, X-Plane swinging between 25 and 35 fps every 2.5 s:
    /// every dip is a cut, so the raise clock never reaches 10 s, and the
    /// first observation below 30 fps once 30 s have passed completes the
    /// hold: its own rate is what it ran at when short of frames, 25 fps,
    /// not the 30 fps it averaged. Judged against 22.5 the dips stop being
    /// cuts, and it rises and opens 118 s after the floor was reached.
    /// Catches: an own rate from the mean of everything seen at the floor,
    /// 30 fps, judged against 27 with every dip still below it: red at the
    /// floor for good.
    #[test]
    fn long_swings_at_the_floor_are_released() {
        let mut run = Run::floored();
        let swing = |run: &mut Run, rounds: u32| {
            let mut limit = Limit::Open;
            for _ in 0..rounds {
                run.ticks(5, 25, 4);
                limit = run.ticks(5, 35, 4);
            }
            limit
        };
        assert_eq!(swing(&mut run, 6), Limit::TilesPerSecond(8.0), "30 s");
        assert_eq!(run.governor.own_rate, None);
        assert_eq!(swing(&mut run, 1), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.own_rate, Some(25.0));
        assert_eq!(run.governor.threshold(), 22.5);
        assert_eq!(swing(&mut run, 16), Limit::TilesPerSecond(72.0), "115 s");
        assert_eq!(run.status().light, GovernorLight::Yellow);
        assert_eq!(swing(&mut run, 1), Limit::Open, "118 s, in this round");
        assert_eq!(run.governor.own_rate, Some(25.0), "kept while open");
    }

    /// Dips of one observation teach nothing: with 25 fps learned, X-Plane
    /// alternating 22 and 25 fps about the 22.5 it is judged against is
    /// never 2 s below, earns half the time, and leaves the floor after
    /// 20 s, before a floor hold completes; it opens after 180 s with
    /// 25 fps still its own rate. Catches: an own rate lowered by noise.
    #[test]
    fn single_observation_dips_teach_nothing() {
        let mut run = Run::released_at_25();
        let alternate = |run: &mut Run, rounds: u32| {
            let mut limit = Limit::Open;
            for _ in 0..rounds {
                run.ticks(1, 22, 4);
                limit = run.ticks(1, 25, 4);
            }
            limit
        };
        assert_eq!(alternate(&mut run, 19), Limit::TilesPerSecond(8.0), "19 s");
        assert_eq!(alternate(&mut run, 1), Limit::TilesPerSecond(16.0), "20 s");
        assert_eq!(alternate(&mut run, 159), Limit::TilesPerSecond(72.0));
        assert_eq!(alternate(&mut run, 1), Limit::Open, "180 s");
        assert_eq!(run.governor.own_rate, Some(25.0));
    }

    /// X-Plane hovering at 29 and 30 fps with dips of 2 s and more is cut
    /// to the floor, and 30 s there with the frame rate below 30 again
    /// teach its own rate, what it ran at there when below 30 fps, 29 fps:
    /// judged against 26.1 fps it steps up and opens. Catches: a floor
    /// hold that starts again at every sample at 30 fps, which keeps such
    /// a sim at the floor for the flight.
    #[test]
    fn a_sim_hovering_with_longer_dips_is_released_too() {
        let mut run = Run::engaged();
        // Below since tick 21 (`engaged` runs ticks 21 to 25 at 25 fps, the
        // first cut on tick 25): the cut on tick 29, 2 s later, lands on
        // the floor (prefetch ran at 8 a second), and every dip after it
        // is a cut.
        for _ in 0..6 {
            assert_eq!(run.ticks(5, 29, 4), Limit::TilesPerSecond(8.0));
            assert_eq!(run.governor.threshold(), 30.0);
            assert_eq!(run.ticks(5, 30, 4), Limit::TilesPerSecond(8.0));
        }
        assert_eq!(run.ticks(5, 29, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.own_rate, Some(29.0));
        assert!((run.governor.threshold() - 26.1).abs() < 1e-9);
        let mut limit = Limit::TilesPerSecond(8.0);
        for _ in 0..20 {
            run.ticks(5, 30, 4);
            limit = run.ticks(5, 29, 4);
        }
        assert_eq!(limit, Limit::Open);
        assert_eq!(run.status().light, GovernorLight::Green);
    }

    /// A stall costs one step of the threshold, a quarter, not the whole
    /// of it. X-Plane at 60 fps stalls to 5 fps for 40 s with the frame
    /// rate still trusted (VRAM paging, demand encoding at a boundary):
    /// engaged after 2 s, at the floor after 8 s, and at 38 s the hold
    /// ends. Its mean is 5 fps, but the threshold falls to 22.5, three
    /// quarters of 30, and the own rate recorded is the 25 fps that gives
    /// it. Back at 26 fps the limit rises and opens after 90 s, and 15 fps
    /// is then cut. Catches: a threshold of 4.5 fps after one stall, under
    /// which prefetch taking the simulator from 26 to 15 fps is never
    /// limited again in a session that never holds 30 fps.
    #[test]
    fn a_stall_costs_one_step_of_the_threshold() {
        let mut run = Run::floored_at(5);
        assert_eq!(run.ticks(59, 5, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.threshold(), 30.0, "37.5 s into the stall");
        assert_eq!(run.ticks(1, 5, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.threshold(), 22.5, "38 s: not 4.5");
        assert_eq!(run.governor.own_rate, Some(25.0));
        assert_eq!(run.ticks(4, 5, 4), Limit::TilesPerSecond(8.0), "40 s");
        // Back at 26 fps, at or above 22.5: a raise every 10 s.
        assert_eq!(run.ticks(19, 26, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.ticks(1, 26, 4), Limit::TilesPerSecond(16.0));
        assert_eq!(run.ticks(140, 26, 4), Limit::TilesPerSecond(72.0));
        assert_eq!(run.ticks(19, 26, 4), Limit::TilesPerSecond(72.0));
        assert_eq!(run.ticks(1, 26, 4), Limit::Open, "90 s after the stall");
        assert_eq!(run.ticks(40, 26, 40), Limit::Open);
        // 15 fps is below 22.5: cut after 2 s, from the reference.
        assert_eq!(run.ticks(4, 15, 40), Limit::Open);
        assert_eq!(run.ticks(1, 15, 40), Limit::TilesPerSecond(40.0));
    }

    /// A frame rate of 0 (a frame period over 2 s) for a hold costs one
    /// step too: a mean of 0 fps, a threshold of 22.5, an own rate of
    /// 25 fps. And for as long as it lasts each hold takes a quarter more
    /// (16.875, then 12.65625) and never the whole: after twenty holds,
    /// ten minutes, the threshold is still above zero. Catches: an own
    /// rate and a threshold of 0, a division by zero, a threshold below 0.
    #[test]
    fn a_frame_rate_of_zero_costs_one_step_a_hold() {
        let mut run = Run::floored_at(0);
        assert_eq!(run.ticks(60, 0, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.threshold(), 22.5);
        assert_eq!(run.governor.own_rate, Some(25.0));
        assert_eq!(run.ticks(60, 0, 4), Limit::TilesPerSecond(8.0));
        assert!((run.governor.threshold() - 16.875).abs() < 1e-9);
        assert_eq!(run.ticks(60, 0, 4), Limit::TilesPerSecond(8.0));
        assert!((run.governor.threshold() - 12.65625).abs() < 1e-9);
        assert_eq!(run.ticks(17 * 60, 0, 4), Limit::TilesPerSecond(8.0));
        let threshold = run.governor.threshold();
        assert!((threshold - 30.0 * 0.75_f64.powi(20)).abs() < 1e-9);
        assert!(threshold > 0.0 && threshold.is_finite());
        assert!(run.governor.own_rate.is_some_and(|own| own > 0.0));
    }

    /// A simulator that really is slower is reached over two holds: steady
    /// at 20 fps from a threshold of 30, the first hold leaves 22.5 (three
    /// quarters of 30, above the 18 its mean asks for), 20 fps is still
    /// below it and the limit stays at the floor; the second leaves 18,
    /// nine tenths of 20 fps (above three quarters of 22.5), and 20 fps
    /// raises the limit 10 s later: 70 s at the floor in all, against 40 s
    /// were the first hold to take the whole step.
    #[test]
    fn a_slower_simulator_is_reached_over_two_holds() {
        let mut run = Run::floored_at(20);
        assert_eq!(run.ticks(60, 20, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.threshold(), 22.5, "30 s at the floor");
        assert_eq!(run.ticks(59, 20, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.threshold(), 22.5, "59.5 s");
        assert_eq!(run.ticks(1, 20, 4), Limit::TilesPerSecond(8.0));
        assert_eq!(run.governor.threshold(), 18.0, "60 s");
        assert_eq!(run.governor.own_rate, Some(20.0), "the mean itself");
        assert_eq!(run.ticks(19, 20, 4), Limit::TilesPerSecond(8.0), "69.5 s");
        assert_eq!(run.ticks(1, 20, 4), Limit::TilesPerSecond(16.0), "70 s");
        assert_eq!(run.status().light, GovernorLight::Yellow);
    }
}
