//! Service configuration types.

use crate::config::{ControlPlaneSettings, TextureConfig};
use std::path::PathBuf;

/// Default disk GC interval in seconds (60 seconds).
pub const DEFAULT_GC_INTERVAL_SECS: u64 = 60;

/// Configuration for the XEarthLayer service.
///
/// Combines all configuration needed to create and run the service.
///
/// # Example
///
/// ```
/// use xearthlayer::service::ServiceConfig;
/// use xearthlayer::config::TextureConfig;
/// use xearthlayer::dds::DdsFormat;
///
/// let config = ServiceConfig::builder()
///     .texture(TextureConfig::new(DdsFormat::BC1))
///     .chunk_request_timeout_secs(10)
///     .disk_cache_enabled(true)
///     .build();
///
/// assert!(config.disk_cache_enabled());
/// ```
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// Texture encoding configuration
    texture: TextureConfig,
    /// Whether the disk cache tiers run (`run --no-cache` turns them off).
    disk_cache_enabled: bool,
    /// FUSE mountpoint (optional, only needed for serve command)
    mountpoint: Option<String>,
    /// Cache directory path
    cache_directory: Option<PathBuf>,
    /// Memory cache size in bytes
    cache_memory_size: Option<usize>,
    /// Disk cache size in bytes
    cache_disk_size: Option<usize>,
    /// Fraction of disk cache allocated to DDS tiles (0.0-1.0)
    cache_dds_disk_ratio: Option<f64>,
    /// Disk GC interval in seconds
    disk_gc_interval_secs: u64,
    /// Timeout in seconds for generating a single tile
    generation_timeout: Option<u64>,
    /// Quiet mode - disables periodic stats logging (for TUI mode)
    quiet_mode: bool,
    /// Whether night lighting is on (`night.enabled`); adds the lit disk tier
    night_enabled: bool,
    /// Control plane configuration for job management and health monitoring
    control_plane: ControlPlaneSettings,
    /// HTTP request timeout in seconds for an individual chunk download.
    ///
    /// From `executor.request_timeout_secs`. Per chunk, not per tile: a tile is
    /// 256 chunks, so this bounds one HTTP request rather than the whole tile.
    chunk_request_timeout_secs: u64,
    /// Retry attempts per failed chunk download.
    ///
    /// From `executor.max_retries`.
    chunk_max_retries: u32,
    /// Prefetch lane capacity as a fraction of the demand lane's.
    ///
    /// From `prefetch.capacity_share`.
    prefetch_capacity_share: f64,
    /// How many of the usual network connections to open.
    ///
    /// From `network.connections` (#367).
    network_level: crate::config::NetworkLevel,
    /// The GPUs preflight detected and the plan it chose, as one value
    /// (#475, #487); `None` unless the compressor encodes on compute units.
    gpus: Option<SessionGpus>,
}

impl ServiceConfig {
    /// Create a new configuration builder.
    pub fn builder() -> ServiceConfigBuilder {
        ServiceConfigBuilder::default()
    }

    /// Get the texture configuration.
    pub fn texture(&self) -> &TextureConfig {
        &self.texture
    }

    /// Prefetch lane capacity as a fraction of the demand lane's.
    pub fn prefetch_capacity_share(&self) -> f64 {
        self.prefetch_capacity_share
    }

    /// How many of the usual network connections to open (#367).
    pub fn network_level(&self) -> crate::config::NetworkLevel {
        self.network_level
    }

    /// Per-chunk HTTP request timeout in seconds.
    pub fn chunk_request_timeout_secs(&self) -> u64 {
        self.chunk_request_timeout_secs
    }

    /// Retry attempts per failed chunk download.
    pub fn chunk_max_retries(&self) -> u32 {
        self.chunk_max_retries
    }

    /// Build the executor's download configuration from these settings.
    ///
    /// This is the only place the configured per-chunk timeout and retry count
    /// become the executor's behaviour, so it is the seam #249 was missing: the
    /// keys were parsed and displayed, but the executor took
    /// `DownloadConfig::default()` and no configured value ever reached it.
    ///
    /// The HTTP semaphore holds the demand lane's connection permits:
    /// `DEFAULT_MAX_CONCURRENT_HTTP` at the `network.connections` level (#367).
    pub fn chunk_download_config(&self) -> crate::executor::DownloadConfig {
        crate::executor::DownloadConfig::with_semaphore(
            std::time::Duration::from_secs(self.chunk_request_timeout_secs),
            self.chunk_max_retries,
            std::sync::Arc::new(tokio::sync::Semaphore::new(
                self.network_level
                    .scale(crate::executor::DEFAULT_MAX_CONCURRENT_HTTP),
            )),
        )
    }

