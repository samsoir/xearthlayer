//! Time-related utility functions.
//!
//! This module provides helpers for working with time types, particularly
//! conversions between different time representations.

use std::time::{Instant, SystemTime};

/// Convert a `SystemTime` to an `Instant`.
///
/// This is approximate since `Instant` doesn't have a fixed epoch.
/// The conversion calculates elapsed time from the `SystemTime` to now,
/// then subtracts that from the current `Instant`.
///
/// # Arguments
///
/// * `system_time` - The system time to convert
///
/// # Returns
///
/// `Some(Instant)` if the conversion succeeds, `None` if the resulting
/// instant would be before the process start (underflow).
///
/// # Example
///
/// ```
/// use std::time::SystemTime;
/// use xearthlayer::time::system_time_to_instant;
///
/// let file_mtime = SystemTime::now();
/// if let Some(instant) = system_time_to_instant(file_mtime) {
///     println!("File was modified {:?} ago", instant.elapsed());
/// }
/// ```
pub fn system_time_to_instant(system_time: SystemTime) -> Option<Instant> {
    system_time_to_instant_at(system_time, SystemTime::now(), Instant::now())
}

/// [`system_time_to_instant`] with both readings of "now" given.
///
/// `now_system` and `now_instant` must be the same moment on the two clocks.
pub fn system_time_to_instant_at(
    system_time: SystemTime,
    now_system: SystemTime,
    now_instant: Instant,
) -> Option<Instant> {
    match now_system.duration_since(system_time) {
        Ok(elapsed) => now_instant.checked_sub(elapsed),
        Err(_) => Some(now_instant), // Future time, use now
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn system_time_to_instant_now() {
        let s0 = SystemTime::now();
        let i0 = Instant::now();
        assert_eq!(system_time_to_instant_at(s0, s0, i0), Some(i0));
    }

    #[test]
    fn system_time_to_instant_past() {
        let s0 = SystemTime::now();
        let i0 = Instant::now();
        let minute = Duration::from_secs(60);
        assert_eq!(
            system_time_to_instant_at(s0 - minute, s0, i0),
            Some(
                i0.checked_sub(minute)
                    .expect("instant clock has a minute of history")
            )
        );
    }

    #[test]
    fn system_time_to_instant_future() {
        let s0 = SystemTime::now();
        let i0 = Instant::now();
        // Future times return now (not fail)
        let future = s0 + Duration::from_secs(60);
        assert_eq!(system_time_to_instant_at(future, s0, i0), Some(i0));
    }

    #[test]
    fn system_time_to_instant_before_the_instant_clock_is_none() {
        // The widest gap the two clocks can hold: more than any `Instant` can step back by.
        let reach = Duration::from_secs(i64::MAX as u64);
        let now_system = SystemTime::UNIX_EPOCH + reach;
        let long_ago = SystemTime::UNIX_EPOCH - reach;
        let i0 = Instant::now();
        assert!(
            i0.checked_sub(reach * 2).is_none(),
            "the gap must exceed the instant clock"
        );
        assert_eq!(system_time_to_instant_at(long_ago, now_system, i0), None);
    }
}
