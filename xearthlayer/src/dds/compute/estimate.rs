//! Running estimates of a duration (#475): a GPU's `L`, `H` and `P`, the
//! CPU's `C`, updated as tiles finish and read by every routing decision.
//! `L` alone is replaced, not averaged, by a sample that comes after it has
//! gone unsampled for [`LATENCY_STALE_AFTER`](super::LATENCY_STALE_AFTER).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A duration estimated from samples as they come: the first sample is
/// taken as it is, and each later one moves the estimate a fifth of the way
/// to it, so ten samples of a new level cover 89% of the step
/// (1 - 0.8^10). Read and written from any thread, the figure without a
/// lock.
///
/// It also keeps when it last took a sample or a seed
/// ([`age`](Self::age)): a figure nothing has sampled for a while may no
/// longer be true, and the router treats a GPU's `L` so. That time sits
/// behind a lock of its own, taken once per sample and once per reading.
///
/// An estimate built with [`replacing_after`](Self::replacing_after) takes
/// a sample that comes that long or longer after its last one as the
/// estimate, instead of moving a fifth of the way to it: the old figure
/// describes another time, and the new sample is the only current
/// evidence. A GPU's `L` is built so, because it goes unsampled while it
/// keeps demand tiles away; one wrong figure (a 1 s outlier takes 10 ms to
/// 208 ms) would otherwise need about ten such samples to recover.
#[derive(Debug, Default)]
pub struct RunningEstimate {
    /// Nanoseconds, at least one; 0 while there is no estimate.
    nanos: AtomicU64,
    /// When the estimate last took a sample or a seed.
    sampled: Mutex<Option<Instant>>,
    /// How old the last sample may be before a new one replaces the
    /// estimate; `None`: every sample is averaged in.
    replace_after: Option<Duration>,
}

impl RunningEstimate {
    /// How far each sample moves the estimate.
    pub const WEIGHT: f64 = 0.2;

    /// No estimate yet. Every sample is averaged in.
    pub fn new() -> Self {
        Self::default()
    }

    /// No estimate yet. A sample that comes `after` or longer after the
    /// last sample or seed replaces the estimate; sooner ones are averaged
    /// in.
    pub fn replacing_after(after: Duration) -> Self {
        Self {
            replace_after: Some(after),
            ..Self::default()
        }
    }

    /// The estimate, `None` before the first sample or seed.
    pub fn get(&self) -> Option<Duration> {
        match self.nanos.load(Ordering::Acquire) {
            0 => None,
            nanos => Some(Duration::from_nanos(nanos)),
        }
    }

    /// Sets the estimate to `value` when there is none: a start trial's
    /// figure, which the unit's own tiles then correct. A measured sample
    /// that came first is kept. A zero `value` is a failed measurement, not
    /// a real one, and is ignored: an empty estimate stays empty.
    pub fn seed(&self, value: Duration) {
        self.seed_at(value, Instant::now());
    }

