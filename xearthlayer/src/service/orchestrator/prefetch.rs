//! Prefetch system wiring for the service orchestrator.
//!
//! Contains `start_prefetch()` and `start_prefetch_with_cache()`, which compose
//! the adaptive prefetch coordinator from ~7 subsystems.

use std::sync::Arc;

use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tracing::info;

use crate::aircraft_position::AircraftPositionBroadcaster;
use crate::executor::MemoryCache;
use crate::pinned_budget::PinnedTileBudget;
use crate::prefetch::{AdaptivePrefetchConfig, AdaptivePrefetchCoordinator, Prefetcher};
use crate::runtime::PrefetchLane;

use super::super::error::ServiceError;
use super::{PrefetchHandle, ServiceOrchestrator};

impl ServiceOrchestrator {
    /// Start the prefetch system.
    ///
    /// This starts the prefetch daemon that predictively caches tiles
    /// based on aircraft position and heading.
    pub fn start_prefetch(&mut self) -> Result<(), ServiceError> {
        if !self.config.prefetch_enabled() {
            info!("Prefetch disabled by configuration");
            return Ok(());
        }

        let service = self
            .mount_manager
            .get_service()
            .ok_or_else(|| ServiceError::NotStarted("No service available for prefetch".into()))?;

        let prefetch_lane = service
            .prefetch_lane()
            .ok_or_else(|| ServiceError::NotStarted("Prefetch lane not available".into()))?;
        // From the same runtime as the lane, so never absent beside it: a
        // governor that silently never started would hide that (#475).
        let admission = service.prefetch_admission().ok_or_else(|| {
            ServiceError::NotStarted("Prefetch admission control not available".into())
        })?;
        let pinned_budget = service
            .pinned_budget()
            .ok_or_else(|| ServiceError::NotStarted("Pinned-tile budget not available".into()))?;

        let runtime_handle = service.runtime_handle().clone();

        let dds_disk_checker = service.dds_disk_checker();
        let metrics_client = service.metrics_client();
        let governor_metrics = metrics_client.clone();

        if let Some(memory_cache) = service.memory_cache_bridge() {
            self.start_prefetch_with_cache(
                &runtime_handle,
                prefetch_lane,
                pinned_budget,
                memory_cache,
                dds_disk_checker,
                metrics_client,
            )?;
            if let Some(choice) = self.config.governor {
                self.start_governor(&runtime_handle, choice, admission, governor_metrics);
            }
        } else {
            tracing::warn!("Memory cache not available, prefetch disabled");
            return Ok(());
        }

        Ok(())
    }

    /// Starts the prefetch governor preflight chose (#475): its driver reads
    /// X-Plane's state every half second and sets the prefetch lane's
    /// admission rate; the dashboard reads its status. It ends with the
    /// session and leaves the lane open.
    fn start_governor(
        &mut self,
        handle: &Handle,
        choice: crate::prefetch::governor::GovernorChoice,
        admission: crate::executor::AdmissionControl,
        metrics: Option<crate::metrics::MetricsClient>,
    ) {
        use crate::aircraft_position::{AircraftPositionProvider, TelemetryStatus};
        use crate::prefetch::governor::{Connected, GovernorDriver};
        let position = self.aircraft_position.clone();
        let connected: Connected =
            Box::new(move || position.telemetry_status() == TelemetryStatus::Connected);
        let (mut driver, view) =
            GovernorDriver::new(choice.build(), self.sim_state.clone(), connected, admission);
        if let Some(metrics) = metrics {
            driver = driver.with_metrics(metrics);
        }
        handle.spawn(driver.run(self.cancellation.clone()));
        info!(governor = view.read().name, "Prefetch governor started");
        self.governor = Some(view);
    }

