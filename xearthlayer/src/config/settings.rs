//! Settings structs for all configuration sections.
//!
//! Each struct represents one `[section]` of the INI config file.
//! These are pure data types with no parsing or serialization logic.

use std::path::PathBuf;

/// Complete application configuration loaded from config.ini.
#[derive(Debug, Clone)]
pub struct ConfigFile {
    /// General application settings
    pub general: GeneralSettings,
    /// Provider settings
    pub provider: ProviderSettings,
    /// Cache settings
    pub cache: CacheSettings,
    /// Texture settings
    pub texture: TextureSettings,
    /// GPU settings (#487)
    pub gpu: GpuSettings,
    /// Generation settings
    pub generation: GenerationSettings,
    /// X-Plane settings
    pub xplane: XPlaneSettings,
    /// Package manager settings
    pub packages: PackagesSettings,
    /// Logging settings
    pub logging: LoggingSettings,
    /// Prefetch settings for predictive tile caching
    pub prefetch: PrefetchSettings,
    /// Control plane settings for job management and health monitoring
    pub control_plane: ControlPlaneSettings,
    /// Patches settings for custom Ortho4XP tile patches
    pub patches: PatchesSettings,
    /// Executor daemon settings for job/task framework
    pub executor: ExecutorSettings,
    /// FUSE filesystem settings
    pub fuse: FuseSettings,
    /// Night lighting settings
    pub night: NightSettings,
    /// Terminal dashboard settings
    pub tui: TuiSettings,
    /// Network settings
    pub network: NetworkSettings,
}

/// General application settings.
#[derive(Debug, Clone)]
pub struct GeneralSettings {
    /// Enable automatic version update checking on startup (default: true).
    /// When enabled, checks for new versions once per day via a cached HTTP request.
    pub update_check: bool,

    /// Which directory layout this configuration conforms to.
    ///
    /// Managed automatically. `0` means the configuration predates the
    /// versioned layout and its files still live in `~/.xearthlayer`; the
    /// migration stamps [`crate::paths::LAYOUT_VERSION`] once it has run.
    ///
    /// This is what distinguishes "migrated" from "the old directory still
    /// exists", which are different facts: a user may keep files there that no
    /// migration will ever claim.
    pub layout_version: u32,
}

/// Provider configuration.
#[derive(Debug, Clone)]
pub struct ProviderSettings {
    /// Provider type: "apple", "arcgis", "bing", "go2", "google", "mapbox", or "usgs"
    pub provider_type: String,
    /// Google Maps API key (only required for "google" provider)
    pub google_api_key: Option<String>,
    /// MapBox access token (only required for "mapbox" provider)
    pub mapbox_access_token: Option<String>,
}

/// Cache configuration.
#[derive(Debug, Clone)]
pub struct CacheSettings {
    /// Cache directory path
    pub directory: PathBuf,
    /// Memory cache size in bytes
    pub memory_size: usize,
    /// Disk cache size in bytes
    pub disk_size: usize,
    /// Fraction of disk_size allocated to DDS tile cache (0.0-1.0, default: 0.6).
    /// Remainder goes to chunk cache.
    pub dds_disk_ratio: f64,
}

/// Texture configuration.
#[derive(Debug, Clone)]
pub struct TextureSettings {
    /// Compressor backend: `texture.compressor`.
    pub compressor: crate::system::CompressorKind,
}

/// GPU settings (#487): `[gpu]`. Neither written nor read on a Mac, whose
/// one GPU renders X-Plane.
#[derive(Debug, Clone)]
pub struct GpuSettings {
    /// The GPU X-Plane renders with: `integrated`, `discrete`, part of its
    /// name or `pci:<address>`; empty, assumed (the discrete GPUs, else the
    /// integrated GPU; several discrete GPUs are all left alone). Written
    /// by `xearthlayer config gpu`.
    pub xplane_device: String,
    /// The GPUs XEarthLayer encodes on with `gpu` and `auto`: `auto` (every
    /// GPU except X-Plane's) or a comma-separated list.
    pub devices: String,
}

