//! XEarthLayer service facade implementation.

use super::builder::{self, AsyncProviderComponents};
use super::cache_layer::CacheLayer;
use super::config::ServiceConfig;
use super::error::ServiceError;
use super::runtime_builder::RuntimeBuilder;
use crate::cache::adapters::MemoryCacheBridge;
use crate::cache::GcSchedulerDaemon;
use crate::dds::DdsEncoder;
use crate::executor::DdsClient;
use crate::metrics::{MetricsSystem, TelemetrySnapshot, TuiReporter};
use crate::pinned_budget::PinnedTileBudget;
use crate::prefetch::TileRequestCallback;
use crate::provider::ProviderConfig;
use crate::runtime::{
    PrefetchLane, SharedRuntimeHealth, SharedTileProgressTracker, XEarthLayerRuntime,
};
use std::sync::Arc;
use tokio::runtime::{Handle, Runtime};
use tokio_util::sync::CancellationToken;

/// High-level facade for XEarthLayer operations.
///
/// Encapsulates all component creation and wiring, providing a simplified
/// API for serving satellite imagery tiles via FUSE.
///
/// # Construction
///
/// Use [`start()`](Self::start) to create a service instance. This is the
/// only constructor and must be called from within an async context:
///
/// ```ignore
/// let service = XEarthLayerService::start(config, provider_config).await?;
/// ```
///
/// # Example
///
/// ```ignore
/// use xearthlayer::service::{XEarthLayerService, ServiceConfig};
/// use xearthlayer::provider::ProviderConfig;
///
/// let config = ServiceConfig::default();
/// let service = XEarthLayerService::start(config, ProviderConfig::bing()).await?;
/// ```
pub struct XEarthLayerService {
    /// Service configuration
    config: ServiceConfig,
    /// Provider name (for cache and logging)
    provider_name: String,
    /// Provider's maximum supported zoom level
    max_zoom: u8,
    // -------------------------------------------------------------------------
    // RAII Fields: Kept alive for ownership semantics, not read after construction.
    // Dropping these would stop background threads/resources.
    // Prefixed with underscore to indicate intentional ownership-only storage.
    // -------------------------------------------------------------------------
    /// Owned Tokio runtime (when created via `new()`).
    _owned_runtime: Option<Runtime>,
    /// Cache layer with internal GC daemon (when created via `start()`).
    cache_layer: Option<CacheLayer>,

    /// Handle to the Tokio runtime
    runtime_handle: Handle,

    /// The compute scheduler both lanes route through (#475), for the
    /// dashboard's Processors pane.
    scheduler: Arc<crate::dds::compute::Scheduler>,

    /// Texture encoder for DDS generation
    dds_encoder: Arc<DdsEncoder>,
    /// Metrics system for event-based telemetry
    metrics_system: Option<MetricsSystem>,
    /// XEarthLayer runtime (job executor daemon)
    xearthlayer_runtime: Option<XEarthLayerRuntime>,
    /// DDS client for requesting tile generation
    dds_client: Option<Arc<dyn DdsClient>>,
    /// Tile request callback for FUSE-based position inference
    tile_request_callback: Option<TileRequestCallback>,
    /// Memory cache bridge from new cache service architecture.
    /// Used by prefetch system when cache bridges are enabled.
    memory_cache_bridge: Option<Arc<MemoryCacheBridge>>,
    /// What the encoder selected, for display.
    encoder_backend: crate::service::EncoderBackend,
    /// One worker per GPU unit (#475), stopped at shutdown so the GPUs'
    /// resources are released cleanly (#423).
    gpu_workers: Vec<crate::dds::gpu_channel::GpuWorkerHandle>,
    /// The machine's threads, read once at start with the fallback the CPU
    /// pools use (final review).
    threads: usize,
    /// Which protocol the imagery hosts speak (HTTP/2, 0.5.2), read by the
    /// dashboard's Provider line.
    imagery_protocol: crate::provider::ProtocolReader,
}

