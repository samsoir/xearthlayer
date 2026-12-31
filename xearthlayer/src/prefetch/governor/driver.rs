//! The governor's driver (#475): every [`DRIVER_PERIOD`] it reads X-Plane's
//! state, shows the governor an [`Observation`], sets the prefetch lane's
//! admission rate to the governor's [`Limit`] and publishes its status for
//! the dashboard and the 60 s sample. The frame rate is trusted only while
//! X-Plane's telemetry is connected (the sim state keeps its last values
//! after X-Plane goes away) and X-Plane is not paused, in replay or loading
//! scenery.

use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{GovernorStatus, Limit, Observation, PrefetchGovernor};
use crate::aircraft_position::web_api::sim_state::SimState;
use crate::aircraft_position::web_api::SharedSimState;
use crate::executor::AdmissionControl;
use crate::metrics::MetricsClient;

/// How often the governor is shown X-Plane's state.
pub const DRIVER_PERIOD: Duration = Duration::from_millis(500);

/// Whether X-Plane's telemetry is connected now.
pub type Connected = Box<dyn Fn() -> bool + Send + Sync>;

/// What the governor is shown at `at`: X-Plane's frame rate, trusted only
/// when `connected` and X-Plane is not paused, in replay or loading
/// scenery, and the prefetch tiles admitted since the last observation.
pub fn observation(at: Instant, sim: &SimState, connected: bool, admitted: u64) -> Observation {
    let trusted = connected && !sim.paused && !sim.replay && !sim.scenery_loading;
    Observation::new(at, admitted).with_frame_rate(sim.frame_rate, trusted)
}

/// `status` as the `Prefetch sample` reads it: its state word and its
/// limit, 0 while open.
fn report(metrics: &MetricsClient, status: &GovernorStatus) {
    metrics.prefetch_governor(status.sample_state(), status.limit.unwrap_or(0.0));
}

/// A governor's name and status now, as the dashboard reads them.
#[derive(Debug, Clone, PartialEq)]
pub struct GovernorReading {
    pub name: &'static str,
    pub status: GovernorStatus,
}

/// Where a running governor's status is read, every tick.
#[derive(Debug, Clone)]
pub struct GovernorView {
    name: &'static str,
    status: watch::Receiver<GovernorStatus>,
}

impl GovernorView {
    /// The governor's name and status now.
    pub fn read(&self) -> GovernorReading {
        GovernorReading {
            name: self.name,
            status: self.status.borrow().clone(),
        }
    }
}

/// Feeds a governor and applies its limit.
pub struct GovernorDriver {
    governor: Box<dyn PrefetchGovernor>,
    sim_state: SharedSimState,
    connected: Connected,
    admission: AdmissionControl,
    status: watch::Sender<GovernorStatus>,
    metrics: Option<MetricsClient>,
    /// Tile jobs admitted as of the last tick.
    admitted_before: u64,
}

impl GovernorDriver {
    /// `governor`, shown `sim_state` and the prefetch lane's admissions,
    /// setting its rate; and the view its status is read from.
    pub fn new(
        governor: Box<dyn PrefetchGovernor>,
        sim_state: SharedSimState,
        connected: Connected,
        admission: AdmissionControl,
    ) -> (Self, GovernorView) {
        let (status, receiver) = watch::channel(governor.status());
        let view = GovernorView {
            name: governor.name(),
            status: receiver,
        };
        let admitted_before = admission.admitted_tiles();
        let driver = Self {
            governor,
            sim_state,
            connected,
            admission,
            status,
            metrics: None,
            admitted_before,
        };
        (driver, view)
    }

    /// Reports the state and limit to the metrics, for the 60 s `Prefetch
    /// sample`: the status now, at once, so a governor that never changes
    /// from its first status is still heard (`none` means no governor),
    /// then each change.
    pub fn with_metrics(mut self, metrics: MetricsClient) -> Self {
        report(&metrics, &self.status.borrow());
        self.metrics = Some(metrics);
        self
    }

    /// One observation at `now`: the governor's limit, applied to the lane,
    /// and its status, published.
    pub fn tick(&mut self, now: Instant) -> Limit {
        let sim = self
            .sim_state
            .read()
            .map(|state| *state)
            .unwrap_or_default();
        let total = self.admission.admitted_tiles();
        let admitted = total.saturating_sub(self.admitted_before);
        self.admitted_before = total;
        let limit = self
            .governor
            .observe(&observation(now, &sim, (self.connected)(), admitted));
        self.admission.set_rate(limit.tiles_per_second());
        let status = self.governor.status();
        let changed = self.status.send_if_modified(|shown| {
            let changed = *shown != status;
            if changed {
                *shown = status.clone();
            }
            changed
        });
        if let (true, Some(metrics)) = (changed, &self.metrics) {
            report(metrics, &status);
        }
        limit
    }