/// Generation configuration.
#[derive(Debug, Clone)]
pub struct GenerationSettings {
    /// Timeout in seconds for generating a single tile.
    /// If exceeded, returns a magenta placeholder.
    /// Default: 10 seconds.
    pub timeout: u64,
}

/// X-Plane configuration.
#[derive(Debug, Clone)]
pub struct XPlaneSettings {
    /// Custom Scenery directory (None = auto-detect)
    pub scenery_dir: Option<PathBuf>,
}

/// Package manager configuration.
#[derive(Debug, Clone)]
pub struct PackagesSettings {
    /// URL to the package library index.
    /// This is where the package manager fetches the list of available packages.
    pub library_url: Option<String>,
    /// Local directory for installed packages. Unset, the package commands use
    /// `paths::packages_dir()`, while `run`'s `packages-installed` check falls
    /// back to the pre-0.5.0 `~/.xearthlayer/packages`.
    pub install_location: Option<PathBuf>,
    /// X-Plane Custom Scenery directory for overlay symlinks.
    /// If None, auto-detects from xplane.scenery_dir or the platform's
    /// X-Plane install reference file (see [`crate::xplane::paths`]).
    pub custom_scenery_path: Option<PathBuf>,
    /// Automatically install overlay packages when installing ortho for same region.
    pub auto_install_overlays: bool,
    /// Suppress the consolidated `yzXEL_overlay/` symlink folder in Custom Scenery
    /// at runtime. Overlay packages are still downloaded and stored locally; this
    /// only controls whether X-Plane sees the consolidated overlay folder when
    /// `xearthlayer run` starts. Useful when running third-party overlay scenery
    /// (e.g., SimHeaven) that would otherwise conflict with XEL overlays.
    pub disable_overlays: bool,
    /// Give SimHeaven X-World Pro priority over XEarthLayer overlays: on every
    /// `run`, overlays are left out of `yzXEL_overlay/` for the continents
    /// X-World Pro covers, and the scenery order and setup are checked.
    pub xworld_pro: bool,
    /// Temporary directory for downloads (unset: `paths::temp_dir()`, the `tmp`
    /// folder in the cache directory).
    pub temp_dir: Option<PathBuf>,
    /// Number of concurrent part downloads (1-10, default: 5).
    pub concurrent_downloads: usize,
}

/// Logging configuration.
#[derive(Debug, Clone)]
pub struct LoggingSettings {
    /// Log file path
    pub file: PathBuf,
}

/// Prefetch configuration for predictive tile caching.
#[derive(Debug, Clone)]
pub struct PrefetchSettings {
    /// Enable predictive tile prefetching based on X-Plane telemetry
    pub enabled: bool,
    /// Web API port for X-Plane SimState polling (default: 8086)
    pub web_api_port: u16,
    /// Interval between prefetch cycles in milliseconds. Default: 2000ms.
    ///
    /// Inert: carried into the orchestrator configuration but never read;
    /// the runner paces cycles with `MIN_CYCLE_INTERVAL`.
    /// Higher values reduce prefetch aggressiveness.
    pub cycle_interval_ms: u64,
    // Transition ramp settings
    /// Altitude climb (feet) above takeoff MSL to release transition hold.
    /// Default: 1000.0, Range: 200-5000
    pub takeoff_climb_ft: f32,
    /// Maximum seconds before timeout release if climb threshold not reached.
    /// Default: 90, Range: 30-300
    pub takeoff_timeout_secs: u64,
    /// Sustained seconds at GS < 40kt before Cruise→Ground transition.
    /// Default: 15, Range: 5-60
    pub landing_hysteresis_secs: u64,
    /// Duration (seconds) of linear ramp from start fraction to full rate.
    /// Default: 30, Range: 10-120
    pub ramp_duration_secs: u64,
    /// Starting prefetch fraction when ramp begins.
    /// Default: 0.25, Range: 0.1-0.5
    pub ramp_start_fraction: f64,