    /// Internal helper to start prefetch with a specific memory cache type.
    fn start_prefetch_with_cache<M: MemoryCache + 'static>(
        &mut self,
        runtime_handle: &Handle,
        prefetch_lane: Arc<dyn PrefetchLane>,
        pinned_budget: Arc<PinnedTileBudget>,
        memory_cache: Arc<M>,
        dds_disk_checker: Option<Arc<dyn crate::executor::DdsDiskCacheChecker>>,
        metrics_client: Option<crate::metrics::MetricsClient>,
    ) -> Result<(), ServiceError> {
        use crate::prefetch::AircraftState as PrefetchAircraftState;

        // Create channel for prefetch telemetry data
        let (state_tx, state_rx) = mpsc::channel(32);

        // Bridge APT telemetry to prefetch channel
        let mut apt_rx = self.aircraft_position.subscribe();
        let bridge_cancel = self.cancellation.clone();
        runtime_handle.spawn(async move {
            loop {
                tokio::select! {
                    biased;

                    _ = bridge_cancel.cancelled() => {
                        tracing::debug!("APT-to-prefetch telemetry bridge cancelled");
                        break;
                    }

                    result = apt_rx.recv() => {
                        match result {
                            Ok(apt_state) => {
                                let prefetch_state = PrefetchAircraftState::new(
                                    apt_state.latitude,
                                    apt_state.longitude,
                                    apt_state.heading,
                                    apt_state.ground_speed,
                                    apt_state.altitude,
                                    apt_state.on_ground,
                                );
                                if state_tx.send(prefetch_state).await.is_err() {
                                    tracing::debug!("Prefetch channel closed");
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                tracing::debug!("APT broadcast channel closed");
                                break;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                tracing::trace!("APT-to-prefetch bridge lagged by {} messages", n);
                            }
                        }
                    }
                }
            }
        });

        // Build prefetcher
        let config = &self.config.prefetch;

        // Build and start the prefetcher
        let prefetcher_cancel = self.cancellation.clone();

        // Build adaptive prefetch coordinator
        let adaptive_config = AdaptivePrefetchConfig::from_prefetch_config(config);
        let mut coordinator = AdaptivePrefetchCoordinator::new(adaptive_config);

        // Wire the prefetch lane, and the FUSE mount's pinned-tile budget so
        // X-Plane's demand throttles submission (#246)
        coordinator = coordinator
            .with_prefetch_lane(prefetch_lane)
            .with_fuse_pressure(pinned_budget);

        // Wire memory cache for tile existence checks (Bug 5 fix)
        coordinator = coordinator.with_memory_cache(memory_cache);

        // Wire DDS disk cache checker for stale InProgress region evaluation (#157)
        if let Some(checker) = dds_disk_checker {
            coordinator = coordinator.with_dds_disk_checker(checker);
            tracing::info!(
                "DDS disk cache checker wired to prefetch (stale region evaluation enabled)"
            );
        }

        // Wire scenery index if available
        if self.scenery_index.tile_count() > 0 {
            coordinator = coordinator.with_scenery_index(Arc::clone(&self.scenery_index));
            tracing::info!("Scenery index wired to prefetch (installed-tile lookup enabled)");
        } else {
            // Not merely "no work to do": with no index wired, the planner
            // has no evidence about any region, so it marks none NoCoverage.
            // Before #228 it marked every region in the box on the first
            // cycle, which made `regions_nocoverage` unreadable.
            tracing::warn!(
                "Scenery index is empty (no ortho scenery installed) — prefetch will plan no \
                 tiles and record no region coverage state"
            );
        }

        // Wire metrics client for prefetch telemetry (#176)
        if let Some(metrics_client) = metrics_client {
            coordinator = coordinator.with_metrics_client(metrics_client);
        }

        // Wire ortho union index for disk-based tile filtering (Issue #39)
        // This prevents prefetch from downloading tiles that already exist on disk
        if let Some(ortho_index) = self.mount_manager.ortho_union_index() {
            coordinator = coordinator.with_ortho_union_index(ortho_index);
            tracing::info!(
                "Ortho union index wired to prefetch (disk-based tile filtering enabled)"
            );
        }

        // Wire GeoIndex for patched region filtering (Issue #51)
        if let Some(geo_index) = self.geo_index() {
            coordinator = coordinator.with_geo_index(geo_index);
            tracing::info!("GeoIndex wired to prefetch (patched region filtering enabled)");
        }

        // Wire shared status for TUI display
        coordinator = coordinator.with_shared_status(Arc::clone(&self.prefetch_status));

        let prefetcher: Box<dyn Prefetcher> = Box::new(coordinator);
        let handle = runtime_handle.spawn(async move {
            prefetcher.run(state_rx, prefetcher_cancel).await;
        });

        self.prefetch_handle = Some(PrefetchHandle { handle });
        info!(strategy = "adaptive", "Prefetch system started");

        Ok(())
    }
}