impl XEarthLayerService {
    /// Start a new XEarthLayerService with integrated cache and metrics.
    ///
    /// This is the recommended way to create a service. It ensures:
    /// 1. MetricsSystem is created first
    /// 2. CacheLayer is created with MetricsClient (enables GC reporting)
    /// 3. All components are properly wired
    ///
    /// The service owns the CacheLayer, ensuring GC continues running
    /// for the lifetime of the service.
    ///
    /// # Note
    ///
    /// This async method uses the current runtime via `Handle::current()`.
    /// Use `start_with_owned_runtime()` if you need the service to own
    /// its own runtime (e.g., when calling from a sync context).
    pub async fn start(
        config: ServiceConfig,
        provider_config: ProviderConfig,
    ) -> Result<Self, ServiceError> {
        // Use the current runtime - caller is responsible for keeping it alive
        let runtime_handle = Handle::current();

        tracing::info!("Creating XEarthLayerService using current runtime");

        // Build the magenta placeholder FUSE serves on a timeout or failure
        // now, before anything is mounted, so no FUSE handler ever builds it
        // (#386). It is copied from one block, about a millisecond: no
        // blocking thread needed.
        crate::fuse::init_placeholder_cache();

        // 1. Create MetricsSystem FIRST (so we can inject client into caches)
        let metrics_system = MetricsSystem::new(&runtime_handle);
        let metrics_client = metrics_system.client();

        // State the network level once, so a support log says how hard this
        // run pushes the user's router (#367). The prefetch lane's permits are
        // logged when the runtime starts.
        let network_level = config.network_level();
        tracing::info!(
            network_connections = %network_level,
            demand_http_permits = config.chunk_download_config().http_capacity(),
            idle_connections_per_host =
                crate::provider::pool_max_idle_per_host(network_level),
            max_connecting = crate::provider::max_connecting(network_level),
            connect_timeout_secs = crate::provider::DEFAULT_CONNECT_TIMEOUT_SECS,
            http2_connections_per_host =
                crate::provider::http2_connections_per_host(config.imagery_requests_in_flight()),
            "Network connections"
        );

        // 2. Create async provider (no sync provider needed - legacy pipeline removed)
        let AsyncProviderComponents {
            async_provider,
            name: provider_name,
            max_zoom,
            imagery_protocol,
        } = builder::create_async_provider(
            &provider_config,
            config.network_level(),
            config.imagery_requests_in_flight(),
        )
        .await?;

        // 3. Create CacheLayer WITH metrics for GC reporting
        let cache_layer = CacheLayer::new(&config, &provider_name, metrics_client.clone()).await?;

        // The chunk tier's pre-#398 regions in the cache root are no longer
        // indexed, so never counted or evicted: delete them in the
        // background. Detached: startup never waits for it, and it logs its
        // own outcome. Nothing runs with disk caching off.
        drop(cache_layer.spawn_legacy_chunk_cleanup());

        // 4. Scan initial disk cache size and report to metrics (0, without
        // a scan, with disk caching off)
        let initial_disk_size = cache_layer.scan_disk_cache_size().await;
        metrics_client.disk_cache_initial_size(initial_disk_size);

        tracing::info!(
            initial_disk_size_bytes = initial_disk_size,
            "Disk cache initial size scanned"
        );

        // 5. Create texture encoder
        let encoder_components = builder::create_encoder(&config)?;
        let dds_encoder = encoder_components.encoder;
        let prefetch_encoder = encoder_components.prefetch_encoder;
        let encoder_backend = encoder_components.backend;
        let gpu_workers = encoder_components.gpu_workers;
        let scheduler = Arc::clone(&encoder_components.scheduler);

        // 6. Create XEarthLayer runtime with cache bridges
        // Clone metrics_client before passing to RuntimeBuilder (we need it for GC daemon)
        let gc_metrics_client = metrics_client.clone();

        let xel_runtime = RuntimeBuilder::new(Arc::clone(&dds_encoder))
            .with_prefetch_encoder(prefetch_encoder)
            .with_async_provider(Arc::clone(&async_provider))
            .with_runtime_handle(runtime_handle.clone())
            .with_metrics_client(metrics_client)
            .with_download_config(config.chunk_download_config())
            .with_capacity_share(config.prefetch_capacity_share())
            .with_network_level(config.network_level())
            .build_with_cache_service(
                cache_layer.memory_bridge(),
                cache_layer.executor_disk_caches(),
            );

        let dds_client = xel_runtime.dds_client();

        // 7. Create and spawn GC scheduler daemons (one per disk tier that
        // runs; none with disk caching off).
        // GC is housekeeping, so it runs on the prefetch lane and never
        // competes with FUSE for the demand lane's pools.
        let gc_shutdown = CancellationToken::new();
        let mut gc_daemons_started = 0usize;

        // Chunk disk GC daemon
        if let Some(chunk_provider) = cache_layer.disk_provider() {
            let job_submitter = xel_runtime.prefetch_lane().job_submitter();
            let lru_index = chunk_provider.lru_index();
            let cache_dir = chunk_provider.directory().to_path_buf();
            let max_size = chunk_provider.max_size_bytes();

            let gc_daemon = GcSchedulerDaemon::new(lru_index, cache_dir, max_size, job_submitter)
                .with_metrics(gc_metrics_client.clone())
                .with_size_reporter(chunk_provider);

            let gc_shutdown_clone = gc_shutdown.clone();
            // Detached on purpose: the daemon ends with the runtime.
            runtime_handle.spawn(async move {
                gc_daemon.run(gc_shutdown_clone).await;
            });
            gc_daemons_started += 1;

            tracing::info!("Chunk disk GC scheduler daemon started");
        }

        // DDS disk GC daemon
        if let Some(dds_provider) = cache_layer.dds_disk_provider() {
            let job_submitter = xel_runtime.prefetch_lane().job_submitter();
            let lru_index = dds_provider.lru_index();
            let cache_dir = dds_provider.directory().to_path_buf();
            let max_size = dds_provider.max_size_bytes();

            let gc_daemon = GcSchedulerDaemon::new(lru_index, cache_dir, max_size, job_submitter)
                .with_metrics(gc_metrics_client)
                .with_size_reporter(dds_provider);

            let gc_shutdown_clone = gc_shutdown.clone();
            // Detached on purpose: the daemon ends with the runtime.
            runtime_handle.spawn(async move {
                gc_daemon.run(gc_shutdown_clone).await;
            });
            gc_daemons_started += 1;

            tracing::info!("DDS disk GC scheduler daemon started");
        }

        // Lit disk GC daemon (only with night lighting enabled). No metrics
        // client: its evictions are not ortho disk evictions and must not
        // land in that metric.
        if let Some(lit_provider) = cache_layer.lit_disk_provider() {
            let job_submitter = xel_runtime.prefetch_lane().job_submitter();
            let lru_index = lit_provider.lru_index();
            let cache_dir = lit_provider.directory().to_path_buf();
            let max_size = lit_provider.max_size_bytes();

            let gc_daemon = GcSchedulerDaemon::new(lru_index, cache_dir, max_size, job_submitter)
                .with_size_reporter(lit_provider);

            let gc_shutdown_clone = gc_shutdown.clone();
            // Detached on purpose: the daemon ends with the runtime.
            runtime_handle.spawn(async move {
                gc_daemon.run(gc_shutdown_clone).await;
            });
            gc_daemons_started += 1;

            tracing::info!("Lit disk GC scheduler daemon started");
        }

        // With disk caching off there is no disk provider, so no daemon was
        // spawned: nothing to collect.
        if gc_daemons_started == 0 {
            if cache_layer.disk_caching() {
                tracing::warn!("No disk providers available, GC schedulers not started");
            } else {
                tracing::info!("Disk caching off: no GC schedulers");
            }
        }

        tracing::info!(
            provider = %provider_name,
            "XEarthLayerService started with integrated cache and metrics"
        );

        Ok(Self {
            config,
            provider_name,
            max_zoom,
            _owned_runtime: None, // Caller owns the runtime
            runtime_handle,
            scheduler,
            dds_encoder,
            metrics_system: Some(metrics_system),
            xearthlayer_runtime: Some(xel_runtime),
            dds_client: Some(dds_client),
            tile_request_callback: None,

            memory_cache_bridge: Some(cache_layer.memory_bridge()),
            cache_layer: Some(cache_layer),
            encoder_backend,
            gpu_workers,
            threads: crate::system::detect_cpu_cores(),
            imagery_protocol,
        })
    }

