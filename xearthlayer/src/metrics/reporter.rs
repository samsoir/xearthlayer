//! Metrics reporting layer.
//!
//! This module provides the trait and implementations for transforming
//! aggregated metrics state into presentation formats.
//!
//! # Architecture
//!
//! Reporters read from the shared state handle and produce output in various
//! formats. The trait allows for multiple reporter implementations:
//!
//! - [`TuiReporter`]: Transforms state into [`TelemetrySnapshot`] for the TUI
//! - Future: `PrometheusReporter`, `JsonReporter`, etc.
//!
//! # Example
//!
//! ```ignore
//! let reporter = TuiReporter::new();
//! let snapshot = reporter.report(&state, &history);
//! ```

use super::daemon::MetricsStateSnapshot;
use super::snapshot::TelemetrySnapshot;
use super::state::{AggregatedState, TimeSeriesHistory};

// =============================================================================
// Reporter Trait
// =============================================================================

/// Trait for metrics reporters.
///
/// Reporters transform raw aggregated state into presentation formats.
/// Each reporter produces a specific output type tailored to its use case.
pub trait MetricsReporter {
    /// The output type produced by this reporter.
    type Output;

    /// Transforms aggregated state into the output format.
    ///
    /// # Arguments
    ///
    /// * `state` - The aggregated counters and gauges
    /// * `history` - The time-series history for sparklines
    fn report(&self, state: &AggregatedState, history: &TimeSeriesHistory) -> Self::Output;

    /// Convenience method to report from a snapshot.
    fn report_snapshot(&self, snapshot: &MetricsStateSnapshot) -> Self::Output {
        self.report(&snapshot.state, &snapshot.history)
    }
}

// =============================================================================
// TUI Reporter
// =============================================================================

/// Reporter that produces [`TelemetrySnapshot`] for the TUI dashboard.
///
/// This is the primary reporter used by the CLI to display real-time metrics.
/// It transforms the raw state into the format expected by the TUI components.
#[derive(Clone, Debug, Default)]
pub struct TuiReporter {
    // Configuration fields can be added here if needed
    // e.g., memory_cache_max, disk_cache_max for percentage calculations
}

impl TuiReporter {
    /// Creates a new TUI reporter.
    pub fn new() -> Self {
        Self {}
    }
}

impl MetricsReporter for TuiReporter {
    type Output = TelemetrySnapshot;

