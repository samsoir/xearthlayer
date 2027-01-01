//! The prefetch lane's admission rate (#475): the executor takes a token
//! from a [`TokenBucket`] for each tile job it admits, refilled at the rate
//! a prefetch governor sets through [`AdmissionControl`]. Cache GC jobs
//! need no token. Without a rate the bucket admits every job at once.

use tokio::sync::watch;
use tokio::time::{Duration, Instant};

use super::JobCounts;

/// Seconds of the rate a bucket holds at most.
const BURST_SECONDS: f64 = 1.0;
/// Token counts this close to a whole one count as it: refills are sums of
/// fractions.
const EPSILON: f64 = 1e-9;

/// A rate that admits: a positive, finite number of tokens a second; any
/// other admits everything (a governor never sets one, and a zero rate
/// would hold the lane for good).
fn usable(rate: Option<f64>) -> Option<f64> {
    rate.filter(|r| r.is_finite() && *r > 0.0)
}

/// Tokens refilled at a rate, at most one second's worth (and at least
/// one token), taken one per admitted tile job.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    rate: Option<f64>,
    tokens: f64,
    at: Instant,
}

impl TokenBucket {
    /// The longest a bucket says to wait for a token: a tiny positive rate
    /// would otherwise ask for more than a `Duration` holds, and a panic in
    /// the executor's loop. Waking after it finds no token and waits again.
    pub const MAX_WAIT: Duration = Duration::from_secs(3600);

    /// At `rate` from `now`, with no token yet; `None` admits everything.
    pub fn new(rate: Option<f64>, now: Instant) -> Self {
        Self {
            rate: usable(rate),
            tokens: 0.0,
            at: now,
        }
    }

    fn capacity(rate: f64) -> f64 {
        (rate * BURST_SECONDS).max(1.0)
    }

    fn refill(&mut self, now: Instant) {
        if let Some(rate) = self.rate {
            let earned = now.saturating_duration_since(self.at).as_secs_f64() * rate;
            self.tokens = (self.tokens + earned).min(Self::capacity(rate));
        }
        self.at = now;
    }

    /// The rate from `now` on: what the old rate earned is kept (up to the
    /// new capacity); from open, there is no token yet, so a cut holds at
    /// once.
    pub fn set_rate(&mut self, rate: Option<f64>, now: Instant) {
        if self.rate.is_some() {
            self.refill(now);
        } else {
            self.tokens = 0.0;
            self.at = now;
        }
        let rate = usable(rate);
        if let Some(rate) = rate {
            self.tokens = self.tokens.min(Self::capacity(rate));
        }
        self.rate = rate;
    }

    /// Admits through `admit` with a token at `now`: `admit` runs only when
    /// a token is there (always without a rate), and the token is taken only
    /// when it returns `Some`. One step, so a job held for something else
    /// (its group's permit) spends no token, and a job held for a token
    /// takes nothing `admit` would hand out.
    pub fn take_with<T>(&mut self, now: Instant, admit: impl FnOnce() -> Option<T>) -> Option<T> {
        if self.rate.is_none() {
            return admit();
        }
        self.refill(now);
        if self.tokens < 1.0 - EPSILON {
            return None;
        }
        let admitted = admit()?;
        self.tokens = (self.tokens - 1.0).max(0.0);
        Some(admitted)
    }

    /// How long from `now` until a token is there, at most
    /// [`Self::MAX_WAIT`]; `None` when one is, or there is no rate. Rounded
    /// up to whole nanoseconds, at least one: rounded to the nearest, a wait
    /// could end half a nanosecond before the token, or be zero, and the
    /// executor would wake to find none and wait again.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        let rate = self.rate?;
        let earned = now.saturating_duration_since(self.at).as_secs_f64() * rate;
        let missing = 1.0 - (self.tokens + earned);
        (missing > EPSILON).then(|| {
            let nanos = (missing / rate * 1e9).ceil();
            if nanos.is_finite() && nanos < Self::MAX_WAIT.as_nanos() as f64 {
                Duration::from_nanos((nanos as u64).max(1))
            } else {
                Self::MAX_WAIT
            }
        })
    }

    /// The instant a token is there, at most [`Self::MAX_WAIT`] after the
    /// bucket was last refilled; `None` when one was there then, or there
    /// is no rate. An instant and not a wait read from a fresh clock: a
    /// token that has come due since is still due, so a timer set for it
    /// fires at once rather than not being set.
    pub fn due(&self) -> Option<Instant> {
        self.wait(self.at).map(|wait| self.at + wait)
    }

    /// The rate, tokens a second; `None` when it admits everything.
    pub fn rate(&self) -> Option<f64> {
        self.rate
    }
}

