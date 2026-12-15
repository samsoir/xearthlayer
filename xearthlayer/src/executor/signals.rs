//! Signal processing for job control.
//!
//! This module handles signals sent to jobs: kill is the only one (#442).

use super::core::JobExecutor;
use super::handle::{JobStatus, Signal};
use super::telemetry::TelemetryEvent;

impl JobExecutor {
    /// Processes pending signals for all active jobs.
    ///
    /// **Kill** marks the job `Cancelled` and cancels its token, which
    /// [`JobHandle::kill`](super::JobHandle::kill) has already cancelled
    /// (#407): the signal only records the status.
    pub(crate) async fn process_signals(&mut self) {
        let mut jobs = self.active_jobs.lock().await;

        for (job_id, job) in jobs.iter_mut() {
            while let Ok(signal) = job.signal_rx.try_recv() {
                self.telemetry.emit(TelemetryEvent::JobSignalled {
                    job_id: job_id.clone(),
                    signal,
                });

                match signal {
                    Signal::Kill => {
                        job.update_status(JobStatus::Cancelled);
                        job.cancellation.cancel();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // Signal processing tests are in the integration tests
    // since they require full executor setup
}
