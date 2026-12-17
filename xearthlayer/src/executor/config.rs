//! Executor configuration.
//!
//! This module contains the [`ExecutorConfig`] struct and related constants
//! for configuring the job executor.

use super::concurrency::JobConcurrencyLimits;
use super::resource_pool::ResourcePoolConfig;

// =============================================================================
// Configuration Constants
// =============================================================================

/// Default job receiver channel capacity.
pub const DEFAULT_JOB_CHANNEL_CAPACITY: usize = 256;

/// Default signal channel capacity per job.
pub const DEFAULT_SIGNAL_CHANNEL_CAPACITY: usize = 16;

/// Default maximum concurrent tasks (across all resource types).
pub const DEFAULT_MAX_CONCURRENT_TASKS: usize = 128;

// =============================================================================
// Executor Configuration
// =============================================================================

/// Configuration for the job executor.
#[derive(Clone, Debug)]
pub struct ExecutorConfig {
    /// Resource pool configuration.
    pub resource_pools: ResourcePoolConfig,

    /// Job receiver channel capacity.
    pub job_channel_capacity: usize,

    /// Maximum concurrent tasks the executor will dispatch.
    pub max_concurrent_tasks: usize,

    /// Job concurrency limits by group.
    ///
    /// Jobs can declare a concurrency group via `Job::concurrency_group()`.
    /// This limits how many jobs in that group can run simultaneously,
    /// creating back-pressure for balanced pipeline flow.
    pub job_concurrency_limits: JobConcurrencyLimits,

    /// Optional admission gate. While it reads `true`, the executor admits no
    /// queued job; jobs already admitted run all their tasks. `None` (the
    /// default) means always open. The prefetch lane is gated by demand (#296).
    /// The gate's sender must outlive the executor: once it drops, the gate
    /// keeps its last value, so a gate dropped while paused never reopens.
    pub admission_gate: Option<tokio::sync::watch::Receiver<bool>>,

    /// Optional admission rate (#475), tile jobs a second, set by a prefetch
    /// governor's driver through
    /// [`AdmissionControl`](super::AdmissionControl). While it reads
    /// `Some`, a job of the tile-generation group is admitted only with a
    /// token from a bucket refilled at that rate; other jobs (cache GC)
    /// pass. `None`, or no receiver (the default), admits as jobs come. The
    /// demand lane has none: demand is never limited.
    pub admission_rate: Option<tokio::sync::watch::Receiver<Option<f64>>>,
}

impl ExecutorConfig {
    /// Gates job admission on `gate`: `true` pauses admission.
    pub fn with_admission_gate(mut self, gate: tokio::sync::watch::Receiver<bool>) -> Self {
        self.admission_gate = Some(gate);
        self
    }

    /// Admits tile jobs at the rate `rate` reads (#475).
    pub fn with_admission_rate(mut self, rate: tokio::sync::watch::Receiver<Option<f64>>) -> Self {
        self.admission_rate = Some(rate);
        self
    }
}

impl Default for ExecutorConfig {
    fn default() -> Self {
        Self {
            resource_pools: ResourcePoolConfig::default(),
            job_channel_capacity: DEFAULT_JOB_CHANNEL_CAPACITY,
            max_concurrent_tasks: DEFAULT_MAX_CONCURRENT_TASKS,
            job_concurrency_limits: JobConcurrencyLimits::new(),
            admission_gate: None,
            admission_rate: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_executor_config_default() {
        let config = ExecutorConfig::default();
        assert_eq!(config.job_channel_capacity, DEFAULT_JOB_CHANNEL_CAPACITY);
        assert_eq!(config.max_concurrent_tasks, DEFAULT_MAX_CONCURRENT_TASKS);
    }

    #[test]
    fn test_executor_config_clone() {
        let config = ExecutorConfig::default();
        let cloned = config.clone();
        assert_eq!(cloned.job_channel_capacity, config.job_channel_capacity);
    }
}