    /// Imagery requests both lanes may have in flight at once: the demand
    /// lane's HTTP permits and the prefetch lane's, each `network.connections`
    /// of [`DEFAULT_MAX_CONCURRENT_HTTP`](crate::executor::DEFAULT_MAX_CONCURRENT_HTTP).
    /// The imagery client sizes its HTTP/2 connections per host from it.
    pub fn imagery_requests_in_flight(&self) -> usize {
        2 * self
            .network_level
            .scale(crate::executor::DEFAULT_MAX_CONCURRENT_HTTP)
    }

    /// Whether the disk cache tiers (DDS, chunk and lit) run this session.
    ///
    /// `false` is `run --no-cache`: no disk tier is created, read, written
    /// or deleted, and the executor gets disk caches that always miss. The
    /// memory tier always runs. The scenery and ortho union index caches are
    /// not tiers and are unaffected.
    pub fn disk_cache_enabled(&self) -> bool {
        self.disk_cache_enabled
    }

    /// Get the FUSE mountpoint, if configured.
    pub fn mountpoint(&self) -> Option<&str> {
        self.mountpoint.as_deref()
    }

    /// Get the cache directory, if configured.
    pub fn cache_directory(&self) -> Option<&PathBuf> {
        self.cache_directory.as_ref()
    }

    /// Get the memory cache size in bytes, if configured.
    pub fn cache_memory_size(&self) -> Option<usize> {
        self.cache_memory_size
    }

    /// Get the disk cache size in bytes, if configured.
    pub fn cache_disk_size(&self) -> Option<usize> {
        self.cache_disk_size
    }

    /// Whether night lighting is enabled (it then gets a lit disk cache tier).
    pub fn night_enabled(&self) -> bool {
        self.night_enabled
    }

    /// Get the DDS disk ratio (fraction of disk allocated to DDS), if configured.
    pub fn cache_dds_disk_ratio(&self) -> Option<f64> {
        self.cache_dds_disk_ratio
    }

    /// Get the disk GC interval in seconds.
    pub fn disk_gc_interval_secs(&self) -> u64 {
        self.disk_gc_interval_secs
    }

    /// Get the timeout in seconds for generating a single tile, if configured.
    pub fn generation_timeout(&self) -> Option<u64> {
        self.generation_timeout
    }

    /// Check if quiet mode is enabled (disables periodic stats logging).
    pub fn quiet_mode(&self) -> bool {
        self.quiet_mode
    }

    /// Get the control plane configuration for job management and health monitoring.
    pub fn control_plane(&self) -> &ControlPlaneSettings {
        &self.control_plane
    }

    /// The GPUs preflight detected and chose (#475, #487), when the
    /// compressor needs them.
    pub fn gpus(&self) -> Option<&SessionGpus> {
        self.gpus.as_ref()
    }
}

/// The session's GPUs (#475, #487): the plan the `gpu-selection` preflight
/// check chose, with the adapters `gpu-detect` found, which its entries
/// index. Made only where every planned adapter is in the inventory, so the
/// builder opens the planned GPUs without enumerating or selecting, and
/// never finds the two disagreeing.
#[derive(Debug, Clone)]
pub struct SessionGpus {
    inventory: crate::system::GpuInventory,
    plan: crate::system::UnitPlan,
}

impl SessionGpus {
    /// `plan` on `inventory`, or why not: a planned adapter the inventory
    /// does not hold, named. A plan of no GPU needs no adapter (`auto` on a
    /// Mac, where nothing is enumerated).
    pub fn new(
        inventory: crate::system::GpuInventory,
        plan: crate::system::UnitPlan,
    ) -> Result<Self, String> {
        let detected = inventory.adapters().len();
        if let Some(planned) = plan.gpus.iter().find(|planned| planned.index >= detected) {
            return Err(format!(
                "the GPU plan names adapter {}, which the gpu-detect preflight check did not \
                 find ({detected} detected)",
                planned.index
            ));
        }
        Ok(Self { inventory, plan })
    }

