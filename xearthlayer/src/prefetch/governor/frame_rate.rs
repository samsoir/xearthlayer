//! The frame-rate governor (#475): while X-Plane runs below 30 fps it
//! limits the rate prefetch tiles enter the prefetch lane, and lets go as
//! the frame rate recovers. Fixed constants, no settings.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{GovernorLight, GovernorStatus, Limit, Observation, PrefetchGovernor};

/// Below this, X-Plane is short of frames.
pub const FRAME_RATE_THRESHOLD: u16 = 30;
/// Below the threshold this long, it cuts; and again each time as long.
pub const CUT_AFTER: Duration = Duration::from_secs(2);
/// At or above the threshold this long, it raises; and again each time.
pub const RAISE_EVERY: Duration = Duration::from_secs(10);
/// The admission rate over this long, while open, is the reference.
pub const REFERENCE_WINDOW: Duration = Duration::from_secs(10);
/// Each raise, as a share of the reference.
pub const RAISE_STEP: f64 = 0.10;
/// The lowest limit, as a share of the reference.
pub const FLOOR: f64 = 0.10;
/// Rates this close are equal: limits are sums of tenths.
const EPSILON: f64 = 1e-9;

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
}

impl Limiting {
    fn share(&self) -> f64 {
        self.limit / self.reference
    }

    fn at_floor(&self) -> bool {
        self.share() <= FLOOR + EPSILON
    }
}

/// Limits prefetch while X-Plane runs below [`FRAME_RATE_THRESHOLD`]
/// (spec, "Frame-rate governor"). The reference is the session's high-water
/// mark: the highest admission rate over any full [`REFERENCE_WINDOW`]
/// measured while open, kept for the session (a pause, a scene load, an
/// untrusted tick or a reopen does not forget it, and a higher window
/// raises it; it never falls). Before one full window has been measured it
/// does not cut. Below the threshold for [`CUT_AFTER`], it halves the
/// reference, then every [`CUT_AFTER`] while below halves the rate prefetch
/// ran at, never below [`FLOOR`] of the reference; at or above it, every
/// [`RAISE_EVERY`] it raises by [`RAISE_STEP`] of the reference and opens
/// on reaching or passing it; an untrusted or missing frame rate opens it
/// at once.
#[derive(Debug, Default)]
pub struct FrameRateGovernor {
    /// While open: each observation's time and tiles admitted, the last
    /// [`REFERENCE_WINDOW`] (and the observation before it, so that a
    /// window spans the whole of it).
    window: VecDeque<(Instant, u64)>,
    /// The highest admission rate over a full window while open, tiles a
    /// second, kept for the session.
    high_water: Option<f64>,
    /// Since when the frame rate has been below the threshold.
    below_since: Option<Instant>,
    /// Since when it has been at or above the threshold.
    above_since: Option<Instant>,
    limiting: Option<Limiting>,
    /// Reading a trusted frame rate.
    active: bool,
}

