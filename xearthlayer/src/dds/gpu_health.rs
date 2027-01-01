//! Health of the GPU encoder (#420): whether the GPU worker can still encode
//! tiles, read by the encoder before each tile and by the dashboard on every
//! tick.
//!
//! The health starts [`GpuHealth::Healthy`] and turns
//! [`GpuHealth::Failed`] once, for good (there is no respawn): on a panic the
//! worker loop caught, on a device lost for a reason other than an explicit
//! `Device::destroy` ([`device_lost`]), or when too many of the worker's
//! tiles in a row miss their deadline or fail (`gpu_channel::HangRule`). The
//! first failure's reason is kept; whoever records it logs the one WARN. From
//! then on every tile is handed back to its caller, which encodes it on the
//! CPU (`DdsEncoder`'s fallback compressor, ISPC in the service).
//!
//! A GPU can also be failed as **stuck** (#529, [`fail_stuck`]): its oldest
//! tile in flight has run past `dds::compute::STUCK_AFTER`, so its worker
//! may never answer again. Besides failing the health, that tells every
//! caller still waiting for the worker to stop waiting ([`stuck`]): the
//! worker that would hand their tiles back is the one that is stuck.
//!
//! [`fail_stuck`]: SharedGpuHealth::fail_stuck
//! [`stuck`]: SharedGpuHealth::stuck

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

/// What the GPU encoder is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuHealth {
    /// The GPU worker is encoding tiles.
    Healthy,
    /// The GPU worker has stopped; every tile is encoded on the CPU for the
    /// rest of the session.
    Failed {
        /// Why: the panic's message, the device-lost message, or the missed
        /// deadlines and failed tiles.
        reason: String,
    },
}

/// The GPU encoder's health, shared by the worker, the device-lost callback,
/// the channel's callers and the dashboard. Cloning shares it.
///
/// Reads take no lock: the reason is set once, in a [`OnceLock`]. The
/// failure can also be awaited ([`failed`](Self::failed)), as the idle GPU
/// worker does (#423).
#[derive(Clone, Debug, Default)]
pub struct SharedGpuHealth {
    reason: Arc<OnceLock<String>>,
    /// Cancelled once the reason is set.
    failed: CancellationToken,
    /// Set once the GPU is found stuck (#529), before the health fails:
    /// whoever sees the failure that `fail_stuck` makes sees this too.
    stuck_marked: Arc<AtomicBool>,
    /// Cancelled once the GPU is found stuck, after the health failed, so
    /// a caller it wakes reads the reason.
    stuck: CancellationToken,
}

impl SharedGpuHealth {
    /// A healthy GPU.
    pub fn new() -> Self {
        Self::default()
    }

    /// The health now.
    pub fn health(&self) -> GpuHealth {
        match self.failure() {
            None => GpuHealth::Healthy,
            Some(reason) => GpuHealth::Failed {
                reason: reason.to_string(),
            },
        }
    }

    /// Why the GPU failed, or `None` while it is healthy.
    pub fn failure(&self) -> Option<&str> {
        self.reason.get().map(String::as_str)
    }

    /// Whether the GPU has failed.
    pub fn is_failed(&self) -> bool {
        self.reason.get().is_some()
    }

    /// Resolves once the GPU has failed, at once if it already has. Needs
    /// no runtime: the idle worker awaits it on its own thread (#423).
    pub async fn failed(&self) {
        self.failed.cancelled().await
    }

    /// Records that the GPU failed for `reason`. The first call turns the
    /// health Failed, logs the one WARN and returns `true`; later calls keep
    /// the first reason, log nothing and return `false`.
    pub fn fail(&self, reason: impl Into<String>) -> bool {
        self.fail_with(reason.into())
    }