    /// The adapters the plan's entries index.
    pub fn inventory(&self) -> &crate::system::GpuInventory {
        &self.inventory
    }

    /// X-Plane's GPU and XEarthLayer's.
    pub fn plan(&self) -> &crate::system::UnitPlan {
        &self.plan
    }
}

impl Default for ServiceConfig {
    fn default() -> Self {
        use crate::config::{
            DEFAULT_CONTROL_PLANE_HEALTH_CHECK_INTERVAL_SECS,
            DEFAULT_CONTROL_PLANE_SEMAPHORE_TIMEOUT_SECS,
            DEFAULT_CONTROL_PLANE_STALL_THRESHOLD_SECS, DEFAULT_MAX_RETRIES,
            DEFAULT_PREFETCH_CAPACITY_SHARE, DEFAULT_REQUEST_TIMEOUT_SECS,
        };
        Self {
            texture: TextureConfig::default(),
            disk_cache_enabled: true,
            mountpoint: None,
            cache_directory: None,
            cache_memory_size: None,
            cache_disk_size: None,
            cache_dds_disk_ratio: None,
            disk_gc_interval_secs: DEFAULT_GC_INTERVAL_SECS,
            generation_timeout: None,
            quiet_mode: false,
            night_enabled: false,
            control_plane: ControlPlaneSettings {
                stall_threshold_secs: DEFAULT_CONTROL_PLANE_STALL_THRESHOLD_SECS,
                health_check_interval_secs: DEFAULT_CONTROL_PLANE_HEALTH_CHECK_INTERVAL_SECS,
                semaphore_timeout_secs: DEFAULT_CONTROL_PLANE_SEMAPHORE_TIMEOUT_SECS,
            },
            chunk_request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
            chunk_max_retries: DEFAULT_MAX_RETRIES,
            prefetch_capacity_share: DEFAULT_PREFETCH_CAPACITY_SHARE,
            network_level: crate::config::NetworkLevel::default(),
            gpus: None,
        }
    }
}

/// Builder for ServiceConfig.
///
/// Provides a fluent API for constructing service configuration.
#[derive(Debug, Clone, Default)]
pub struct ServiceConfigBuilder {
    texture: Option<TextureConfig>,
    disk_cache_enabled: Option<bool>,
    mountpoint: Option<String>,
    cache_directory: Option<PathBuf>,
    cache_memory_size: Option<usize>,
    cache_disk_size: Option<usize>,
    cache_dds_disk_ratio: Option<f64>,
    disk_gc_interval_secs: Option<u64>,
    generation_timeout: Option<u64>,
    quiet_mode: Option<bool>,
    night_enabled: Option<bool>,
    chunk_request_timeout_secs: Option<u64>,
    chunk_max_retries: Option<u32>,
    prefetch_capacity_share: Option<f64>,
    network_level: Option<crate::config::NetworkLevel>,
    control_plane: Option<ControlPlaneSettings>,
    gpus: Option<SessionGpus>,
}

impl ServiceConfigBuilder {
    /// Set the texture encoding configuration.
    pub fn texture(mut self, config: TextureConfig) -> Self {
        self.texture = Some(config);
        self
    }

    /// Set the per-chunk HTTP request timeout in seconds.
    pub fn chunk_request_timeout_secs(mut self, secs: u64) -> Self {
        self.chunk_request_timeout_secs = Some(secs);
        self
    }

    /// Set the prefetch lane capacity as a fraction of the demand lane's.
    pub fn prefetch_capacity_share(mut self, share: f64) -> Self {
        self.prefetch_capacity_share = Some(share);
        self
    }

    /// Set how many of the usual network connections to open (#367).
    pub fn network_level(mut self, level: crate::config::NetworkLevel) -> Self {
        self.network_level = Some(level);
        self
    }

    /// Set the retry attempts per failed chunk download.
    pub fn chunk_max_retries(mut self, retries: u32) -> Self {
        self.chunk_max_retries = Some(retries);
        self
    }

