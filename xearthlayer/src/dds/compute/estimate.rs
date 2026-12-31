//! Running estimates of a duration (#475): a GPU's `L`, `H` and `P`, the
//! CPU's `C`, updated as tiles finish and read by every routing decision.
//! `L` and `H` may be lowered at once: a sample that comes after one has
//! gone unsampled for [`LATENCY_STALE_AFTER`](super::LATENCY_STALE_AFTER)
//! makes it the lower of that sample and the average.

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
/// longer be true, and the router treats a GPU's `L` and `H` so. That time
/// sits behind a lock of its own, taken once per sample and once per
/// reading.
///
/// An estimate built with
/// [`lowered_at_once_after`](Self::lowered_at_once_after) may be lowered at
/// once by a late sample: one that comes that long or longer after its last
/// sample or seed makes the estimate the lower of that sample and the
/// average, so a lower one is taken whole and a higher one is averaged as
/// any other. A GPU's `L` and `H` are built so, because a figure that is
/// too high keeps demand tiles away and so goes unsampled; one 1 s outlier
/// takes 10 ms to 208 ms, and averaging would need about ten late samples,
/// 30 s apart, to undo it. A late sample is not believed whole when it is
/// higher: one slow tile after a quiet spell (an idle GPU at low clocks)
/// would send the rest of a burst to the CPU, and the start trial's seed
/// would fall to the first tile. A figure too low corrects itself by
/// averaging, since tiles keep going to that GPU.
#[derive(Debug, Default)]
pub struct RunningEstimate {
    /// Nanoseconds, at least one; 0 while there is no estimate.
    nanos: AtomicU64,
    /// When the estimate last took a sample or a seed.
    sampled: Mutex<Option<Instant>>,
    /// How old the last sample may be before a new one may lower the
    /// estimate at once; `None`: every sample is averaged in.
    lower_at_once_after: Option<Duration>,
}

impl RunningEstimate {
    /// How far each sample moves the estimate.
    pub const WEIGHT: f64 = 0.2;

    /// No estimate yet. Every sample is averaged in.
    pub fn new() -> Self {
        Self::default()
    }