    /// [`seed`](Self::seed), the trial having ended at `at`. A seed that
    /// fills the estimate is its first sample for [`age`](Self::age); one
    /// that changes nothing leaves the age alone.
    pub fn seed_at(&self, value: Duration, at: Instant) {
        if value.is_zero() {
            return;
        }
        let seeded = self
            .nanos
            .compare_exchange(0, nanos_of(value), Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if seeded {
            self.sampled_at(at);
        }
    }

    /// Moves the estimate towards `sample` by [`WEIGHT`](Self::WEIGHT), or
    /// takes it as the estimate when there is none or, built
    /// [`replacing_after`](Self::replacing_after), when the last sample or
    /// seed is that old. A zero `sample` is a failed measurement, not a real
    /// one, and is ignored: an empty estimate stays empty and an existing
    /// one keeps its value.
    pub fn record(&self, sample: Duration) {
        self.record_at(sample, Instant::now());
    }

    /// [`record`](Self::record), the sample taken at `at`. A sample older
    /// than the last one (two writers out of order) is never a late one.
    pub fn record_at(&self, sample: Duration, at: Instant) {
        if sample.is_zero() {
            return;
        }
        let sample = nanos_of(sample);
        // Held across the update, so two samples after a stale period do
        // not both replace: the first does, the second is averaged in.
        let mut sampled = self.sampled.lock().unwrap_or_else(PoisonError::into_inner);
        let replace = self.replace_after.is_some_and(|after| {
            sampled.is_some_and(|last| at.saturating_duration_since(last) >= after)
        });
        let _ = self
            .nanos
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                Some(if current == 0 || replace {
                    sample
                } else {
                    let moved = current as f64 + (sample as f64 - current as f64) * Self::WEIGHT;
                    (moved.round() as u64).max(1)
                })
            });
        note_sample(&mut sampled, at);
    }

    /// How long before `now` the estimate last took a sample or a seed;
    /// `None` while it has taken none. Zero samples and seeds that changed
    /// nothing do not count.
    pub fn age(&self, now: Instant) -> Option<Duration> {
        let sampled = *self.sampled.lock().unwrap_or_else(PoisonError::into_inner);
        sampled.map(|at| now.saturating_duration_since(at))
    }

    /// Notes a sample taken at `at`.
    fn sampled_at(&self, at: Instant) {
        note_sample(
            &mut self.sampled.lock().unwrap_or_else(PoisonError::into_inner),
            at,
        );
    }
}

/// Notes a sample taken at `at` in `sampled`; an earlier time than the last
/// one's (two writers out of order) changes nothing.
fn note_sample(sampled: &mut Option<Instant>, at: Instant) {
    if sampled.is_none_or(|last| at > last) {
        *sampled = Some(at);
    }
}