    /// Enable or disable the disk cache tiers (default on). The memory tier
    /// always runs.
    pub fn disk_cache_enabled(mut self, enabled: bool) -> Self {
        self.disk_cache_enabled = Some(enabled);
        self
    }

    /// Set the FUSE mountpoint (required for serve command).
    pub fn mountpoint(mut self, path: impl Into<String>) -> Self {
        self.mountpoint = Some(path.into());
        self
    }

    /// Set the cache directory.
    pub fn cache_directory(mut self, path: PathBuf) -> Self {
        self.cache_directory = Some(path);
        self
    }

    /// Set the memory cache size in bytes.
    pub fn cache_memory_size(mut self, size: usize) -> Self {
        self.cache_memory_size = Some(size);
        self
    }

    /// Set the disk cache size in bytes.
    pub fn cache_disk_size(mut self, size: usize) -> Self {
        self.cache_disk_size = Some(size);
        self
    }

    /// Enable night lighting, which gives it a share of the disk cache.
    pub fn night_enabled(mut self, enabled: bool) -> Self {
        self.night_enabled = Some(enabled);
        self
    }

    /// Set the DDS disk ratio (fraction of disk allocated to DDS tiles).
    pub fn cache_dds_disk_ratio(mut self, ratio: f64) -> Self {
        self.cache_dds_disk_ratio = Some(ratio);
        self
    }

    /// Set the disk GC interval in seconds.
    pub fn disk_gc_interval(mut self, secs: u64) -> Self {
        self.disk_gc_interval_secs = Some(secs);
        self
    }

    /// Set the timeout in seconds for generating a single tile.
    pub fn generation_timeout(mut self, timeout: u64) -> Self {
        self.generation_timeout = Some(timeout);
        self
    }

    /// Enable quiet mode (disables periodic stats logging).
    pub fn quiet_mode(mut self, quiet: bool) -> Self {
        self.quiet_mode = Some(quiet);
        self
    }

    /// Set the control plane configuration for job management and health monitoring.
    pub fn control_plane(mut self, settings: ControlPlaneSettings) -> Self {
        self.control_plane = Some(settings);
        self
    }

    /// The GPUs preflight detected and chose (#475, #487); `None` leaves
    /// them unset.
    pub fn gpus(mut self, gpus: Option<SessionGpus>) -> Self {
        self.gpus = gpus;
        self
    }