    /// Records that the GPU is stuck (#529): its worker has held a tile
    /// past `dds::compute::STUCK_AFTER` and may never answer again. Fails
    /// the health for `reason` as [`fail`](Self::fail) does (a GPU that had
    /// already failed keeps its first reason), then wakes every caller
    /// waiting for the worker ([`stuck`](Self::stuck)). `true` on the call
    /// that found it stuck first.
    ///
    /// The order is load-bearing: stuck is marked first, so a worker that
    /// sees this failure and then asks [`is_stuck`](Self::is_stuck) is
    /// told yes and leaks its device rather than drop it on a hung GPU;
    /// the latch callers await is set last, so they read the reason.
    pub fn fail_stuck(&self, reason: impl Into<String>) -> bool {
        let first = !self.stuck_marked.swap(true, Ordering::SeqCst);
        self.fail_with(reason.into());
        self.stuck.cancel();
        first
    }

    /// Whether the GPU was found stuck (#529): true from the start of
    /// [`fail_stuck`](Self::fail_stuck), before its failure is visible.
    pub fn is_stuck(&self) -> bool {
        self.stuck_marked.load(Ordering::SeqCst)
    }

    /// Resolves once the GPU is found stuck, at once if it already was.
    /// Needs no runtime: a caller waiting for its worker's reply under
    /// `pollster` awaits it too.
    pub async fn stuck(&self) {
        self.stuck.cancelled().await
    }

    /// [`fail`](Self::fail), not generic, so the WARN has one callsite.
    fn fail_with(&self, reason: String) -> bool {
        let mut first = false;
        let reason = self.reason.get_or_init(|| {
            first = true;
            reason
        });
        if first {
            self.failed.cancel();
            tracing::warn!(
                reason = %reason,
                "GPU encoder failed, encoding on CPU (ISPC) for the rest of the session"
            );
        }
        first
    }
}