/// `d` in nanoseconds, at least one for any non-zero `d`: 0 stands for no
/// estimate.
fn nanos_of(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn the_first_sample_is_the_estimate() {
        let e = RunningEstimate::new();
        assert_eq!(e.get(), None);
        e.record(ms(10));
        assert_eq!(e.get(), Some(ms(10)));
    }

    /// "Follows a change within about ten tiles" (#475): after ten samples
    /// of a new level, 89% of the step is covered, and one sample moves it a
    /// fifth of the way.
    #[test]
    fn ten_samples_cover_most_of_a_step() {
        let e = RunningEstimate::new();
        e.record(ms(10));
        e.record(ms(20));
        assert_eq!(e.get(), Some(ms(12)));
        for _ in 0..9 {
            e.record(ms(20));
        }
        let after = e.get().unwrap();
        assert!(
            after >= Duration::from_micros(18_900) && after < ms(19),
            "{after:?}"
        );
    }

    #[test]
    fn a_seed_fills_an_empty_estimate_only() {
        let e = RunningEstimate::new();
        e.seed(ms(30));
        assert_eq!(e.get(), Some(ms(30)));
        e.seed(ms(5));
        assert_eq!(e.get(), Some(ms(30)), "a second seed changes nothing");
        let measured = RunningEstimate::new();
        measured.record(ms(7));
        measured.seed(ms(30));
        assert_eq!(
            measured.get(),
            Some(ms(7)),
            "a measured figure beats the trial's"
        );
    }

    #[test]
    fn a_zero_sample_is_not_an_estimate() {
        let e = RunningEstimate::new();
        e.record(Duration::ZERO);
        e.seed(Duration::ZERO);
        assert_eq!(e.get(), None);
        e.record(ms(10));
        e.record(Duration::ZERO);
        e.seed(Duration::ZERO);
        assert_eq!(e.get(), Some(ms(10)));
    }

    /// The age runs from the last sample, a seed that filled the estimate
    /// included; what changes nothing (a zero sample, a seed over a figure)
    /// does not make the figure younger.
    #[test]
    fn the_age_runs_from_the_last_sample() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let e = RunningEstimate::new();
        assert_eq!(e.age(at(0)), None, "never sampled");
        e.seed_at(ms(30), at(1));
        assert_eq!(e.age(at(5)), Some(Duration::from_secs(4)));
        e.seed_at(ms(5), at(6));
        e.record_at(Duration::ZERO, at(7));
        assert_eq!(e.age(at(8)), Some(Duration::from_secs(7)));
        e.record_at(ms(20), at(10));
        assert_eq!(e.age(at(40)), Some(Duration::from_secs(30)));
        assert_eq!(e.age(at(9)), Some(Duration::ZERO), "a reading before it");
        e.record_at(ms(20), at(2));
        assert_eq!(
            e.age(at(40)),
            Some(Duration::from_secs(30)),
            "an older sample arriving late"
        );
        let empty = RunningEstimate::new();
        empty.record_at(Duration::ZERO, at(1));
        assert_eq!(empty.age(at(2)), None);
    }

    /// An estimate built to replace after 30 s still moves a fifth of the
    /// way for a sample that follows the last one sooner.
    #[test]
    fn a_replacing_estimate_averages_a_sample_that_comes_in_time() {
        let t0 = Instant::now();
        let e = RunningEstimate::replacing_after(Duration::from_secs(30));
        e.record_at(ms(10), t0);
        e.record_at(ms(20), t0 + Duration::from_secs(29));
        assert_eq!(e.get(), Some(ms(12)));
    }

    /// A sample that comes 30 s or more after the last one (or after the
    /// seed that filled the estimate) replaces the estimate: the old figure
    /// describes another time.
    /// Catches: a stale figure averaged with the only current evidence.
    #[test]
    fn a_sample_after_the_replace_age_replaces_the_estimate() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let e = RunningEstimate::replacing_after(Duration::from_secs(30));
        e.record_at(ms(10), at(0));
        e.record_at(ms(20), at(30));
        assert_eq!(e.get(), Some(ms(20)));
        e.record_at(ms(10), at(31));
        assert_eq!(e.get(), Some(ms(18)), "the next one averages again");
        e.record_at(ms(30), at(20));
        assert_eq!(
            e.get(),
            Some(Duration::from_micros(20_400)),
            "a late sample older than the last is not a stale one"
        );
        let seeded = RunningEstimate::replacing_after(Duration::from_secs(30));
        seeded.seed_at(ms(30), at(0));
        seeded.record_at(ms(10), at(45));
        assert_eq!(seeded.get(), Some(ms(10)), "the trial's figure is old");
    }

    /// A 1 s outlier takes a 10 ms estimate to 208 ms; one sample 30 s
    /// later, when nothing else sampled it, brings it back to 10 ms, where
    /// averaging would have needed about ten such samples, 30 s apart.
    #[test]
    fn one_late_sample_recovers_from_an_outlier() {
        let t0 = Instant::now();
        let e = RunningEstimate::replacing_after(Duration::from_secs(30));
        e.record_at(ms(10), t0);
        e.record_at(ms(1000), t0);
        assert_eq!(e.get(), Some(ms(208)));
        e.record_at(ms(10), t0 + Duration::from_secs(30));
        assert_eq!(e.get(), Some(ms(10)));
    }

    /// A plain estimate averages every sample, however late.
    #[test]
    fn a_plain_estimate_never_replaces() {
        let t0 = Instant::now();
        let e = RunningEstimate::new();
        e.record_at(ms(10), t0);
        e.record_at(ms(20), t0 + Duration::from_secs(3600));
        assert_eq!(e.get(), Some(ms(12)));
    }

    #[test]
    fn a_sample_recorded_now_is_fresh() {
        let e = RunningEstimate::new();
        e.record(ms(10));
        let age = e.age(Instant::now()).expect("sampled");
        assert!(age < Duration::from_secs(5), "{age:?}");
    }
}
