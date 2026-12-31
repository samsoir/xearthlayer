//! Telemetry processing utilities for the adaptive prefetch coordinator.
//!
//! This module provides helper functions for processing aircraft telemetry
//! data, including track extraction and cycle timing.

use std::time::{Duration, Instant};

use crate::prefetch::state::AircraftState;

/// Extract ground track from aircraft state.
///
/// Uses heading as track fallback until track derivation is fully integrated.
/// The design doc notes: "heading can be used as a fallback (less accurate
/// in crosswind conditions)".
///
/// # Future Enhancement
///
/// Track should be derived from successive GPS positions:
/// ```ignore
/// let track = atan2(delta_lon, delta_lat).to_degrees();
/// ```
///
/// This would provide true ground track instead of nose heading,
/// which differs in crosswind conditions.
pub fn extract_track(state: &AircraftState) -> f64 {
    // Use heading as track (fallback)
    state.heading as f64
}

/// Check if enough time has passed since the last cycle.
///
/// Used to rate-limit prefetch cycles to avoid excessive processing
/// when telemetry updates are very frequent.
///
/// # Arguments
///
/// * `last_cycle` - When the last prefetch cycle completed
/// * `min_interval` - Minimum time between cycles
///
/// # Returns
///
/// `true` if enough time has passed for a new cycle.
pub fn should_run_cycle(last_cycle: Instant, min_interval: Duration) -> bool {
    should_run_cycle_at(last_cycle, min_interval, Instant::now())
}

/// [`should_run_cycle`] at the instant `now`.
pub fn should_run_cycle_at(last_cycle: Instant, min_interval: Duration, now: Instant) -> bool {
    now.saturating_duration_since(last_cycle) >= min_interval
}

/// Check if telemetry is stale (no recent updates).
///
/// # Arguments
///
/// * `last_telemetry` - When telemetry was last received
/// * `stale_threshold` - How long without updates before considering stale
///
/// # Returns
///
/// `true` if telemetry is stale or was never received.
#[allow(dead_code)] // Public utility function for external use
pub fn is_telemetry_stale(last_telemetry: Option<Instant>, stale_threshold: Duration) -> bool {
    is_telemetry_stale_at(last_telemetry, stale_threshold, Instant::now())
}

/// [`is_telemetry_stale`] at the instant `now`.
///
/// Never-received telemetry is stale here. The runner's staleness tick has its
/// own rule (nothing received yet is not stale) and does not call this.
#[allow(dead_code)] // Public utility function for external use
pub fn is_telemetry_stale_at(
    last_telemetry: Option<Instant>,
    stale_threshold: Duration,
    now: Instant,
) -> bool {
    match last_telemetry {
        Some(last) => now.saturating_duration_since(last) > stale_threshold,
        None => true, // Never received = stale
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_track() {
        let state = AircraftState::new(53.5, 9.5, 90.0, 250.0, 35000.0, false);

        let track = extract_track(&state);

        // Track should be heading as f64
        assert!((track - 90.0).abs() < 0.001);
    }

    #[test]
    fn test_extract_track_north() {
        let state = AircraftState::new(53.5, 9.5, 0.0, 250.0, 35000.0, false);
        assert!((extract_track(&state) - 0.0).abs() < 0.001);
    }

    #[test]
    fn test_extract_track_south() {
        let state = AircraftState::new(53.5, 9.5, 180.0, 250.0, 35000.0, false);
        assert!((extract_track(&state) - 180.0).abs() < 0.001);
    }

    const SEC: Duration = Duration::from_secs(1);
    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn test_should_run_cycle_just_started() {
        let t0 = Instant::now();
        // Just started - should not run yet
        assert!(!should_run_cycle_at(t0, 2 * SEC, t0));
    }

    #[test]
    fn test_should_run_cycle_after_interval() {
        let t0 = Instant::now();
        // After interval - should run
        assert!(should_run_cycle_at(t0, 2 * SEC, t0 + 3 * SEC));
    }

    #[test]
    fn test_should_run_cycle_exactly_at_interval() {
        let t0 = Instant::now();
        // One tick short: no. At exactly the interval: yes.
        assert!(!should_run_cycle_at(t0, 2 * SEC, t0 + 2 * SEC - MS));
        assert!(should_run_cycle_at(t0, 2 * SEC, t0 + 2 * SEC));
    }

    #[test]
    fn test_is_telemetry_stale_none() {
        // Never received telemetry = stale
        assert!(is_telemetry_stale_at(None, 5 * SEC, Instant::now()));
    }

    #[test]
    fn test_is_telemetry_stale_fresh() {
        // Just received = not stale
        let t0 = Instant::now();
        assert!(!is_telemetry_stale_at(Some(t0), 5 * SEC, t0));
    }

    #[test]
    fn test_is_telemetry_stale_old() {
        // Old telemetry = stale
        let t0 = Instant::now();
        assert!(is_telemetry_stale_at(Some(t0), 5 * SEC, t0 + 10 * SEC));
    }

    #[test]
    fn test_is_telemetry_stale_just_under_threshold() {
        // Just under the threshold - should NOT be stale
        let t0 = Instant::now();
        assert!(
            !is_telemetry_stale_at(Some(t0), 5 * SEC, t0 + 4900 * MS),
            "Should not be stale when under threshold"
        );
        // At the threshold exactly: not stale either (strictly greater)
        assert!(!is_telemetry_stale_at(Some(t0), 5 * SEC, t0 + 5 * SEC));
    }

    #[test]
    fn test_is_telemetry_stale_just_over_threshold() {
        // Just over the threshold - should be stale
        let t0 = Instant::now();
        assert!(
            is_telemetry_stale_at(Some(t0), 5 * SEC, t0 + 5100 * MS),
            "Should be stale when over threshold"
        );
    }
}
