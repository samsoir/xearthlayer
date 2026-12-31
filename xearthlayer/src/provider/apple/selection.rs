//! Which Apple tile host a request goes to (#506): gspe11 first; sat-cdn
//! once gspe11 refuses a key sat-cdn accepts, or cannot be reached three
//! times in a row while sat-cdn answers, gspe11 re-tested after 1, 2, 4 ...
//! 64 minutes. Pure: callers pass the time.

use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// An Apple satellite tile host.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppleHost {
    /// `gspe11-ssl.ls.apple.com`: Apple's own CDN, HTTP/2.
    Gspe11,
    /// The MapKit JS host from the bootstrap (`sat-cdn.apple-mapkit.com`), HTTP/1.1.
    SatCdn,
}

/// Re-test delays after a fallback: 1, 2, 4, 8, 16, 32, then 64 minutes.
pub(super) const RETEST_LADDER: [Duration; 7] = [
    Duration::from_secs(60),
    Duration::from_secs(2 * 60),
    Duration::from_secs(4 * 60),
    Duration::from_secs(8 * 60),
    Duration::from_secs(16 * 60),
    Duration::from_secs(32 * 60),
    Duration::from_secs(64 * 60),
];

/// Connection failures on gspe11 in a row, each while sat-cdn served the
/// tile, before the selection moves to sat-cdn.
pub(super) const UNREACHABLE_BEFORE_FALLBACK: u32 = 3;

/// Where one request goes, decided when it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Gspe11,
    SatCdn,
    /// This request is the re-test: gspe11, reported back to the selection.
    Retest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    OnGspe11 {
        /// gspe11 connection failures in a row, sat-cdn answering each.
        unreachable_in_a_row: u32,
    },
    OnSatCdn {
        retest_at: Instant,
        step: usize,
        /// A request has taken the due re-test.
        claimed: bool,
    },
    /// One host for good (measurements).
    Pinned(AppleHost),
}

impl State {
    fn on_gspe11() -> Self {
        State::OnGspe11 {
            unreachable_in_a_row: 0,
        }
    }

    /// Just switched to sat-cdn at `now`: the first rung.
    fn on_sat_cdn(now: Instant) -> Self {
        State::OnSatCdn {
            retest_at: now + RETEST_LADDER[0],
            step: 0,
            claimed: false,
        }
    }
}

pub(super) struct Selection {
    state: Mutex<State>,
}