    /// Get the provider name.
    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }

    /// Get the provider's maximum zoom level.
    pub fn max_zoom(&self) -> u8 {
        self.max_zoom
    }

    /// Whether the disk cache tiers run this session (`run --no-cache` turns
    /// them off; the memory tier always runs).
    pub fn disk_cache_enabled(&self) -> bool {
        self.config.disk_cache_enabled()
    }

    /// Get the service configuration.
    pub fn config(&self) -> &ServiceConfig {
        &self.config
    }

    /// Get the runtime handle.
    pub fn runtime_handle(&self) -> &Handle {
        &self.runtime_handle
    }

    /// Get a snapshot of pipeline telemetry metrics.
    ///
    /// Returns a point-in-time copy of all pipeline metrics, including:
    /// - Job counts (submitted, completed, failed, coalesced)
    /// - Download statistics (chunks, bytes, throughput)
    /// - Cache hit rates (memory and disk)
    /// - Cache sizes (memory and disk)
    /// - Timing information
    ///
    /// The snapshot is safe to use for display without blocking the pipeline.
    ///
    /// Get a telemetry snapshot for dashboard display.
    ///
    /// Note: Memory cache size is updated by tasks when they write to the cache,
    /// providing accurate real-time data. This method only reads the current state.
    pub fn telemetry_snapshot(&self) -> TelemetrySnapshot {
        // Generate snapshot using TuiReporter
        match &self.metrics_system {
            Some(system) => {
                let reporter = TuiReporter::new();
                system.snapshot(&reporter)
            }
            None => TelemetrySnapshot::default(),
        }
    }

    /// Get the metrics client for external metric emission.
    ///
    /// Returns None if the metrics system is not initialized.
    /// This allows external components to emit metrics events.
    pub fn metrics_client(&self) -> Option<crate::metrics::MetricsClient> {
        self.metrics_system.as_ref().map(|s| s.client())
    }

    /// Check if the XEarthLayer runtime is running.
    ///
    /// Returns true if the job executor daemon is running and accepting requests.
    pub fn is_runtime_running(&self) -> bool {
        self.xearthlayer_runtime
            .as_ref()
            .map(|r| r.is_running())
            .unwrap_or(false)
    }

    /// Get the runtime health monitor for dashboard display.
    ///
    /// Returns `None` if the runtime is not yet started or health tracking
    /// is not available. The TUI can handle this gracefully.
    ///
    /// TODO: Wire up to actual runtime health tracking.
    pub fn runtime_health(&self) -> Option<SharedRuntimeHealth> {
        // Not yet implemented - will be connected during TUI update
        None
    }

    /// Get the tile progress tracker for TUI display.
    ///
    /// Returns the shared tile progress tracker from the runtime,
    /// which tracks active tile generation with task completion counts.
    ///
    /// Returns `None` if the runtime is not yet started.
    pub fn tile_progress_tracker(&self) -> Option<SharedTileProgressTracker> {
        self.xearthlayer_runtime
            .as_ref()
            .map(|r| r.tile_progress_tracker())
    }

    /// Get the DDS format used by this service.
    pub fn dds_format(&self) -> crate::dds::DdsFormat {
        self.config.texture().format()
    }

    /// Get the memory cache bridge for tile existence checks.
    ///
    /// Returns the `MemoryCacheBridge` that implements `executor::MemoryCache` trait.
    /// Used by the prefetch and prewarm systems to check if tiles are already cached.
    ///
    /// Present whenever the service is started: the memory tier runs even
    /// with disk caching off.
    pub fn memory_cache_bridge(&self) -> Option<Arc<MemoryCacheBridge>> {
        self.memory_cache_bridge.clone()
    }

    /// Get the DDS disk cache checker for tile existence verification.
    ///
    /// Returns the `DdsDiskCacheBridge` as a `DdsDiskCacheChecker` trait object.
    /// Used by the prefetch system to verify whether tiles were generated when
    /// evaluating stale InProgress regions.
    ///
    /// Returns `None` when disk caching is off (`run --no-cache`): the
    /// prefetch coordinator then skips its DDS disk filter, so no tile is
    /// taken as cached on disk, and leaves region claims unanswered rather
    /// than promoting or striking them.
    pub fn dds_disk_checker(&self) -> Option<Arc<dyn crate::executor::DdsDiskCacheChecker>> {
        self.cache_layer
            .as_ref()
            .and_then(|cl| cl.dds_disk_bridge())
            .map(|bridge| bridge as Arc<dyn crate::executor::DdsDiskCacheChecker>)
    }

    /// What the texture encoder is: the backend selected, with the GPU's
    /// adapter, warning and health when it is the GPU. The health is shared
    /// state: read it each time, it changes during the session (#420).
    pub fn encoder_backend(&self) -> &crate::service::EncoderBackend {
        &self.encoder_backend
    }

    /// Which protocol the imagery hosts speak this session. A clone shares
    /// the state: the dashboard keeps one and reads it every tick.
    pub fn imagery_protocol(&self) -> &crate::provider::ProtocolReader {
        &self.imagery_protocol
    }

    /// `true` while any ortho demand job is in flight: the pause state the
    /// prefetch lane's admission gate reads, for other background work that
    /// must yield to demand (night lighting's pre-generation, #433). `None`
    /// without the runtime.
    pub fn demand_in_flight(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.xearthlayer_runtime
            .as_ref()
            .map(|runtime| runtime.demand().subscribe())
    }

    /// The lit disk cache (generated night lighting payloads).
    ///
    /// `None` when caching or night lighting is off.
    pub fn lit_disk_cache(&self) -> Option<Arc<dyn crate::cache::Cache>> {
        self.cache_layer.as_ref().and_then(|cl| cl.lit_disk_cache())
    }

    /// Night lighting's payload memory, its share of `cache.memory_size`
    /// (#432).
    ///
    /// `None` when night lighting is off, or without the cache layer.
    pub fn lit_memory_budget(&self) -> Option<crate::night::LitMemoryBudget> {
        self.cache_layer
            .as_ref()
            .and_then(|cl| cl.lit_memory_budget())
    }

    /// Get the DDS client for requesting tile generation.
    ///
    /// Returns the `DdsClient` that FUSE handlers use to request DDS generation
    /// from the job executor daemon. This is the modern architecture that replaces
    /// the legacy `DdsHandler` callback pattern.
    ///
    /// Returns `None` if the async provider is not configured (sync-only mode).
    pub fn dds_client(&self) -> Option<Arc<dyn DdsClient>> {
        self.dds_client.clone()
    }

    /// Get the prefetch lane for background tile work (#296).
    ///
    /// Returns `None` if the runtime has not been started yet.
    pub fn prefetch_lane(&self) -> Option<Arc<dyn PrefetchLane>> {
        self.xearthlayer_runtime
            .as_ref()
            .map(|r| r.prefetch_lane() as Arc<dyn PrefetchLane>)
    }

    /// The prefetch lane's admission, for a prefetch governor (#475);
    /// `None` before the runtime starts.
    pub fn prefetch_admission(&self) -> Option<crate::executor::AdmissionControl> {
        self.xearthlayer_runtime
            .as_ref()
            .map(XEarthLayerRuntime::prefetch_admission)
    }

    /// Get the pinned-tile budget the FUSE mount accounts against (#246).
    ///
    /// Returns `None` if the runtime has not been started yet.
    pub fn pinned_budget(&self) -> Option<Arc<PinnedTileBudget>> {
        self.xearthlayer_runtime.as_ref().map(|r| r.pinned_budget())
    }

    /// Set the tile request callback for FUSE-based position inference.
    ///
    /// When set, this callback is invoked for each DDS tile request received
    /// via FUSE. The `FuseRequestAnalyzer` uses these requests to infer
    /// aircraft position and heading when telemetry is unavailable.
    ///
    /// This should be called before mounting the filesystem.
    ///
    /// # Arguments
    ///
    /// * `callback` - The callback to invoke for each tile request
    pub fn set_tile_request_callback(&mut self, callback: TileRequestCallback) {
        self.tile_request_callback = Some(callback);
    }

    /// Set the owned Tokio runtime.
    ///
    /// When the service is created via `start()`, the caller's runtime is used
    /// but the service doesn't own it. Call this method to transfer ownership
    /// of a runtime to the service, ensuring it stays alive for the service's
    /// lifetime.
    ///
    /// This is typically called by the `MountManager` after creating the service.
    pub fn set_owned_runtime(&mut self, runtime: Runtime) {
        self._owned_runtime = Some(runtime);
    }

    /// Calculate the expected DDS file size based on encoder configuration.
    ///
    /// Returns the expected file size for a standard 4096×4096 DDS texture
    /// with the configured format and mipmap levels, from
    /// [`crate::dds::layout`]. FUSE reports it as `st_size`; for the default
    /// configuration it equals `EXPECTED_DDS_SIZE`, the size every FUSE read
    /// is checked against.
    pub fn expected_dds_size(&self) -> usize {
        self.dds_encoder.expected_size(4096, 4096)
    }

    /// The compute units now (#475): the scheduler's figures and records,
    /// with the machine's threads and both lanes' CPU permits in use. The
    /// CPU has no queue of its own, so its line has no waiting count.
    pub fn compute_snapshot(&self) -> crate::dds::compute::ComputeSnapshot {
        let pools = self
            .xearthlayer_runtime
            .as_ref()
            .map(XEarthLayerRuntime::cpu_pools);
        with_cpu_pools(
            self.scheduler.snapshot(std::time::Instant::now()),
            pools.as_ref(),
            self.threads,
        )
    }
}