/// What the device-lost callback registered by
/// [`create_gpu_device`](super::create_gpu_device) does: a device lost
/// for [`wgpu::DeviceLostReason::Unknown`] (a driver reset or fault) fails
/// the GPU with `message`; [`wgpu::DeviceLostReason::Destroyed`] follows only
/// an explicit `Device::destroy`, which XEarthLayer never calls, and is
/// logged only.
pub fn device_lost(health: &SharedGpuHealth, reason: wgpu::DeviceLostReason, message: &str) {
    match reason {
        wgpu::DeviceLostReason::Unknown => {
            health.fail(format!("GPU device lost: {message}"));
        }
        wgpu::DeviceLostReason::Destroyed => {
            // Not the shorthand `message`: that field is the event's own
            // message, and wgpu's would replace "GPU device destroyed".
            tracing::info!(detail = message, "GPU device destroyed");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// An event's level and fields.
    #[derive(Clone, Debug)]
    pub(crate) struct Event {
        pub level: tracing::Level,
        pub fields: HashMap<String, String>,
    }

    impl Event {
        pub fn message(&self) -> Option<&str> {
            self.fields.get("message").map(String::as_str)
        }
    }

    /// Collects every event it sees, with its level.
    struct Layer(Arc<Mutex<Vec<Event>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Layer {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Visitor<'a>(&'a mut HashMap<String, String>);
            impl tracing::field::Visit for Visitor<'_> {
                fn record_debug(&mut self, field: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                    self.0.insert(field.name().to_string(), format!("{v:?}"));
                }
                fn record_str(&mut self, field: &tracing::field::Field, v: &str) {
                    self.0.insert(field.name().to_string(), v.to_string());
                }
            }
            let mut fields = HashMap::new();
            event.record(&mut Visitor(&mut fields));
            self.0.lock().unwrap().push(Event {
                level: *event.metadata().level(),
                fields,
            });
        }
    }

    /// The events emitted on this thread while `f` runs.
    ///
    /// Only for events no other test emits from its own threads: a callsite
    /// caches its interest when first hit, and while one scoped dispatcher
    /// exists tracing-core asks only the hitting thread's, so a callsite
    /// first hit elsewhere can stay "never" here. The one WARN of a failure,
    /// which every worker-loop test can emit, is counted in a process of its
    /// own (`tests/gpu_fallback_warning.rs`).
    pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<Event>) {
        use tracing_subscriber::layer::SubscriberExt;
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Layer(Arc::clone(&events)));
        let out = tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            f()
        });
        let captured = events.lock().unwrap().clone();
        (out, captured)
    }

    pub(crate) fn warnings(events: &[Event]) -> Vec<&Event> {
        events
            .iter()
            .filter(|e| e.level == tracing::Level::WARN)
            .collect()
    }

    #[test]
    fn a_new_gpu_is_healthy() {
        let health = SharedGpuHealth::new();
        assert_eq!(health.health(), GpuHealth::Healthy);
        assert!(!health.is_failed());
        assert_eq!(health.failure(), None);
    }

    #[test]
    fn the_first_failure_wins_and_is_seen_by_every_clone() {
        let health = SharedGpuHealth::new();
        let dashboard = health.clone();
        assert!(health.fail("first"));
        assert!(!health.fail("second"));
        assert_eq!(
            dashboard.health(),
            GpuHealth::Failed {
                reason: "first".to_string()
            }
        );
        assert!(dashboard.is_failed());
    }

    /// The failure can be awaited by a clone, from a thread with no
    /// runtime, as the idle worker awaits it.
    #[test]
    fn a_failure_wakes_whoever_awaits_it() {
        use std::future::Future;
        let health = SharedGpuHealth::new();
        let mut waiting = Box::pin(health.failed());
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(waiting.as_mut().poll(&mut cx).is_pending(), "healthy");
        health.clone().fail("device lost");
        assert!(waiting.as_mut().poll(&mut cx).is_ready());
        pollster::block_on(health.failed());
    }

    /// A stuck GPU is failed with the stuck reason, once, and wakes
    /// whoever waits for it to be stuck; a GPU that had failed already
    /// keeps its first reason and is stuck too. Catches: a stuck GPU left
    /// healthy, a second WARN, or a waiter not woken because the health had
    /// already failed.
    #[test]
    fn a_stuck_gpu_fails_once_and_wakes_whoever_waits_for_it() {
        use std::future::Future;
        let health = SharedGpuHealth::new();
        let mut waiting = Box::pin(health.stuck());
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(waiting.as_mut().poll(&mut cx).is_pending(), "healthy");
        let (firsts, events) = capture(|| (health.fail_stuck("stuck"), health.fail_stuck("again")));
        assert_eq!(firsts, (true, false));
        assert_eq!(health.failure(), Some("stuck"));
        assert!(health.is_stuck());
        assert!(waiting.as_mut().poll(&mut cx).is_ready());
        assert_eq!(warnings(&events).len(), 1, "{events:?}");

        let lost = SharedGpuHealth::new();
        assert!(lost.fail("device lost"));
        assert!(!lost.is_stuck(), "failed is not stuck");
        assert!(lost.fail_stuck("stuck"));
        assert_eq!(lost.failure(), Some("device lost"));
        pollster::block_on(lost.stuck());
    }

    #[test]
    fn a_device_lost_for_an_unknown_reason_fails_the_gpu() {
        let health = SharedGpuHealth::new();
        device_lost(&health, wgpu::DeviceLostReason::Unknown, "driver reset");
        assert_eq!(health.failure(), Some("GPU device lost: driver reset"));
    }

    /// A destroyed device is logged, with wgpu's message beside the
    /// event's own, and leaves the GPU healthy.
    #[test]
    fn a_destroyed_device_does_not_fail_the_gpu() {
        let health = SharedGpuHealth::new();
        let (_, events) = capture(|| {
            device_lost(
                &health,
                wgpu::DeviceLostReason::Destroyed,
                "Device dropped.",
            )
        });
        assert_eq!(health.health(), GpuHealth::Healthy);
        assert!(warnings(&events).is_empty());
        let destroyed = events
            .iter()
            .find(|e| e.message() == Some("GPU device destroyed"))
            .unwrap_or_else(|| panic!("the destroy is logged: {events:?}"));
        assert_eq!(
            destroyed.fields.get("detail").map(String::as_str),
            Some("Device dropped.")
        );
    }
}