/// The prefetch lane's admission, as a governor's driver sees it (#475):
/// the rate it admits tile jobs at, and how many it has admitted.
#[derive(Clone, Debug)]
pub struct AdmissionControl {
    rate: watch::Sender<Option<f64>>,
    counts: JobCounts,
}

impl AdmissionControl {
    /// Sets the rate through `rate`, the sender of the lane executor's
    /// `admission_rate`, and counts through the executor's `counts`.
    pub fn new(rate: watch::Sender<Option<f64>>, counts: JobCounts) -> Self {
        Self { rate, counts }
    }

    /// Tile jobs a second the lane admits from now; `None` as fast as they
    /// come. Only a change is sent, so the executor wakes for a new rate
    /// alone.
    pub fn set_rate(&self, tiles_per_second: Option<f64>) {
        self.rate.send_if_modified(|rate| {
            let changed = *rate != tiles_per_second;
            *rate = tiles_per_second;
            changed
        });
    }

    /// Tile jobs the lane has admitted since it started.
    pub fn admitted_tiles(&self) -> u64 {
        self.counts.admitted_tiles()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Takes a token for a job that needs nothing else.
    fn take(bucket: &mut TokenBucket, now: Instant) -> bool {
        bucket.take_with(now, || Some(())).is_some()
    }

    #[test]
    fn an_open_bucket_admits_everything() {
        let t0 = Instant::now();
        let mut bucket = TokenBucket::new(None, t0);
        assert!((0..1000).all(|_| take(&mut bucket, t0)));
        assert_eq!(bucket.wait(t0), None);
    }

    /// A rate admits one job per token and says when the next is due; a
    /// rate set from open starts with none, so a cut takes hold at once.
    #[test]
    fn a_rate_admits_one_job_a_token() {
        let t0 = Instant::now();
        let mut bucket = TokenBucket::new(Some(2.0), t0);
        assert!(!take(&mut bucket, t0));
        assert_eq!(bucket.wait(t0), Some(ms(500)));
        assert!(!take(&mut bucket, t0 + ms(499)));
        assert!(take(&mut bucket, t0 + ms(500)));
        assert!(!take(&mut bucket, t0 + ms(500)));
        assert!(take(&mut bucket, t0 + ms(1000)));
        let mut cut = TokenBucket::new(None, t0);
        cut.set_rate(Some(1.0), t0 + ms(5000));
        assert!(!take(&mut cut, t0 + ms(5000)), "no token saved while open");
    }

    /// A token is due at an instant, not after a wait read from a fresh
    /// clock: read after it has passed it is still the same instant, so a
    /// timer set for it fires at once. A bucket refilled with a token there
    /// (a job held for its permit) has none due.
    #[test]
    fn a_token_is_due_at_an_instant_that_stays_due() {
        let t0 = Instant::now();
        let mut bucket = TokenBucket::new(Some(2.0), t0);
        assert_eq!(bucket.due(), Some(t0 + ms(500)));
        assert!(take(&mut bucket, t0 + ms(500)));
        assert_eq!(bucket.due(), Some(t0 + ms(1000)));
        assert_eq!(bucket.take_with(t0 + ms(1000), || None::<()>), None);
        assert_eq!(bucket.due(), None, "a token is there");
        assert_eq!(TokenBucket::new(None, t0).due(), None);
        assert_eq!(
            TokenBucket::new(Some(1e-20), t0).due(),
            Some(t0 + TokenBucket::MAX_WAIT)
        );
    }

    /// At the instant a token is due, it is there: the wait is rounded up
    /// to whole nanoseconds, at least one, never to the nearest, which put
    /// `due` up to half a nanosecond early (one more turn on a real clock,
    /// a spin on tokio's paused one).
    #[test]
    fn at_the_due_instant_a_token_is_there() {
        for rate in [3.0, 7.0, 0.3, 13.7, 1.0 / 3.0, 3e8, 7e8, 1e12] {
            let t0 = Instant::now();
            let mut bucket = TokenBucket::new(Some(rate), t0);
            let due = bucket.due().expect("no token at the start");
            assert!(due > t0, "{rate}: a wait of at least a nanosecond");
            assert!(take(&mut bucket, due), "{rate}: no token at due");
        }
    }

    /// A token is taken only for what is admitted: no admission is tried
    /// without a token, and one that fails (a full group) keeps it.
    /// Catches: a token spent on a job held for its permit, a permit taken
    /// for a job held for a token.
    #[test]
    fn a_token_is_taken_only_for_what_is_admitted() {
        let t0 = Instant::now();
        let mut bucket = TokenBucket::new(Some(1.0), t0);
        let mut asked = false;
        let admitted = bucket.take_with(t0, || {
            asked = true;
            Some(())
        });
        assert_eq!(admitted, None);
        assert!(!asked, "no token: nothing asked");
        let t1 = t0 + ms(1000);
        assert_eq!(bucket.take_with(t1, || None::<()>), None);
        assert!(take(&mut bucket, t1), "the token was kept");
        assert!(!take(&mut bucket, t1));
        let mut open = TokenBucket::new(None, t0);
        assert_eq!(open.take_with(t0, || None::<()>), None, "open: as admitted");
    }

    /// Tokens pile up for one second of the rate at most, and a slow rate
    /// still holds one.
    #[test]
    fn tokens_pile_up_one_second_at_most() {
        let t0 = Instant::now();
        let mut fast = TokenBucket::new(Some(4.0), t0);
        let later = t0 + ms(60_000);
        assert_eq!((0..5).filter(|_| take(&mut fast, later)).count(), 4);
        let mut slow = TokenBucket::new(Some(0.5), t0);
        assert_eq!((0..3).filter(|_| take(&mut slow, later)).count(), 1);
        assert_eq!(slow.wait(later), Some(ms(2000)));
    }

    /// A new rate keeps what the old one earned.
    #[test]
    fn a_new_rate_keeps_the_tokens_earned() {
        let t0 = Instant::now();
        let mut bucket = TokenBucket::new(Some(1.0), t0);
        bucket.set_rate(Some(10.0), t0 + ms(500));
        assert!(
            take(&mut bucket, t0 + ms(550)),
            "0.5 earned at 1/s, 0.5 at 10/s"
        );
        assert_eq!(bucket.rate(), Some(10.0));
        bucket.set_rate(None, t0 + ms(600));
        assert!(take(&mut bucket, t0 + ms(600)));
    }

    /// A rate that is not a positive number admits everything: a governor
    /// never sets one, and a zero rate would hold the lane for good.
    #[test]
    fn a_rate_that_is_not_positive_admits_everything() {
        let t0 = Instant::now();
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let mut bucket = TokenBucket::new(Some(rate), t0);
            assert!(take(&mut bucket, t0), "{rate}");
        }
    }