/// `snapshot` with the CPU's `threads` and the CPU permits of `pools`
/// (demand, prefetch): in use, borrowed ones included, and in all.
fn with_cpu_pools(
    mut snapshot: crate::dds::compute::ComputeSnapshot,
    pools: Option<&[Arc<crate::executor::ResourcePools>; 2]>,
    threads: usize,
) -> crate::dds::compute::ComputeSnapshot {
    use crate::executor::ResourceType;
    snapshot.cpu.threads = threads;
    if let Some(pools) = pools {
        snapshot.cpu.in_use = [
            pools[0].in_flight(ResourceType::CPU),
            pools[1].in_flight(ResourceType::CPU),
        ];
        snapshot.cpu.capacity = pools.iter().map(|p| p.capacity(ResourceType::CPU)).sum();
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::DdsFormat;

    /// The CPU line's figures (#475): both lanes' CPU permits in use and
    /// their capacity, the scheduler's figures kept.
    #[test]
    fn the_compute_snapshot_carries_both_lanes_cpu_permits() {
        use crate::executor::{ResourcePoolConfig, ResourcePools, ResourceType};
        let demand = Arc::new(ResourcePools::new(ResourcePoolConfig::new(1, 1, 8)));
        let prefetch = Arc::new(ResourcePools::new(ResourcePoolConfig::new(1, 1, 3)));
        let _held = [
            demand.try_acquire(ResourceType::CPU).unwrap(),
            demand.try_acquire(ResourceType::CPU).unwrap(),
            prefetch.try_acquire(ResourceType::CPU).unwrap(),
        ];
        let scheduler = crate::dds::compute::Scheduler::cpu_only();
        scheduler.record_cpu_compress(std::time::Duration::from_millis(30));
        let snapshot = with_cpu_pools(
            scheduler.snapshot(std::time::Instant::now()),
            Some(&[demand, prefetch]),
            32,
        );
        assert_eq!(snapshot.cpu.threads, 32);
        assert_eq!(snapshot.cpu.in_use, [2, 1]);
        assert_eq!(snapshot.cpu.capacity, 11);
        assert_eq!(
            snapshot.cpu.compress,
            Some(std::time::Duration::from_millis(30))
        );
        let alone = with_cpu_pools(scheduler.snapshot(std::time::Instant::now()), None, 8);
        assert_eq!((alone.cpu.in_use, alone.cpu.capacity), ([0, 0], 0));
    }

    // Note: Most XEarthLayerService tests require network access or mocks.
    // Unit tests here focus on configuration and validation logic.

    #[test]
    fn test_invalid_zoom_too_low() {
        // We can't easily test without a real service, but we can test the error type
        let err = ServiceError::InvalidZoom {
            zoom: 0,
            min: 1,
            max: 19,
        };
        assert!(err.to_string().contains("0"));
    }

    #[test]
    fn test_invalid_zoom_too_high() {
        let err = ServiceError::InvalidZoom {
            zoom: 25,
            min: 1,
            max: 19,
        };
        assert!(err.to_string().contains("25"));
    }

    #[test]
    fn test_invalid_coordinates_error() {
        let err = ServiceError::InvalidCoordinates {
            lat: 91.0,
            lon: 0.0,
            reason: "latitude must be between -90 and 90".to_string(),
        };
        assert!(err.to_string().contains("91"));
    }

    #[test]
    fn test_service_config_default() {
        let config = ServiceConfig::default();
        assert!(config.disk_cache_enabled());
        assert_eq!(config.texture().format(), DdsFormat::BC1);
    }

    #[test]
    fn test_config_error() {
        let err = ServiceError::ConfigError("No mountpoint".to_string());
        assert!(err.to_string().contains("Configuration error"));
        assert!(err.to_string().contains("No mountpoint"));
    }

    #[test]
    fn test_runtime_error() {
        let err = ServiceError::RuntimeError("failed to spawn".to_string());
        assert!(err.to_string().contains("Runtime error"));
        assert!(err.to_string().contains("failed to spawn"));
    }

    /// #400: a service started with disk caching off (`run --no-cache`)
    /// creates nothing under `cache.directory`, offers prefetch no DDS disk
    /// checker and night lighting no lit disk tier, and keeps its memory
    /// tier. Runs on its own runtime for the reason given on the test below.
    #[test]
    fn disk_caching_off_touches_no_cache_directory() {
        use crate::provider::ProviderConfig;
        use tempfile::tempdir;

        std::thread::spawn(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let temp_dir = tempdir().unwrap();
                let cache_dir = temp_dir.path().join("cache");
                let config = ServiceConfig::builder()
                    .cache_directory(cache_dir.clone())
                    .cache_memory_size(1_000_000)
                    .night_enabled(true)
                    .disk_cache_enabled(false)
                    .build();

                let service = XEarthLayerService::start(config, ProviderConfig::bing())
                    .await
                    .expect("a Bing service starts offline");

                assert!(!service.disk_cache_enabled());
                assert!(service.memory_cache_bridge().is_some());
                assert!(service.dds_disk_checker().is_none());
                assert!(service.lit_disk_cache().is_none());

                drop(service);
                assert!(!cache_dir.exists());
            });
        })
        .join()
        .expect("test thread panicked");
    }

    /// #391: the size FUSE reports as `st_size` (`expected_dds_size`, from
    /// the configured encoder) and the size every FUSE read and DDS disk
    /// entry is checked against (`EXPECTED_DDS_SIZE`) are one number for the
    /// default configuration, so they cannot drift apart again. Runs on its
    /// own runtime for the reason given on the test below; disk caching off,
    /// so nothing is written.
    #[test]
    fn expected_dds_size_is_the_read_gate_size_by_default() {
        use crate::cache::integrity::EXPECTED_DDS_SIZE;
        use crate::provider::ProviderConfig;
        use tempfile::tempdir;

        std::thread::spawn(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let temp_dir = tempdir().unwrap();
                let config = ServiceConfig::builder()
                    .cache_directory(temp_dir.path().join("cache"))
                    .disk_cache_enabled(false)
                    .build();
                assert_eq!(
                    config.texture(),
                    ServiceConfig::default().texture(),
                    "the default texture configuration"
                );

                let service = XEarthLayerService::start(config, ProviderConfig::bing())
                    .await
                    .expect("a Bing service starts offline");

                assert_eq!(service.expected_dds_size(), EXPECTED_DDS_SIZE);

                drop(service);
            });
        })
        .join()
        .expect("test thread panicked");
    }

    /// Regression test: `start()` must be callable from within a `block_on()` context.
    ///
    /// This test verifies that `XEarthLayerService::start()` does NOT try to create
    /// its own Tokio runtime, which would cause a panic with "Cannot start a runtime
    /// from within a runtime".
    ///
    /// The fix ensures `start()` uses `Handle::current()` instead of creating a new runtime.
    ///
    /// Note: This test runs the service creation in a separate thread with its own
    /// runtime to avoid Tokio's "Cannot drop a runtime in a context where blocking
    /// is not allowed" error during test cleanup. The separate runtime properly
    /// isolates the test from the `#[tokio::test]` runtime.
    #[test]
    fn test_start_callable_from_block_on() {
        use crate::provider::ProviderConfig;
        use std::thread;
        use tempfile::tempdir;

        // Run in a separate thread with its own runtime to avoid tokio test cleanup issues
        let handle = thread::spawn(|| {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async {
                let temp_dir = tempdir().unwrap();

                let config = ServiceConfig::builder()
                    .cache_directory(temp_dir.path().to_path_buf())
                    .build();

                // This would panic with "Cannot start a runtime from within a runtime"
                // if start() tries to create its own runtime internally
                let result = XEarthLayerService::start(config, ProviderConfig::bing()).await;

                // We expect this to succeed (or fail for other reasons like network)
                // but NOT panic due to nested runtime
                match result {
                    Ok(service) => {
                        // Clean shutdown
                        drop(service);
                    }
                    Err(e) => {
                        // Network errors are fine, nested runtime panic is not
                        tracing::debug!("Service creation failed (expected in CI): {}", e);
                    }
                }
            });
        });

        // If the thread panics, it will be due to nested runtime, which is what we're testing
        handle
            .join()
            .expect("test thread panicked - nested runtime issue");
    }
}

impl Drop for XEarthLayerService {
    fn drop(&mut self) {
        // Stop the GPU workers and wait for each: their threads are not the
        // runtime's, so nothing else ends them while an encoder is alive.
        // They share one shutdown token, so they stop together.
        // Each is named by its GPU: the workers are in the units' order.
        let gpus = match &self.encoder_backend {
            crate::service::EncoderBackend::Scheduled { gpus, .. } => gpus.as_slice(),
            _ => &[],
        };
        debug_assert_eq!(
            gpus.len(),
            self.gpu_workers.len(),
            "one worker per GPU unit, in the units' order: the zip below names each by its GPU"
        );
        for (gpu, mut handle) in gpus.iter().zip(self.gpu_workers.drain(..)) {
            builder::stop_gpu_worker(&gpu.adapter, &mut handle);
        }
    }
}