impl FrameRateGovernor {
    /// Open and waiting for a frame rate.
    pub fn new() -> Self {
        Self::default()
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

    /// Open again. The measurement starts afresh; the high-water mark stays.
    fn open(&mut self) {
        self.limiting = None;
        self.window.clear();
    }

    /// While open: measure the window, raise the high-water mark if it is
    /// beaten, and, below the threshold for [`CUT_AFTER`] with a mark above
    /// zero, make the first cut, to half the reference.
    fn measure_and_engage(&mut self, now: Instant, fps: u16, admitted: u64) {
        self.window.push_back((now, admitted));
        while self
            .window
            .get(1)
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= REFERENCE_WINDOW)
        {
            self.window.pop_front();
        }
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
        tracing::info!(
            frame_rate = fps,
            limit,
            reference,
            "Prefetch governor engaged: X-Plane below {FRAME_RATE_THRESHOLD} fps, prefetch limited"
        );
        self.limiting = Some(Limiting {
            reference,
            limit,
            changed_at: now,
            admitted: 0,
        });
        self.window.clear();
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
            self.above_since = None;
            self.active = false;
            return Limit::Open;
        };
        self.active = true;
        if fps < FRAME_RATE_THRESHOLD {
            self.above_since = None;
            self.below_since.get_or_insert(now);
        } else {
            self.below_since = None;
            self.above_since.get_or_insert(now);
        }
        let Some(mut limiting) = self.limiting else {
            self.measure_and_engage(now, fps, observation.admitted);
            return self.limit();
        };
        limiting.admitted += observation.admitted;
        if let Some(below) = self.below_since {
            if now.saturating_duration_since(below.max(limiting.changed_at)) >= CUT_AFTER {
                // At least CUT_AFTER since the last change: never a zero span.
                let span = now
                    .saturating_duration_since(limiting.changed_at)
                    .as_secs_f64();
                let running = limiting.admitted as f64 / span;
                let limit = (running / 2.0)
                    .min(limiting.limit)
                    .max(limiting.reference * FLOOR);
                if limit < limiting.limit - EPSILON {
                    tracing::info!(
                        frame_rate = fps,
                        limit,
                        reference = limiting.reference,
                        "Prefetch governor: still below {FRAME_RATE_THRESHOLD} fps, prefetch limited further"
                    );
                }
                limiting.limit = limit;
                limiting.changed_at = now;
                limiting.admitted = 0;
            }
        } else if let Some(above) = self.above_since {
            if now.saturating_duration_since(above.max(limiting.changed_at)) >= RAISE_EVERY {
                let raised = limiting.limit + limiting.reference * RAISE_STEP;
                if raised >= limiting.reference * (1.0 - EPSILON) {
                    tracing::info!(
                        frame_rate = fps,
                        reference = limiting.reference,
                        "Prefetch governor: X-Plane at {FRAME_RATE_THRESHOLD} fps or more, prefetch open again"
                    );
                    self.open();
                    return Limit::Open;
                }
                tracing::debug!(
                    frame_rate = fps,
                    limit = raised,
                    reference = limiting.reference,
                    "Prefetch governor: raised"
                );
                limiting.limit = raised;
                limiting.changed_at = now;
                limiting.admitted = 0;
            }
        }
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
                active: true,
                ..GovernorStatus::default()
            },
            Some(limiting) => GovernorStatus {
                light: if limiting.at_floor() {
                    GovernorLight::Red
                } else {
                    GovernorLight::Yellow
                },
                active: true,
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

        /// Open at 60 fps for 10 s, admitting 40 tiles a tick (a reference
        /// of 80 tiles a second), then below 30 fps until it cuts: the cut
        /// comes on the fifth tick below (2 s after the first), at half the
        /// reference.
        fn engaged() -> Self {
            let mut run = Self::new();
            assert_eq!(run.ticks(20, 60, 40), Limit::Open);
            assert_eq!(run.ticks(4, 25, 40), Limit::Open, "below for 1.5 s");
            assert_eq!(run.ticks(1, 25, 40), Limit::TilesPerSecond(40.0));
            run
        }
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
        assert!(status.active && status.limit.is_none());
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
        // Above from the next tick: 20 ticks are 9.5 s, the 21st is 10 s.
        assert_eq!(run.ticks(20, 45, 20), Limit::TilesPerSecond(40.0));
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

    /// A dip below 30 fps shorter than 2 s cuts nothing, and the 10 s
    /// before the next raise count from the return above. Catches: a raise
    /// timer that ignores the dip.
    #[test]
    fn a_short_dip_restarts_the_wait_for_a_raise() {
        let mut run = Run::engaged();
        assert_eq!(run.ticks(16, 45, 20), Limit::TilesPerSecond(40.0));
        assert_eq!(
            run.ticks(3, 25, 20),
            Limit::TilesPerSecond(40.0),
            "1 s below: no cut"
        );
        assert_eq!(
            run.ticks(20, 45, 20),
            Limit::TilesPerSecond(40.0),
            "9.5 s back above"
        );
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
            assert!(!status.active && status.limit.is_none());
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
    /// engage, so a zero limit never stops prefetch for good. Once prefetch
    /// runs below 30 fps it cuts at once, from the window's rate: 40 tiles
    /// in 10 s, a reference of 4 a second, a limit of 2.
    #[test]
    fn without_prefetch_running_it_does_not_engage() {
        let mut run = Run::new();
        assert_eq!(run.ticks(40, 20, 0), Limit::Open);
        assert_eq!(run.status().light, GovernorLight::Green);
        assert_eq!(run.ticks(1, 20, 40), Limit::TilesPerSecond(2.0));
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
        assert_eq!(run.ticks(21, 45, 20), Limit::TilesPerSecond(48.0));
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
        assert_eq!(run.ticks(21, 45, 0), Limit::TilesPerSecond(23.0));
        for expected in [31.0, 39.0, 47.0, 55.0, 63.0, 71.0, 79.0] {
            assert_eq!(run.ticks(20, 45, 0), Limit::TilesPerSecond(expected));
        }
        // 79 + 8 = 87 is past 80.
        assert_eq!(run.ticks(20, 45, 0), Limit::Open);
        assert_eq!(run.status().light, GovernorLight::Green);
    }
}