    // Boundary-driven prefetch settings
    /// Buffer tiles for retention.
    /// Extra tiles to retain beyond the visible window.
    /// Default: 1, Range: 0-3
    pub window_buffer: u8,
    /// InProgress staleness timeout in seconds.
    /// How long a region can stay InProgress before being considered stale.
    /// Default: 120, Range: 30-600
    pub stale_region_timeout: u64,
    // Sliding prefetch box settings
    /// Total prefetch box extent per axis in degrees.
    /// X-Plane loads a ~6x6 DSF area around the aircraft. 9 degrees covers
    /// this with 1.5 degree overlap on all sides.
    /// Default: 9.0, Range: 7.0-15.0
    pub box_extent: f64,
    /// Maximum forward bias fraction (0.5 = symmetric, 0.8 = 80/20).
    /// Controls how much the prefetch box shifts forward in the direction of travel.
    /// Default: 0.8, Range: 0.5-0.9
    pub box_max_bias: f64,
    /// Share of the demand lane's capacity given to prefetch.
    /// Default: 0.35, Range: 0.05-0.50
    pub capacity_share: f64,
}

/// Control plane configuration for job management and health monitoring.
#[derive(Debug, Clone)]
pub struct ControlPlaneSettings {
    /// Time threshold in seconds for considering a job stalled.
    /// Jobs in the same stage longer than this are recovered.
    /// Default: 60 seconds
    pub stall_threshold_secs: u64,
    /// Interval in seconds for health monitoring checks.
    /// Default: 5 seconds
    pub health_check_interval_secs: u64,
    /// Timeout in seconds for acquiring a job slot.
    /// On-demand requests wait up to this long before failing.
    /// Default: 30 seconds
    pub semaphore_timeout_secs: u64,
}

/// Patches configuration for custom Ortho4XP tile patches.
#[derive(Debug, Clone)]
pub struct PatchesSettings {
    /// Enable/disable patches functionality.
    /// When enabled, XEL will mount patch tiles from the patches directory.
    /// Default: true
    pub enabled: bool,
    /// Directory containing patch tiles.
    /// Each subdirectory should be a complete Ortho4XP tile with Earth nav data/, terrain/, etc.
    /// Default: `paths::patches_dir()`.
    pub directory: Option<PathBuf>,
}

/// Per-chunk download behaviour for the job/task framework.
///
/// Both fields reach the executor through
/// `ServiceConfig::chunk_download_config`. The executor's own internal sizing
/// (task and channel capacities, resource pools) is derived from the host and
/// is deliberately not configurable.
#[derive(Debug, Clone)]
pub struct ExecutorSettings {
    /// HTTP request timeout in seconds for individual chunk downloads.
    /// Default: 10 seconds
    pub request_timeout_secs: u64,
    /// Maximum retry attempts per failed chunk download.
    /// Default: 3
    pub max_retries: u32,
}

/// Night lighting settings.
#[derive(Debug, Clone)]
pub struct NightSettings {
    /// Generate lit textures from OXO night recipes (default: true).
    /// When false, every lit texture is the minimal black texture.
    pub enabled: bool,
    /// Overall lit brightness multiplier, 0.5 to 1.5 (default: 1.0).
    /// A development setting while the gain curve is tuned.
    pub brightness: f64,
}

/// Terminal dashboard settings.
#[derive(Debug, Clone)]
pub struct TuiSettings {
    /// Symbols on the Status pane: `auto` (default) uses emoji when the
    /// terminal can draw them, `emoji` and `plain` force one set.
    pub symbols: String,
}

/// Network settings (#367).
#[derive(Debug, Clone)]
pub struct NetworkSettings {
    /// How many of XEarthLayer's usual connections to open: all of them,
    /// 75%, 50% or 25% ([`NetworkLevel::percent`](super::NetworkLevel::percent)).
    /// Covers imagery downloads on both executor lanes and package downloads.
    pub connections: super::network::NetworkLevel,
}

/// FUSE filesystem settings for kernel background request limits.
#[derive(Debug, Clone)]
pub struct FuseSettings {
    /// Maximum pending background FUSE requests before the kernel queues.
    /// Higher values allow more concurrent X-Plane scenery reads.
    /// Default: 256
    pub max_background: u16,
    /// Congestion threshold for background FUSE requests.
    /// Kernel starts throttling when pending requests exceed this.
    /// Default: 192 (75% of max_background)
    pub congestion_threshold: u16,
}