    fn report(&self, state: &AggregatedState, history: &TimeSeriesHistory) -> TelemetrySnapshot {
        let uptime = state.uptime();
        let uptime_secs = uptime.as_secs_f64().max(0.001);

        // Calculate cache hit rates
        let memory_total = state.memory_cache_hits + state.memory_cache_misses;
        let memory_hit_rate = if memory_total > 0 {
            state.memory_cache_hits as f64 / memory_total as f64
        } else {
            0.0
        };

        let fuse_memory_total = state.fuse_memory_cache_hits + state.fuse_memory_cache_misses;
        let fuse_memory_hit_rate = if fuse_memory_total > 0 {
            state.fuse_memory_cache_hits as f64 / fuse_memory_total as f64
        } else {
            0.0
        };

        let dds_disk_total = state.dds_disk_cache_hits + state.dds_disk_cache_misses;
        let dds_disk_hit_rate = if dds_disk_total > 0 {
            state.dds_disk_cache_hits as f64 / dds_disk_total as f64
        } else {
            0.0
        };

        let fuse_dds_disk_total = state.fuse_dds_disk_cache_hits + state.fuse_dds_disk_cache_misses;
        let fuse_dds_disk_hit_rate = if fuse_dds_disk_total > 0 {
            state.fuse_dds_disk_cache_hits as f64 / fuse_dds_disk_total as f64
        } else {
            0.0
        };

        let chunk_disk_total = state.chunk_disk_cache_hits + state.chunk_disk_cache_misses;
        let chunk_disk_hit_rate = if chunk_disk_total > 0 {
            state.chunk_disk_cache_hits as f64 / chunk_disk_total as f64
        } else {
            0.0
        };

        // Get latest rates from history, or calculate from totals
        let bytes_per_second = history
            .network_throughput
            .last()
            .unwrap_or(state.bytes_downloaded as f64 / uptime_secs);

        let jobs_per_second = history
            .job_rate
            .last()
            .unwrap_or(state.jobs_completed as f64 / uptime_secs);

        let chunks_per_second = if uptime_secs > 0.0 {
            state.chunks_downloaded as f64 / uptime_secs
        } else {
            0.0
        };

        let fuse_jobs_per_second = if uptime_secs > 0.0 {
            state.fuse_jobs_submitted as f64 / uptime_secs
        } else {
            0.0
        };

        TelemetrySnapshot {
            uptime,

            // FUSE metrics
            fuse_tiles_served: state.fuse_tiles_served,
            fuse_tiles_incomplete: state.fuse_tiles_incomplete,
            fuse_tiles_failed: state.fuse_tiles_failed,
            fuse_requests_active: state.fuse_requests_active as usize,
            fuse_requests_waiting: state.fuse_requests_waiting as usize,

            // Job metrics
            jobs_submitted: state.jobs_submitted,
            fuse_jobs_submitted: state.fuse_jobs_submitted,
            jobs_completed: state.jobs_completed,
            jobs_failed: state.jobs_failed,
            jobs_timed_out: state.jobs_timed_out,
            jobs_active: state.jobs_active as usize,
            jobs_coalesced: state.jobs_coalesced,

            // Download metrics
            chunks_downloaded: state.chunks_downloaded,
            chunks_failed: state.chunks_failed,
            chunks_retried: state.chunks_retried,
            bytes_downloaded: state.bytes_downloaded,
            downloads_active: state.downloads_active as usize,

            // Cache metrics
            memory_cache_hits: state.memory_cache_hits,
            memory_cache_misses: state.memory_cache_misses,
            memory_cache_hit_rate: memory_hit_rate,
            fuse_memory_cache_hits: state.fuse_memory_cache_hits,
            fuse_memory_cache_misses: state.fuse_memory_cache_misses,
            fuse_memory_cache_hit_rate: fuse_memory_hit_rate,
            memory_cache_size_bytes: state.memory_cache_size_bytes,
            dds_disk_cache_hits: state.dds_disk_cache_hits,
            dds_disk_cache_misses: state.dds_disk_cache_misses,
            dds_disk_cache_hit_rate: dds_disk_hit_rate,
            fuse_dds_disk_cache_hits: state.fuse_dds_disk_cache_hits,
            fuse_dds_disk_cache_misses: state.fuse_dds_disk_cache_misses,
            fuse_dds_disk_cache_hit_rate: fuse_dds_disk_hit_rate,
            dds_disk_cache_size_bytes: state.dds_disk_cache_size_bytes,
            dds_disk_bytes_read: state.dds_disk_bytes_read,
            chunk_disk_cache_hits: state.chunk_disk_cache_hits,
            chunk_disk_cache_misses: state.chunk_disk_cache_misses,
            chunk_disk_cache_hit_rate: chunk_disk_hit_rate,
            chunk_disk_cache_size_bytes: state.chunk_disk_cache_size_bytes,
            chunk_disk_bytes_written: state.chunk_disk_bytes_written,
            dds_disk_bytes_written: state.dds_disk_bytes_written,
            chunk_disk_bytes_read: state.chunk_disk_bytes_read,

            // Encode metrics
            encodes_completed: state.encodes_completed,
            encodes_active: state.encodes_active as usize,
            bytes_encoded: state.bytes_encoded,

            // Computed rates
            jobs_per_second,
            fuse_jobs_per_second,
            chunks_per_second,
            bytes_per_second,
            peak_bytes_per_second: state.peak_bytes_per_second,

            // Timing totals (convert from microseconds to milliseconds)
            total_download_time_ms: state.download_time_us / 1000,
            total_assembly_time_ms: state.assembly_time_us / 1000,
            total_encode_time_ms: state.encode_time_us / 1000,

            // Lane metrics
            fuse_recent: state.fuse_recent,
            fuse_session_timeouts: state.fuse_session_timeouts,
            demand_in_flight: state.demand_in_flight,
            prefetch_paused: state.prefetch_paused,
            prefetch_lane_load: state.prefetch_lane_load,
            prefetch_lane_running: state.prefetch_lane_running,
            prefetch_lane_queued: state.prefetch_lane_queued,
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn create_test_state() -> AggregatedState {
        let mut state = AggregatedState::new();
        state.chunks_downloaded = 1000;
        state.chunks_failed = 10;
        state.chunks_retried = 25;
        state.bytes_downloaded = 50_000_000;

        state.memory_cache_hits = 30;
        state.memory_cache_misses = 70;
        state.dds_disk_cache_hits = 200;
        state.dds_disk_cache_misses = 800;

        state.jobs_submitted = 100;
        state.fuse_jobs_submitted = 80;
        state.jobs_completed = 90;
        state.jobs_failed = 5;
        state.jobs_timed_out = 3;
        state.jobs_active = 2;
        state.jobs_coalesced = 10;

        state.encodes_completed = 90;
        state.bytes_encoded = 900_000_000;

        state.download_time_us = 120_000_000; // 120 seconds
        state.assembly_time_us = 15_000_000; // 15 seconds
        state.encode_time_us = 45_000_000; // 45 seconds

        state
    }

    #[test]
    fn test_tui_reporter_carries_lane_state() {
        let mut state = create_test_state();
        state.fuse_recent = crate::metrics::RecentFuseDemand {
            latency: Some(crate::metrics::LatencySummary {
                median_us: 40_000,
                p95_us: 90_000,
                max_us: 120_000,
                count: 7,
            }),
            counts: crate::metrics::DemandCounts {
                cached: 30,
                generated: 7,
                timeouts: 1,
            },
            since_last_wait: Some(Duration::from_secs(12)),
        };
        state.demand_in_flight = 3;
        state.prefetch_paused = true;
        state.prefetch_lane_load = 0.25;
        state.prefetch_lane_running = 9;
        state.prefetch_lane_queued = 11;

        let snapshot = TuiReporter::new().report(&state, &TimeSeriesHistory::default());

        assert_eq!(snapshot.fuse_recent, state.fuse_recent);
        assert_eq!(snapshot.demand_in_flight, 3);
        assert!(snapshot.prefetch_paused);
        assert_eq!(snapshot.prefetch_lane_load, 0.25);
        assert_eq!(snapshot.prefetch_lane_running, 9);
        assert_eq!(snapshot.prefetch_lane_queued, 11);
    }

    #[test]
    fn test_tui_reporter_basic() {
        let state = create_test_state();
        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();

        let snapshot = reporter.report(&state, &history);

        assert_eq!(snapshot.chunks_downloaded, 1000);
        assert_eq!(snapshot.chunks_failed, 10);
        assert_eq!(snapshot.jobs_completed, 90);
        assert_eq!(snapshot.encodes_completed, 90);
    }

    #[test]
    fn test_cache_hit_rate_calculation() {
        let state = create_test_state();
        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();

        let snapshot = reporter.report(&state, &history);

        // Memory: 30 / (30 + 70) = 0.3
        assert!((snapshot.memory_cache_hit_rate - 0.3).abs() < 0.001);

        // DDS Disk: 200 / (200 + 800) = 0.2
        assert!((snapshot.dds_disk_cache_hit_rate - 0.2).abs() < 0.001);
    }

    #[test]
    fn test_cache_hit_rate_zero_total() {
        let state = AggregatedState::new();
        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();

        let snapshot = reporter.report(&state, &history);

        // Should be 0.0, not NaN
        assert_eq!(snapshot.memory_cache_hit_rate, 0.0);
        assert_eq!(snapshot.dds_disk_cache_hit_rate, 0.0);
        assert_eq!(snapshot.chunk_disk_cache_hit_rate, 0.0);
    }

    #[test]
    fn test_fuse_dds_disk_cache_hit_rate_exposed_on_snapshot() {
        // Regression for #171: snapshot must expose FUSE-only DDS disk hit rate
        // and underlying hit/miss counts, computed from `fuse_dds_disk_cache_*`
        // counters (not the aggregate ones that include prefetch traffic).
        let mut state = AggregatedState::new();
        state.dds_disk_cache_hits = 200; // aggregate
        state.dds_disk_cache_misses = 800;
        state.fuse_dds_disk_cache_hits = 80; // FUSE only
        state.fuse_dds_disk_cache_misses = 20;

        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();
        let snapshot = reporter.report(&state, &history);

        assert_eq!(snapshot.fuse_dds_disk_cache_hits, 80);
        assert_eq!(snapshot.fuse_dds_disk_cache_misses, 20);
        assert!(
            (snapshot.fuse_dds_disk_cache_hit_rate - 0.8).abs() < 0.001,
            "expected fuse rate 0.8, got {}",
            snapshot.fuse_dds_disk_cache_hit_rate
        );
        // Aggregate still reflects the combined counts
        assert!(
            (snapshot.dds_disk_cache_hit_rate - 0.2).abs() < 0.001,
            "aggregate rate should remain unchanged"
        );
    }

    #[test]
    fn test_fuse_dds_disk_cache_hit_rate_zero_total() {
        let state = AggregatedState::new();
        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();
        let snapshot = reporter.report(&state, &history);
        assert_eq!(snapshot.fuse_dds_disk_cache_hit_rate, 0.0);
    }

    #[test]
    fn test_fuse_memory_cache_counts_exposed_on_snapshot() {
        // Regression for #171: the snapshot must expose FUSE-only memory hit/miss
        // counts so the cache widget can render X-Plane's actual experience
        // rather than aggregate totals diluted by prefetch traffic.
        let mut state = AggregatedState::new();
        state.memory_cache_hits = 150; // aggregate (FUSE + prefetch)
        state.memory_cache_misses = 50;
        state.fuse_memory_cache_hits = 90; // FUSE only
        state.fuse_memory_cache_misses = 10;

        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();
        let snapshot = reporter.report(&state, &history);

        assert_eq!(
            snapshot.fuse_memory_cache_hits, 90,
            "snapshot must carry FUSE-only memory hit count"
        );
        assert_eq!(
            snapshot.fuse_memory_cache_misses, 10,
            "snapshot must carry FUSE-only memory miss count"
        );
        // Aggregate fields should remain unchanged — still useful as diagnostics.
        assert_eq!(snapshot.memory_cache_hits, 150);
        assert_eq!(snapshot.memory_cache_misses, 50);
    }

    #[test]
    fn test_timing_conversion() {
        let state = create_test_state();
        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();

        let snapshot = reporter.report(&state, &history);

        // Microseconds to milliseconds
        assert_eq!(snapshot.total_download_time_ms, 120_000);
        assert_eq!(snapshot.total_assembly_time_ms, 15_000);
        assert_eq!(snapshot.total_encode_time_ms, 45_000);
    }

    #[test]
    fn test_rates_from_history() {
        let state = create_test_state();
        let mut history = TimeSeriesHistory::new(10);

        // Push some rate samples
        history.network_throughput.push(1_000_000.0); // 1 MB/s
        history.job_rate.push(5.0); // 5 jobs/sec

        let reporter = TuiReporter::new();
        let snapshot = reporter.report(&state, &history);

        // Should use the latest history values
        assert!((snapshot.bytes_per_second - 1_000_000.0).abs() < 0.001);
        assert!((snapshot.jobs_per_second - 5.0).abs() < 0.001);
    }

    #[test]
    fn test_report_snapshot_convenience() {
        let state = create_test_state();
        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();

        let metrics_snapshot = MetricsStateSnapshot { state, history };

        let result = reporter.report_snapshot(&metrics_snapshot);
        assert_eq!(result.chunks_downloaded, 1000);
    }

    #[test]
    fn test_snapshot_uptime() {
        let mut state = AggregatedState::new();
        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();
        let ten_seconds = Duration::from_secs(10);
        state.uptime_start -= ten_seconds;

        let snapshot = reporter.report(&state, &history);
        assert!(snapshot.uptime >= ten_seconds);
    }

    #[test]
    fn test_chunk_disk_cache_size_uses_absolute_value() {
        let mut state = AggregatedState::new();
        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();

        // Set the authoritative chunk disk cache size (from LRU index)
        state.chunk_disk_cache_size_bytes = 5_000_000_000;

        // These legacy fields should NOT affect the reported size
        state.initial_disk_cache_bytes = 1_000_000_000;
        state.chunk_disk_bytes_written = 10_000_000_000;
        state.disk_bytes_evicted = 500_000_000;

        let snapshot = reporter.report(&state, &history);

        // Should use the absolute value, not the formula
        assert_eq!(
            snapshot.chunk_disk_cache_size_bytes, 5_000_000_000,
            "Reporter should use chunk_disk_cache_size_bytes directly, not initial+written-evicted"
        );
    }

    #[test]
    fn reporter_carries_dds_disk_bytes_written() {
        let mut state = AggregatedState::new();
        let history = TimeSeriesHistory::default();
        let reporter = TuiReporter::new();

        // Distinct values so a swapped mapping cannot pass.
        state.chunk_disk_bytes_written = 111;
        state.dds_disk_bytes_written = 222;

        let snapshot = reporter.report(&state, &history);

        assert_eq!(snapshot.chunk_disk_bytes_written, 111);
        assert_eq!(snapshot.dds_disk_bytes_written, 222);
    }
}