    /// No estimate yet. A sample that comes `after` or longer after the
    /// last sample or seed makes the estimate the lower of that sample and
    /// the average; sooner ones are averaged in.
    pub fn lowered_at_once_after(after: Duration) -> Self {
        Self {
            lower_at_once_after: Some(after),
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
    /// takes it as the estimate when there is none. Built
    /// [`lowered_at_once_after`](Self::lowered_at_once_after), with the last
    /// sample or seed that old, the estimate becomes the lower of `sample`
    /// and that average. A zero `sample` is a failed measurement, not a real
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
        // Held across the update, so of two samples after a stale period
        // only the first is a late one.
        let mut sampled = self.sampled.lock().unwrap_or_else(PoisonError::into_inner);
        let late = self.lower_at_once_after.is_some_and(|after| {
            sampled.is_some_and(|last| at.saturating_duration_since(last) >= after)
        });
        let _ = self
            .nanos
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                Some(if current == 0 {
                    sample
                } else {
                    let moved = current as f64 + (sample as f64 - current as f64) * Self::WEIGHT;
                    let averaged = (moved.round() as u64).max(1);
                    if late {
                        averaged.min(sample)
                    } else {
                        averaged
                    }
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

    /// An estimate a late sample may lower at once still moves a fifth of
    /// the way for a sample that follows the last one sooner, a lower one
    /// included.
    #[test]
    fn a_sample_that_comes_in_time_is_averaged() {
        let t0 = Instant::now();
        let e = RunningEstimate::lowered_at_once_after(Duration::from_secs(30));
        e.record_at(ms(10), t0);
        e.record_at(ms(5), t0 + Duration::from_secs(29));
        assert_eq!(e.get(), Some(ms(9)));
    }

    /// A sample that comes 30 s or more after the last one (or after the
    /// seed that filled the estimate) and is lower than the average would
    /// be is taken whole: a figure kept high by its own staleness falls in
    /// one sample.
    /// Catches: a stale high figure averaged with the only current evidence.
    #[test]
    fn a_late_lower_sample_is_taken_whole() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let e = RunningEstimate::lowered_at_once_after(Duration::from_secs(30));
        e.record_at(ms(10), at(0));
        e.record_at(ms(5), at(30));
        assert_eq!(e.get(), Some(ms(5)));
        e.record_at(ms(10), at(31));
        assert_eq!(e.get(), Some(ms(6)), "the next one averages again");
        e.record_at(ms(30), at(20));
        assert_eq!(
            e.get(),
            Some(Duration::from_micros(10_800)),
            "a late sample older than the last is not a stale one"
        );
        let seeded = RunningEstimate::lowered_at_once_after(Duration::from_secs(30));
        seeded.seed_at(ms(30), at(0));
        seeded.record_at(ms(10), at(45));
        assert_eq!(seeded.get(), Some(ms(10)), "a trial figure too high");
    }

    /// A late sample higher than the estimate is averaged as any other:
    /// one slow tile after a quiet spell (an idle GPU at low clocks) moves a
    /// good figure a fifth of the way, never all of it.
    /// Catches: a late sample believed whatever its direction.
    #[test]
    fn a_late_higher_sample_is_averaged() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let e = RunningEstimate::lowered_at_once_after(Duration::from_secs(30));
        e.record_at(ms(10), at(0));
        e.record_at(ms(40), at(30));
        assert_eq!(e.get(), Some(ms(16)));
    }

    /// The start trial's seed is not wiped by a slow first tile, which
    /// usually comes more than 30 s after the start.
    #[test]
    fn a_slow_first_tile_after_the_seed_is_averaged() {
        let t0 = Instant::now();
        let e = RunningEstimate::lowered_at_once_after(Duration::from_secs(30));
        e.seed_at(ms(10), t0);
        e.record_at(ms(40), t0 + Duration::from_secs(45));
        assert_eq!(e.get(), Some(ms(16)));
    }

    /// A 1 s outlier takes a 10 ms estimate to 208 ms; one sample 30 s
    /// later, when nothing else sampled it, brings it back to 10 ms, where
    /// averaging would have needed about ten such samples, 30 s apart.
    #[test]
    fn one_late_sample_recovers_from_an_outlier() {
        let t0 = Instant::now();
        let e = RunningEstimate::lowered_at_once_after(Duration::from_secs(30));
        e.record_at(ms(10), t0);
        e.record_at(ms(1000), t0);
        assert_eq!(e.get(), Some(ms(208)));
        e.record_at(ms(10), t0 + Duration::from_secs(30));
        assert_eq!(e.get(), Some(ms(10)));
    }

    /// A plain estimate averages every sample, however late.
    #[test]
    fn a_plain_estimate_averages_every_sample_however_late() {
        let t0 = Instant::now();
        let e = RunningEstimate::new();
        e.record_at(ms(10), t0);
        e.record_at(ms(20), t0 + Duration::from_secs(3600));
        assert_eq!(e.get(), Some(ms(12)));
    }

    /// `record` stamps its sample with the time of the call: bracketed by
    /// two readings of the clock, its age at the second is no more than the
    /// time between them, and at the first it is none (an age saturates).
    /// Catches: `record` stamping anything but the time of the call.
    #[test]
    fn a_sample_recorded_now_is_stamped_between_two_readings() {
        let e = RunningEstimate::new();
        let before = Instant::now();
        e.record(ms(10));
        let after = Instant::now();
        assert!(e.age(after).expect("sampled") <= after - before);
        assert_eq!(e.age(before), Some(Duration::ZERO));
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn a_sample_recorded_now_is_fresh() {
        let e = RunningEstimate::new();
        e.record(ms(10));
        let age = e.age(Instant::now()).expect("sampled");
        assert!(age < Duration::from_secs(5), "{age:?}");
    }
}