    /// Build the configuration with defaults for unset values.
    pub fn build(self) -> ServiceConfig {
        use crate::config::{
            DEFAULT_CONTROL_PLANE_HEALTH_CHECK_INTERVAL_SECS,
            DEFAULT_CONTROL_PLANE_SEMAPHORE_TIMEOUT_SECS,
            DEFAULT_CONTROL_PLANE_STALL_THRESHOLD_SECS, DEFAULT_MAX_RETRIES,
            DEFAULT_REQUEST_TIMEOUT_SECS,
        };
        ServiceConfig {
            texture: self.texture.unwrap_or_default(),
            disk_cache_enabled: self.disk_cache_enabled.unwrap_or(true),
            mountpoint: self.mountpoint,
            cache_directory: self.cache_directory,
            cache_memory_size: self.cache_memory_size,
            cache_disk_size: self.cache_disk_size,
            cache_dds_disk_ratio: self.cache_dds_disk_ratio,
            disk_gc_interval_secs: self
                .disk_gc_interval_secs
                .unwrap_or(DEFAULT_GC_INTERVAL_SECS),
            generation_timeout: self.generation_timeout,
            quiet_mode: self.quiet_mode.unwrap_or(false),
            night_enabled: self.night_enabled.unwrap_or(false),
            control_plane: self.control_plane.unwrap_or(ControlPlaneSettings {
                stall_threshold_secs: DEFAULT_CONTROL_PLANE_STALL_THRESHOLD_SECS,
                health_check_interval_secs: DEFAULT_CONTROL_PLANE_HEALTH_CHECK_INTERVAL_SECS,
                semaphore_timeout_secs: DEFAULT_CONTROL_PLANE_SEMAPHORE_TIMEOUT_SECS,
            }),
            chunk_request_timeout_secs: self
                .chunk_request_timeout_secs
                .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS),
            chunk_max_retries: self.chunk_max_retries.unwrap_or(DEFAULT_MAX_RETRIES),
            prefetch_capacity_share: self
                .prefetch_capacity_share
                .unwrap_or(crate::config::DEFAULT_PREFETCH_CAPACITY_SHARE),
            network_level: self.network_level.unwrap_or_default(),
            gpus: self.gpus,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::DdsFormat;

    /// A PC with an integrated and a discrete GPU, described only.
    fn two_gpus() -> crate::system::GpuInventory {
        use crate::system::{GpuAdapter, GpuInventory, GpuKind, HardwareProfile};
        let gpu = |name: &str, kind| GpuAdapter {
            name: name.to_string(),
            kind,
            backend: "vulkan".to_string(),
            pci_bus: String::new(),
        };
        GpuInventory::described(HardwareProfile::new(vec![
            gpu("AMD Radeon 780M", GpuKind::Integrated),
            gpu("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ]))
    }

    /// A plan of the GPUs at `indices`, nothing to say.
    fn plan_of(indices: &[usize]) -> crate::system::UnitPlan {
        use crate::system::{PlannedGpu, UnitPlan, XplaneGpu};
        UnitPlan {
            xplane: XplaneGpu::NotFound,
            gpus: indices
                .iter()
                .map(|&index| PlannedGpu {
                    index,
                    warning: None,
                })
                .collect(),
            note: None,
            warnings: Vec::new(),
        }
    }

    /// The GPUs preflight detected and the plan it chose travel with the
    /// service's configuration as one value, clones included:
    /// `OrchestratorConfig` carries a clone to the builder (#475).
    #[test]
    fn the_gpus_preflight_chose_travel_with_the_configuration() {
        assert!(ServiceConfig::builder().build().gpus().is_none());
        assert!(ServiceConfig::default().gpus().is_none());
        let plan = plan_of(&[1, 0]);
        let gpus = SessionGpus::new(two_gpus(), plan.clone()).expect("every GPU detected");
        let carried = ServiceConfig::builder().gpus(Some(gpus)).build().clone();
        let carried = carried.gpus().expect("set");
        assert_eq!(carried.plan(), &plan);
        assert_eq!(carried.inventory().adapters().len(), 2);
    }

    /// A plan naming an adapter its inventory does not hold is refused,
    /// naming the adapter and the check that detects them: the two cannot
    /// disagree once paired (#475).
    #[test]
    fn a_plan_naming_an_adapter_its_inventory_lacks_is_refused() {
        let error = SessionGpus::new(two_gpus(), plan_of(&[0, 2])).expect_err("adapter 2");
        assert!(error.contains("adapter 2"), "{error}");
        assert!(error.contains("gpu-detect"), "{error}");
        let error = SessionGpus::new(crate::system::GpuInventory::default(), plan_of(&[0]))
            .expect_err("nothing detected");
        assert!(error.contains("adapter 0"), "{error}");
    }

    /// A plan of no GPU needs no adapter: `auto` on a Mac, where nothing
    /// is enumerated, or `gpu.devices` matching none (#487).
    #[test]
    fn a_plan_of_no_gpu_needs_no_adapter() {
        let gpus = SessionGpus::new(crate::system::GpuInventory::default(), plan_of(&[]))
            .expect("nothing to open");
        assert!(gpus.plan().gpus.is_empty());
        assert!(gpus.inventory().adapters().is_empty());
    }

    #[test]
    fn night_enabled_defaults_off_and_round_trips() {
        assert!(!ServiceConfig::default().night_enabled());
        assert!(!ServiceConfig::builder().build().night_enabled());
        assert!(ServiceConfig::builder()
            .night_enabled(true)
            .build()
            .night_enabled());
    }

    #[test]
    fn test_default_config() {
        let config = ServiceConfig::default();
        assert!(config.disk_cache_enabled());
        assert!(config.mountpoint().is_none());
    }

    #[test]
    fn chunk_download_config_carries_configured_timeout_and_retries() {
        // #249: executor.request_timeout_secs and executor.max_retries were
        // parsed, validated and displayed but reached nothing. This is the
        // single seam where they become the executor's download behaviour.
        let config = ServiceConfig::builder()
            .chunk_request_timeout_secs(45)
            .chunk_max_retries(7)
            .build();

        let download = config.chunk_download_config();

        assert_eq!(download.request_timeout, std::time::Duration::from_secs(45));
        assert_eq!(download.max_retries, 7);
    }

    #[test]
    fn imagery_requests_in_flight_are_both_lanes_http_permits() {
        use crate::config::{NetworkLevel, DEFAULT_PREFETCH_CAPACITY_SHARE};
        use crate::executor::LaneSizing;
        for level in NetworkLevel::ALL {
            let config = ServiceConfig::builder().network_level(level).build();
            let prefetch = LaneSizing::from_configured_share(DEFAULT_PREFETCH_CAPACITY_SHARE)
                .at_network_level(level)
                .prefetch_http_permits;
            assert_eq!(
                config.imagery_requests_in_flight(),
                config.chunk_download_config().http_capacity() + prefetch,
                "{level}"
            );
        }
    }

    #[test]
    fn chunk_download_config_permits_follow_the_network_level() {
        use crate::config::NetworkLevel;
        use crate::executor::DEFAULT_MAX_CONCURRENT_HTTP;
        assert_eq!(ServiceConfig::default().network_level(), NetworkLevel::High);
        for (level, permits) in [
            (NetworkLevel::Max, DEFAULT_MAX_CONCURRENT_HTTP),
            (NetworkLevel::High, 768),
            (NetworkLevel::Medium, 512),
            (NetworkLevel::Low, 256),
        ] {
            let config = ServiceConfig::builder().network_level(level).build();
            assert_eq!(config.network_level(), level);
            assert_eq!(config.chunk_download_config().http_capacity(), permits);
        }
    }

    #[test]
    fn chunk_download_config_defaults_match_the_executor_defaults() {
        // Wiring the keys must not change behaviour for anyone who has not set
        // them, so the unset path has to produce exactly what
        // DownloadConfig::default() produced before.
        let defaulted = crate::executor::DownloadConfig::default();
        let from_config = ServiceConfig::default().chunk_download_config();

        assert_eq!(from_config.request_timeout, defaulted.request_timeout);
        assert_eq!(from_config.max_retries, defaulted.max_retries);
    }

    #[test]
    fn test_builder_defaults() {
        let config = ServiceConfig::builder().build();
        assert!(config.disk_cache_enabled());
        assert!(config.mountpoint().is_none());
    }

    #[test]
    fn test_builder_with_texture() {
        let texture = TextureConfig::new(DdsFormat::BC3);
        let config = ServiceConfig::builder().texture(texture).build();

        assert_eq!(config.texture().format(), DdsFormat::BC3);
    }

    #[test]
    fn test_builder_cache_disabled() {
        let config = ServiceConfig::builder().disk_cache_enabled(false).build();
        assert!(!config.disk_cache_enabled());
    }

    #[test]
    fn test_prefetch_capacity_share_default_and_override() {
        assert_eq!(ServiceConfig::default().prefetch_capacity_share(), 0.35);
        let config = ServiceConfig::builder()
            .prefetch_capacity_share(0.2)
            .build();
        assert_eq!(config.prefetch_capacity_share(), 0.2);
    }

    #[test]
    fn test_builder_with_mountpoint() {
        let config = ServiceConfig::builder()
            .mountpoint("/mnt/xearthlayer")
            .build();

        assert_eq!(config.mountpoint(), Some("/mnt/xearthlayer"));
    }

    #[test]
    fn test_builder_full_chain() {
        let config = ServiceConfig::builder()
            .texture(TextureConfig::new(DdsFormat::BC1))
            .chunk_request_timeout_secs(45)
            .disk_cache_enabled(true)
            .mountpoint("/mnt/test")
            .build();

        assert_eq!(config.texture().format(), DdsFormat::BC1);
        assert_eq!(config.chunk_request_timeout_secs(), 45);
        assert!(config.disk_cache_enabled());
        assert_eq!(config.mountpoint(), Some("/mnt/test"));
    }

    #[test]
    fn test_config_clone() {
        let config = ServiceConfig::builder().mountpoint("/mnt/test").build();
        let cloned = config.clone();
        assert_eq!(config.mountpoint(), cloned.mountpoint());
    }

    #[test]
    fn test_config_debug() {
        let config = ServiceConfig::default();
        let debug_str = format!("{:?}", config);
        assert!(debug_str.contains("ServiceConfig"));
    }
}