    /// Ticks every [`DRIVER_PERIOD`] until `shutdown`, then opens the lane.
    pub async fn run(mut self, shutdown: CancellationToken) {
        let mut interval = tokio::time::interval(DRIVER_PERIOD);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    self.tick(Instant::now());
                }
            }
        }
        self.admission.set_rate(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aircraft_position::web_api::shared_sim_state;
    use crate::executor::JobCounts;
    use crate::prefetch::governor::GovernorLight;
    use std::sync::{Arc, Mutex};

    /// A governor that answers what it is told and keeps what it was shown.
    struct Scripted {
        shown: Arc<Mutex<Vec<Observation>>>,
        answer: Arc<Mutex<Limit>>,
    }

    impl PrefetchGovernor for Scripted {
        fn name(&self) -> &'static str {
            "scripted"
        }
        fn observe(&mut self, observation: &Observation) -> Limit {
            self.shown.lock().unwrap().push(*observation);
            *self.answer.lock().unwrap()
        }
        fn status(&self) -> GovernorStatus {
            let limit = self.answer.lock().unwrap().tiles_per_second();
            GovernorStatus {
                light: if limit.is_some() {
                    GovernorLight::Yellow
                } else {
                    GovernorLight::Green
                },
                limit,
                share: limit.map(|_| 0.5),
                note: None,
            }
        }
    }

    type Script = (Arc<Mutex<Vec<Observation>>>, Arc<Mutex<Limit>>);

    fn scripted(answer: Limit) -> (Box<dyn PrefetchGovernor>, Script) {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let answer = Arc::new(Mutex::new(answer));
        let governor = Scripted {
            shown: Arc::clone(&shown),
            answer: Arc::clone(&answer),
        };
        (Box::new(governor), (shown, answer))
    }

    /// The frame rate is trusted only while X-Plane is connected and flies:
    /// not paused, in replay or loading scenery.
    #[test]
    fn the_frame_rate_is_trusted_only_while_x_plane_flies() {
        let at = Instant::now();
        let flying = SimState {
            frame_rate: Some(45),
            ..SimState::default()
        };
        let seen = observation(at, &flying, true, 7);
        assert_eq!(
            (seen.frame_rate, seen.trusted, seen.admitted),
            (Some(45), true, 7)
        );
        assert!(!observation(at, &flying, false, 0).trusted, "disconnected");
        for state in [
            SimState {
                paused: true,
                ..flying
            },
            SimState {
                replay: true,
                ..flying
            },
            SimState {
                scenery_loading: true,
                ..flying
            },
        ] {
            assert!(!observation(at, &state, true, 0).trusted, "{state:?}");
        }
    }

    /// A tick shows the governor X-Plane's state and the prefetch tiles the
    /// lane admitted since the last, sets the lane's rate to its limit and
    /// publishes its status (#475).
    #[test]
    fn a_tick_observes_applies_the_limit_and_publishes_the_status() {
        let sim = shared_sim_state();
        sim.write().unwrap().frame_rate = Some(24);
        let counts = JobCounts::default();
        let (rate_tx, rate_rx) = tokio::sync::watch::channel(None);
        let admission = AdmissionControl::new(rate_tx, counts.clone());
        let (governor, (shown, answer)) = scripted(Limit::TilesPerSecond(12.0));
        let (mut driver, view) =
            GovernorDriver::new(governor, Arc::clone(&sim), Box::new(|| true), admission);
        for _ in 0..3 {
            counts.tile_admitted();
        }
        let t0 = Instant::now();
        assert_eq!(driver.tick(t0), Limit::TilesPerSecond(12.0));
        assert_eq!(*rate_rx.borrow(), Some(12.0));
        let reading = view.read();
        assert_eq!(reading.name, "scripted");
        assert_eq!(reading.status.limit, Some(12.0));
        counts.tile_admitted();
        *answer.lock().unwrap() = Limit::Open;
        driver.tick(t0 + DRIVER_PERIOD);
        assert_eq!(*rate_rx.borrow(), None, "open");
        let shown = shown.lock().unwrap();
        assert_eq!(shown[0].admitted, 3);
        assert_eq!(shown[1].admitted, 1, "since the last tick");
        assert_eq!((shown[0].frame_rate, shown[0].trusted), (Some(24), true));
        assert_eq!(shown[1].at, t0 + DRIVER_PERIOD);
    }

    /// The whole path, governor to executor: a limit the driver applies
    /// holds the prefetch executor's tile jobs, the executor's admissions
    /// reach the next observation, and an open limit lets the rest in.
    /// Paused clock, no sleep.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn the_drivers_limit_holds_the_lanes_tile_jobs() {
        use crate::executor::{
            ExecutorConfig, Job, JobConcurrencyLimits, JobExecutor, JobId, Priority, Task,
            TILE_GENERATION_GROUP,
        };
        struct TileJob(u32);
        impl Job for TileJob {
            fn id(&self) -> JobId {
                JobId::new(format!("tile-{}", self.0))
            }
            fn name(&self) -> &str {
                "TileJob"
            }
            fn priority(&self) -> Priority {
                Priority::PREFETCH
            }
            fn concurrency_group(&self) -> Option<&str> {
                Some(TILE_GENERATION_GROUP)
            }
            fn create_tasks(&self) -> Vec<Box<dyn Task>> {
                Vec::new()
            }
        }
        let (rate_tx, rate_rx) = tokio::sync::watch::channel(None);
        let (executor, submitter) = JobExecutor::new(
            ExecutorConfig {
                job_concurrency_limits: JobConcurrencyLimits::empty()
                    .with_group(TILE_GENERATION_GROUP, 16),
                ..ExecutorConfig::default()
            }
            .with_admission_rate(rate_rx),
        );
        let admission = AdmissionControl::new(rate_tx, executor.job_counts.clone());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let run = tokio::spawn(executor.run(shutdown.clone()));
        let sim = shared_sim_state();
        sim.write().unwrap().frame_rate = Some(20);
        let (governor, (shown, answer)) = scripted(Limit::TilesPerSecond(1.0));
        let (mut driver, _view) =
            GovernorDriver::new(governor, sim, Box::new(|| true), admission.clone());
        driver.tick(Instant::now());
        // The executor reads the new rate before the jobs arrive: its loop
        // takes a submission before a rate change.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        let _tiles: Vec<_> = (0..3).map(|i| submitter.submit(TileJob(i))).collect();
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        assert_eq!(admission.admitted_tiles(), 0, "held by the limit");
        *answer.lock().unwrap() = Limit::Open;
        driver.tick(Instant::now());
        for _ in 0..10_000 {
            if admission.admitted_tiles() == 3 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(admission.admitted_tiles(), 3, "open: all admitted");
        driver.tick(Instant::now());
        assert_eq!(shown.lock().unwrap().last().unwrap().admitted, 3);
        shutdown.cancel();
        let _ = run.await;
    }

    /// The 60 s sample hears from the governor from the start, not only on a
    /// change: a governor that keeps its first status (X-Plane never
    /// connected) still reports, so `governor=none` means no governor.
    /// Then each change is reported, and a tick with no change is not.
    #[test]
    fn the_metrics_hear_the_first_status_then_each_change() {
        use crate::metrics::{MetricEvent, MetricsClient};
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (rate_tx, _rate_rx) = tokio::sync::watch::channel(None);
        let admission = AdmissionControl::new(rate_tx, JobCounts::default());
        let (governor, (_shown, answer)) = scripted(Limit::Open);
        let (driver, _view) =
            GovernorDriver::new(governor, shared_sim_state(), Box::new(|| true), admission);
        let mut driver = driver.with_metrics(MetricsClient::new(tx));
        let mut reported = || match rx.try_recv() {
            Ok(MetricEvent::PrefetchGovernor { state, limit }) => Some((state, limit)),
            Ok(other) => panic!("unexpected {other:?}"),
            Err(_) => None,
        };
        assert_eq!(reported(), Some(("open", 0.0)), "the first status");
        let t0 = Instant::now();
        driver.tick(t0);
        assert_eq!(reported(), None, "no change, no report");
        *answer.lock().unwrap() = Limit::TilesPerSecond(12.0);
        driver.tick(t0 + DRIVER_PERIOD);
        assert_eq!(reported(), Some(("limiting", 12.0)), "a change");
        assert_eq!(reported(), None);
    }

    /// A driver stopped by its shutdown opens the lane it was limiting.
    #[tokio::test]
    async fn a_stopped_driver_opens_the_lane() {
        use futures::FutureExt;
        let (rate_tx, rate_rx) = tokio::sync::watch::channel(None);
        let admission = AdmissionControl::new(rate_tx, JobCounts::default());
        let (governor, _script) = scripted(Limit::TilesPerSecond(5.0));
        let (mut driver, _view) =
            GovernorDriver::new(governor, shared_sim_state(), Box::new(|| true), admission);
        driver.tick(Instant::now());
        assert_eq!(*rate_rx.borrow(), Some(5.0), "limiting");

        let shutdown = CancellationToken::new();
        shutdown.cancel();
        assert_eq!(driver.run(shutdown).now_or_never(), Some(()), "it ends");
        assert_eq!(*rate_rx.borrow(), None, "the lane is open");
    }

    /// The driver ticks every half second until shut down, and leaves the
    /// lane open.
    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn the_driver_runs_until_shutdown_and_leaves_the_lane_open() {
        let (rate_tx, rate_rx) = tokio::sync::watch::channel(None);
        let admission = AdmissionControl::new(rate_tx, JobCounts::default());
        let (governor, (shown, _answer)) = scripted(Limit::TilesPerSecond(5.0));
        let (driver, _view) =
            GovernorDriver::new(governor, shared_sim_state(), Box::new(|| true), admission);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(driver.run(shutdown.clone()));
        for _ in 0..3 {
            tokio::time::advance(DRIVER_PERIOD).await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
        }
        assert!(shown.lock().unwrap().len() >= 3);
        assert_eq!(*rate_rx.borrow(), Some(5.0));
        shutdown.cancel();
        task.await.unwrap();
        assert_eq!(
            *rate_rx.borrow(),
            None,
            "the lane is open once the driver ends"
        );
    }
}