impl Selection {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State::on_gspe11()),
        }
    }

    pub(super) fn pinned(host: AppleHost) -> Self {
        Self {
            state: Mutex::new(State::Pinned(host)),
        }
    }

    pub(super) fn is_pinned(&self) -> bool {
        matches!(*self.state.lock().unwrap(), State::Pinned(_))
    }

    /// The host in use (sat-cdn while a re-test is out).
    pub(super) fn active(&self) -> AppleHost {
        match *self.state.lock().unwrap() {
            State::OnGspe11 { .. } => AppleHost::Gspe11,
            State::OnSatCdn { .. } => AppleHost::SatCdn,
            State::Pinned(host) => host,
        }
    }

    /// Where a request starting at `now` goes; the first one after a due
    /// re-test takes it.
    pub(super) fn route(&self, now: Instant) -> Route {
        let mut state = self.state.lock().unwrap();
        match &mut *state {
            State::OnGspe11 { .. } | State::Pinned(AppleHost::Gspe11) => Route::Gspe11,
            State::Pinned(AppleHost::SatCdn) => Route::SatCdn,
            State::OnSatCdn {
                retest_at, claimed, ..
            } => {
                if !*claimed && now >= *retest_at {
                    *claimed = true;
                    Route::Retest
                } else {
                    Route::SatCdn
                }
            }
        }
    }

    /// gspe11 refused a fresh key that sat-cdn accepted. True when this
    /// call made the switch; requests concluding at once switch once.
    pub(super) fn fall_back(&self, now: Instant) -> bool {
        let mut state = self.state.lock().unwrap();
        if !matches!(*state, State::OnGspe11 { .. }) {
            return false;
        }
        *state = State::on_sat_cdn(now);
        true
    }

    /// gspe11 answered (a tile, a refusal, any other failure that is not a
    /// connection failure): the unreachable streak starts again.
    pub(super) fn gspe11_answered(&self) {
        let mut state = self.state.lock().unwrap();
        if let State::OnGspe11 {
            unreachable_in_a_row,
        } = &mut *state
        {
            *unreachable_in_a_row = 0;
        }
    }

    /// gspe11 could not be reached and sat-cdn served the tile. The
    /// [`UNREACHABLE_BEFORE_FALLBACK`]th in a row switches as
    /// [`fall_back`](Self::fall_back) does; true when this call switched.
    pub(super) fn gspe11_unreachable(&self, now: Instant) -> bool {
        let mut state = self.state.lock().unwrap();
        let State::OnGspe11 {
            unreachable_in_a_row,
        } = &mut *state
        else {
            return false;
        };
        *unreachable_in_a_row += 1;
        if *unreachable_in_a_row < UNREACHABLE_BEFORE_FALLBACK {
            return false;
        }
        *state = State::on_sat_cdn(now);
        true
    }

    /// The re-test got a tile: back on gspe11, the ladder reset.
    pub(super) fn retest_succeeded(&self) {
        let mut state = self.state.lock().unwrap();
        if matches!(*state, State::OnSatCdn { .. }) {
            *state = State::on_gspe11();
        }
    }

    /// gspe11 refused the re-test: the next rung. Returns the delay.
    pub(super) fn retest_refused(&self, now: Instant) -> Duration {
        self.reschedule(now, 1)
    }

    /// The re-test failed for another reason: the same rung again.
    pub(super) fn retest_inconclusive(&self, now: Instant) -> Duration {
        self.reschedule(now, 0)
    }

    fn reschedule(&self, now: Instant, advance: usize) -> Duration {
        let mut state = self.state.lock().unwrap();
        let State::OnSatCdn {
            retest_at,
            step,
            claimed,
        } = &mut *state
        else {
            return Duration::ZERO;
        };
        *step = (*step + advance).min(RETEST_LADDER.len() - 1);
        *retest_at = now + RETEST_LADDER[*step];
        *claimed = false;
        RETEST_LADDER[*step]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minutes(m: u64) -> Duration {
        Duration::from_secs(m * 60)
    }

    #[test]
    fn requests_start_on_gspe11() {
        let selection = Selection::new();
        assert_eq!(selection.route(Instant::now()), Route::Gspe11);
        assert_eq!(selection.active(), AppleHost::Gspe11);
        assert!(!selection.is_pinned());
    }

    #[test]
    fn a_fall_back_switches_once_and_retests_after_a_minute() {
        let selection = Selection::new();
        let t0 = Instant::now();
        assert!(selection.fall_back(t0));
        assert!(!selection.fall_back(t0), "already switched");
        assert_eq!(selection.active(), AppleHost::SatCdn);
        assert_eq!(selection.route(t0 + Duration::from_secs(59)), Route::SatCdn);
        assert_eq!(selection.route(t0 + minutes(1)), Route::Retest);
        assert_eq!(
            selection.route(t0 + minutes(1)),
            Route::SatCdn,
            "one request takes the re-test"
        );
        assert_eq!(selection.active(), AppleHost::SatCdn, "until it answers");
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn requests_concluding_together_switch_once() {
        let selection = Selection::new();
        let now = Instant::now();
        let switched = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| selection.fall_back(now)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|&switched| switched)
                .count()
        });
        assert_eq!(switched, 1);
    }

    #[test]
    fn refused_retests_double_the_wait_up_to_64_minutes() {
        let selection = Selection::new();
        let mut now = Instant::now();
        selection.fall_back(now);
        now += minutes(1);
        let mut delays = Vec::new();
        for _ in 0..7 {
            assert_eq!(selection.route(now), Route::Retest);
            let delay = selection.retest_refused(now);
            delays.push(delay.as_secs() / 60);
            now += delay;
        }
        assert_eq!(delays, [2, 4, 8, 16, 32, 64, 64]);
    }

    #[test]
    fn a_retest_that_gets_a_tile_moves_back_and_resets_the_ladder() {
        let selection = Selection::new();
        let t0 = Instant::now();
        selection.fall_back(t0);
        selection.route(t0 + minutes(1));
        selection.retest_refused(t0 + minutes(1));
        selection.route(t0 + minutes(3));
        selection.retest_succeeded();
        assert_eq!(selection.active(), AppleHost::Gspe11);
        assert_eq!(selection.route(t0 + minutes(3)), Route::Gspe11);
        let t1 = t0 + minutes(10);
        assert!(selection.fall_back(t1));
        assert_eq!(
            selection.route(t1 + minutes(1)),
            Route::Retest,
            "a minute again"
        );
    }

    #[test]
    fn an_inconclusive_retest_keeps_its_rung() {
        let selection = Selection::new();
        let t0 = Instant::now();
        selection.fall_back(t0);
        selection.route(t0 + minutes(1));
        assert_eq!(selection.retest_refused(t0 + minutes(1)), minutes(2));
        selection.route(t0 + minutes(3));
        assert_eq!(selection.retest_inconclusive(t0 + minutes(3)), minutes(2));
    }

    #[test]
    fn a_gspe11_answer_resets_the_unreachable_streak() {
        let selection = Selection::new();
        let now = Instant::now();
        assert!(!selection.gspe11_unreachable(now));
        assert!(!selection.gspe11_unreachable(now));
        selection.gspe11_answered();
        assert!(!selection.gspe11_unreachable(now));
        assert!(!selection.gspe11_unreachable(now));
        assert_eq!(selection.active(), AppleHost::Gspe11);
        assert_eq!(selection.route(now), Route::Gspe11);
    }

    #[test]
    fn three_unreachable_in_a_row_switch_once_and_retest_after_a_minute() {
        let selection = Selection::new();
        let t0 = Instant::now();
        assert!(!selection.gspe11_unreachable(t0));
        assert!(!selection.gspe11_unreachable(t0));
        assert!(selection.gspe11_unreachable(t0), "the third switches");
        assert!(!selection.gspe11_unreachable(t0), "already switched");
        assert!(!selection.fall_back(t0), "already switched");
        assert_eq!(selection.active(), AppleHost::SatCdn);
        assert_eq!(selection.route(t0 + Duration::from_secs(59)), Route::SatCdn);
        assert_eq!(selection.route(t0 + minutes(1)), Route::Retest);
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn concurrent_unreachable_answers_switch_once() {
        let selection = Selection::new();
        let now = Instant::now();
        let switched = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..12)
                .map(|_| scope.spawn(|| selection.gspe11_unreachable(now)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|&switched| switched)
                .count()
        });
        assert_eq!(switched, 1);
        assert_eq!(selection.active(), AppleHost::SatCdn);
    }

    #[test]
    fn a_retest_success_starts_a_fresh_streak() {
        let selection = Selection::new();
        let t0 = Instant::now();
        for _ in 0..UNREACHABLE_BEFORE_FALLBACK {
            selection.gspe11_unreachable(t0);
        }
        selection.route(t0 + minutes(1));
        selection.retest_succeeded();
        assert!(!selection.gspe11_unreachable(t0 + minutes(2)));
        assert!(!selection.gspe11_unreachable(t0 + minutes(2)));
        assert_eq!(selection.active(), AppleHost::Gspe11);
    }

    #[test]
    fn a_pinned_selection_never_falls_back_on_unreachable() {
        let t0 = Instant::now();
        for host in [AppleHost::Gspe11, AppleHost::SatCdn] {
            let selection = Selection::pinned(host);
            for _ in 0..10 {
                assert!(!selection.gspe11_unreachable(t0));
                selection.gspe11_answered();
            }
            assert_eq!(selection.active(), host);
        }
    }

    #[test]
    fn a_pinned_selection_never_moves() {
        let selection = Selection::pinned(AppleHost::SatCdn);
        let t0 = Instant::now();
        assert!(selection.is_pinned());
        assert!(!selection.fall_back(t0));
        assert_eq!(selection.route(t0 + minutes(500)), Route::SatCdn);
        assert_eq!(selection.active(), AppleHost::SatCdn);
        let selection = Selection::pinned(AppleHost::Gspe11);
        assert!(!selection.fall_back(t0));
        assert_eq!(selection.route(t0), Route::Gspe11);
    }
}
