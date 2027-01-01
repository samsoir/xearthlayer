//! Metrics collection and reporting system.
//!
//! This module provides a 3-layer architecture for metrics:
//!
//! 1. **Emission Layer** ([`MetricsClient`]) - Fire-and-forget event emission
//! 2. **Aggregation Layer** ([`MetricsDaemon`]) - Independent event processing
//! 3. **Reporting Layer** ([`MetricsReporter`]) - Transform data for presentation

mod client;
mod daemon;
mod event;
mod latency;
mod memory_probe;
mod optional;
mod recent;
mod reporter;
mod snapshot;
mod state;
mod system;

pub use client::MetricsClient;
pub(crate) use daemon::MEMORY_SAMPLE_INTERVAL;
pub use daemon::{MetricsDaemon, MetricsStateSnapshot, SharedMetricsState};
pub use event::{FuseTileAnswer, MetricEvent};
pub use latency::{LatencyHistogram, LatencySummary, LatencyWindow};
pub use memory_probe::{
    configure_allocator, log_allocator_environment, log_malloc_trim_at_shutdown, AllocatorConfig,
    AllocatorSample, MemoryProbe, MemorySample, ProcessMemoryProbe,
};
pub use optional::{EncodeGuard, OptionalMetrics};
pub use recent::{DemandCounts, RecentFuseDemand, RECENT_SAMPLES, RECENT_WINDOW};
pub use reporter::{MetricsReporter, TuiReporter};
pub use snapshot::TelemetrySnapshot;
pub use state::{AggregatedState, RingBuffer, TimeSeriesHistory, DEFAULT_HISTORY_CAPACITY};
pub use system::MetricsSystem;
