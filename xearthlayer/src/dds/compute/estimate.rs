//! Running estimates of a duration (#475): a GPU's `L` and `P`, the CPU's
//! `C`, updated as tiles finish and read by every routing decision.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A duration estimated from samples as they come: the first sample is
/// taken as it is, and each later one moves the estimate a fifth of the way
/// to it, so ten samples of a new level cover 89% of the step
/// (1 - 0.8^10). Read and written from any thread, without a lock.
#[derive(Debug, Default)]
pub struct RunningEstimate {
    /// Nanoseconds, at least one; 0 while there is no estimate.
    nanos: AtomicU64,
}

impl RunningEstimate {
    /// How far each sample moves the estimate.
    pub const WEIGHT: f64 = 0.2;

    /// No estimate yet.
    pub fn new() -> Self {
        Self::default()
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
        if value.is_zero() {
            return;
        }
        let _ =
            self.nanos
                .compare_exchange(0, nanos_of(value), Ordering::AcqRel, Ordering::Acquire);
    }

    /// Moves the estimate towards `sample` by [`WEIGHT`](Self::WEIGHT), or
    /// takes it as the estimate when there is none. A zero `sample` is a
    /// failed measurement, not a real one, and is ignored: an empty estimate
    /// stays empty and an existing one keeps its value.
    pub fn record(&self, sample: Duration) {
        if sample.is_zero() {
            return;
        }
        let sample = nanos_of(sample);
        let _ = self
            .nanos
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                Some(if current == 0 {
                    sample
                } else {
                    let moved = current as f64 + (sample as f64 - current as f64) * Self::WEIGHT;
                    (moved.round() as u64).max(1)
                })
            });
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
}