    /// A tiny positive rate is a long wait, never a panic in the executor's
    /// loop: the wait is capped at [`TokenBucket::MAX_WAIT`].
    #[test]
    fn a_tiny_rate_waits_at_most_the_cap() {
        let t0 = Instant::now();
        for rate in [1e-20, 1e-300, f64::MIN_POSITIVE, 1e-6] {
            let mut bucket = TokenBucket::new(Some(rate), t0);
            assert!(!take(&mut bucket, t0), "{rate}");
            assert_eq!(bucket.wait(t0), Some(TokenBucket::MAX_WAIT), "{rate}");
        }
        let bucket = TokenBucket::new(Some(1.0), t0);
        assert_eq!(bucket.wait(t0), Some(ms(1000)), "under the cap: exact");
    }

    /// Only a change is sent: the executor is woken by a new rate, not by
    /// every tick of the driver.
    #[test]
    fn the_control_sends_only_a_change() {
        let (tx, mut rx) = watch::channel(None);
        let control = AdmissionControl::new(tx, JobCounts::default());
        control.set_rate(Some(4.0));
        assert!(rx.has_changed().unwrap());
        let _ = rx.borrow_and_update();
        control.set_rate(Some(4.0));
        assert!(!rx.has_changed().unwrap());
        assert_eq!(*rx.borrow(), Some(4.0));
        assert_eq!(control.admitted_tiles(), 0);
    }
}
