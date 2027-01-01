//! Configuration key access and validation.
//!
//! This module provides a type-safe interface for getting and setting
//! configuration values by key name, with validation via the Specification Pattern.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use thiserror::Error;

use super::file::ConfigFile;
use super::parser::expand_tilde;
use super::size::{format_size, parse_size};

/// Display value used in place of any [`ConfigKey::is_sensitive`] value
/// when the call site has no business showing the raw secret (notably
/// `xearthlayer config list`, which is commonly pasted into bug reports).
///
/// Eight `x` characters: short enough to be obviously a placeholder, long
/// enough that it can't be confused for a short real value.
pub const SENSITIVE_VALUE_MASK: &str = "xxxxxxxx";

/// Errors that can occur when getting or setting configuration values.
#[derive(Debug, Error)]
pub enum ConfigKeyError {
    /// Unknown configuration key.
    #[error("Unknown configuration key '{0}'")]
    UnknownKey(String),

    /// Validation failed for the value.
    #[error("Invalid value for {key}: {reason}")]
    ValidationFailed { key: String, reason: String },

    /// The key is not used on this platform (#487).
    #[error("{0} is not used on macOS: the Mac's one GPU renders X-Plane")]
    NotOnThisPlatform(String),
}

/// Supported configuration keys.
///
/// Each key maps to a specific field in [`ConfigFile`] and knows how to
/// get and set its value with proper validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigKey {
    // General settings
    GeneralUpdateCheck,
    GeneralLayoutVersion,

    // Provider settings
    ProviderType,
    ProviderGoogleApiKey,
    ProviderMapboxAccessToken,

    // Cache settings
    CacheDirectory,
    CacheMemorySize,
    CacheDiskSize,
    CacheDdsDiskRatio,

    // Texture settings
    TextureCompressor,

    // GPU settings (#487)
    GpuXplaneDevice,
    GpuDevices,

    // Generation settings
    GenerationTimeout,

    // X-Plane settings
    XplaneSceneryDir,

    // Packages settings
    PackagesLibraryUrl,
    PackagesInstallLocation,
    PackagesCustomSceneryPath,
    PackagesAutoInstallOverlays,
    PackagesDisableOverlays,
    PackagesXworldPro,
    PackagesTempDir,
    PackagesConcurrentDownloads,

    // Logging settings
    LoggingFile,

    // Prefetch settings
    PrefetchEnabled,
    PrefetchWebApiPort,
    PrefetchCycleIntervalMs,

    // Transition ramp settings
    PrefetchTakeoffClimbFt,
    PrefetchTakeoffTimeoutSecs,
    PrefetchLandingHysteresisSecs,
    PrefetchRampDurationSecs,
    PrefetchRampStartFraction,

    // Boundary-driven prefetch settings
    PrefetchWindowBuffer,
    PrefetchStaleRegionTimeout,
    PrefetchBoxExtent,
    PrefetchBoxMaxBias,
    PrefetchCapacityShare,

    // Patches settings
    PatchesEnabled,
    PatchesDirectory,

    // Executor settings
    ExecutorRequestTimeoutSecs,
    ExecutorMaxRetries,

    // FUSE settings
    FuseMaxBackground,
    FuseCongestionThreshold,

    // Night lighting settings
    NightEnabled,
    NightBrightness,

    // Terminal dashboard settings
    TuiSymbols,

    // Network settings
    NetworkConnections,
}

impl FromStr for ConfigKey {
    type Err = ConfigKeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "general.update_check" => Ok(ConfigKey::GeneralUpdateCheck),
            "general.layout_version" => Ok(ConfigKey::GeneralLayoutVersion),

            "provider.type" => Ok(ConfigKey::ProviderType),
            "provider.google_api_key" => Ok(ConfigKey::ProviderGoogleApiKey),
            "provider.mapbox_access_token" => Ok(ConfigKey::ProviderMapboxAccessToken),

            "cache.directory" => Ok(ConfigKey::CacheDirectory),
            "cache.memory_size" => Ok(ConfigKey::CacheMemorySize),
            "cache.disk_size" => Ok(ConfigKey::CacheDiskSize),
            "cache.dds_disk_ratio" => Ok(ConfigKey::CacheDdsDiskRatio),

            "texture.compressor" => Ok(ConfigKey::TextureCompressor),
            "gpu.xplane_device" => Ok(ConfigKey::GpuXplaneDevice),
            "gpu.devices" => Ok(ConfigKey::GpuDevices),

            "generation.timeout" => Ok(ConfigKey::GenerationTimeout),

            "xplane.scenery_dir" => Ok(ConfigKey::XplaneSceneryDir),

            "packages.library_url" => Ok(ConfigKey::PackagesLibraryUrl),
            "packages.install_location" => Ok(ConfigKey::PackagesInstallLocation),
            "packages.custom_scenery_path" => Ok(ConfigKey::PackagesCustomSceneryPath),
            "packages.auto_install_overlays" => Ok(ConfigKey::PackagesAutoInstallOverlays),
            "packages.disable_overlays" => Ok(ConfigKey::PackagesDisableOverlays),
            "packages.xworld_pro" => Ok(ConfigKey::PackagesXworldPro),
            "packages.temp_dir" => Ok(ConfigKey::PackagesTempDir),
            "packages.concurrent_downloads" => Ok(ConfigKey::PackagesConcurrentDownloads),

            "logging.file" => Ok(ConfigKey::LoggingFile),

            "prefetch.enabled" => Ok(ConfigKey::PrefetchEnabled),
            "prefetch.web_api_port" => Ok(ConfigKey::PrefetchWebApiPort),
            "prefetch.cycle_interval_ms" => Ok(ConfigKey::PrefetchCycleIntervalMs),
            "prefetch.takeoff_climb_ft" => Ok(ConfigKey::PrefetchTakeoffClimbFt),
            "prefetch.takeoff_timeout_secs" => Ok(ConfigKey::PrefetchTakeoffTimeoutSecs),
            "prefetch.landing_hysteresis_secs" => Ok(ConfigKey::PrefetchLandingHysteresisSecs),
            "prefetch.ramp_duration_secs" => Ok(ConfigKey::PrefetchRampDurationSecs),
            "prefetch.ramp_start_fraction" => Ok(ConfigKey::PrefetchRampStartFraction),
            "prefetch.window_buffer" => Ok(ConfigKey::PrefetchWindowBuffer),
            "prefetch.stale_region_timeout" => Ok(ConfigKey::PrefetchStaleRegionTimeout),
            "prefetch.box_extent" => Ok(ConfigKey::PrefetchBoxExtent),
            "prefetch.box_max_bias" => Ok(ConfigKey::PrefetchBoxMaxBias),
            "prefetch.capacity_share" => Ok(ConfigKey::PrefetchCapacityShare),

            // Prewarm settings

            // Patches settings
            "patches.enabled" => Ok(ConfigKey::PatchesEnabled),
            "patches.directory" => Ok(ConfigKey::PatchesDirectory),

            // Executor settings
            "executor.request_timeout_secs" => Ok(ConfigKey::ExecutorRequestTimeoutSecs),
            "executor.max_retries" => Ok(ConfigKey::ExecutorMaxRetries),

            // FUSE settings
            "fuse.max_background" => Ok(ConfigKey::FuseMaxBackground),
            "fuse.congestion_threshold" => Ok(ConfigKey::FuseCongestionThreshold),
            "night.enabled" => Ok(ConfigKey::NightEnabled),
            "tui.symbols" => Ok(ConfigKey::TuiSymbols),
            "network.connections" => Ok(ConfigKey::NetworkConnections),
            "night.brightness" => Ok(ConfigKey::NightBrightness),

            _ => Err(ConfigKeyError::UnknownKey(s.to_string())),
        }
    }
}

impl ConfigKey {
    /// Get the canonical key name (e.g., "packages.library_url").
    pub fn name(&self) -> &'static str {
        match self {
            ConfigKey::GeneralUpdateCheck => "general.update_check",
            ConfigKey::GeneralLayoutVersion => "general.layout_version",
            ConfigKey::ProviderType => "provider.type",
            ConfigKey::ProviderGoogleApiKey => "provider.google_api_key",
            ConfigKey::ProviderMapboxAccessToken => "provider.mapbox_access_token",
            ConfigKey::CacheDirectory => "cache.directory",
            ConfigKey::CacheMemorySize => "cache.memory_size",
            ConfigKey::CacheDiskSize => "cache.disk_size",
            ConfigKey::CacheDdsDiskRatio => "cache.dds_disk_ratio",
            ConfigKey::TextureCompressor => "texture.compressor",
            ConfigKey::GpuXplaneDevice => "gpu.xplane_device",
            ConfigKey::GpuDevices => "gpu.devices",
            ConfigKey::GenerationTimeout => "generation.timeout",
            ConfigKey::XplaneSceneryDir => "xplane.scenery_dir",
            ConfigKey::PackagesLibraryUrl => "packages.library_url",
            ConfigKey::PackagesInstallLocation => "packages.install_location",
            ConfigKey::PackagesCustomSceneryPath => "packages.custom_scenery_path",
            ConfigKey::PackagesAutoInstallOverlays => "packages.auto_install_overlays",
            ConfigKey::PackagesDisableOverlays => "packages.disable_overlays",
            ConfigKey::PackagesXworldPro => "packages.xworld_pro",
            ConfigKey::PackagesTempDir => "packages.temp_dir",
            ConfigKey::PackagesConcurrentDownloads => "packages.concurrent_downloads",
            ConfigKey::LoggingFile => "logging.file",
            ConfigKey::PrefetchEnabled => "prefetch.enabled",
            ConfigKey::PrefetchWebApiPort => "prefetch.web_api_port",
            ConfigKey::PrefetchCycleIntervalMs => "prefetch.cycle_interval_ms",
            ConfigKey::PrefetchTakeoffClimbFt => "prefetch.takeoff_climb_ft",
            ConfigKey::PrefetchTakeoffTimeoutSecs => "prefetch.takeoff_timeout_secs",
            ConfigKey::PrefetchLandingHysteresisSecs => "prefetch.landing_hysteresis_secs",
            ConfigKey::PrefetchRampDurationSecs => "prefetch.ramp_duration_secs",
            ConfigKey::PrefetchRampStartFraction => "prefetch.ramp_start_fraction",
            ConfigKey::PrefetchWindowBuffer => "prefetch.window_buffer",
            ConfigKey::PrefetchStaleRegionTimeout => "prefetch.stale_region_timeout",
            ConfigKey::PrefetchBoxExtent => "prefetch.box_extent",
            ConfigKey::PrefetchBoxMaxBias => "prefetch.box_max_bias",
            ConfigKey::PrefetchCapacityShare => "prefetch.capacity_share",
            // Prewarm settings

            // Patches settings
            ConfigKey::PatchesEnabled => "patches.enabled",
            ConfigKey::PatchesDirectory => "patches.directory",

            // Executor settings
            ConfigKey::ExecutorRequestTimeoutSecs => "executor.request_timeout_secs",
            ConfigKey::ExecutorMaxRetries => "executor.max_retries",

            // FUSE settings
            ConfigKey::FuseMaxBackground => "fuse.max_background",
            ConfigKey::FuseCongestionThreshold => "fuse.congestion_threshold",
            ConfigKey::NightEnabled => "night.enabled",
            ConfigKey::TuiSymbols => "tui.symbols",
            ConfigKey::NetworkConnections => "network.connections",
            ConfigKey::NightBrightness => "night.brightness",
        }
    }

    /// Get the section name (e.g., "packages").
    pub fn section(&self) -> &'static str {
        self.name().split('.').next().unwrap_or("")
    }

    /// Get the key name within the section (e.g., "library_url").
    pub fn key_name(&self) -> &'static str {
        self.name().split('.').nth(1).unwrap_or(self.name())
    }

    /// Whether this key holds a credential or other secret that should
    /// never be displayed verbatim in places that might end up in user
    /// bug reports (notably `xearthlayer config list`).
    ///
    /// Per-call display sites should swap the value for
    /// [`SENSITIVE_VALUE_MASK`] when this returns true. `config get` and
    /// `config set` are intentionally NOT masked: they are authoritative
    /// user actions, and masking them would prevent users from
    /// inspecting or echoing back the value they just configured.
    pub fn is_sensitive(&self) -> bool {
        matches!(
            self,
            ConfigKey::ProviderGoogleApiKey | ConfigKey::ProviderMapboxAccessToken
        )
    }

    /// Get the value from a config file as a string.
    pub fn get(&self, config: &ConfigFile) -> String {
        match self {
            ConfigKey::GeneralUpdateCheck => config.general.update_check.to_string(),
            ConfigKey::GeneralLayoutVersion => config.general.layout_version.to_string(),
            ConfigKey::ProviderType => config.provider.provider_type.clone(),
            ConfigKey::ProviderGoogleApiKey => {
                config.provider.google_api_key.clone().unwrap_or_default()
            }
            ConfigKey::ProviderMapboxAccessToken => config
                .provider
                .mapbox_access_token
                .clone()
                .unwrap_or_default(),
            ConfigKey::CacheDirectory => path_to_display(&config.cache.directory),
            ConfigKey::CacheMemorySize => format_size(config.cache.memory_size),
            ConfigKey::CacheDiskSize => format_size(config.cache.disk_size),
            ConfigKey::CacheDdsDiskRatio => config.cache.dds_disk_ratio.to_string(),
            ConfigKey::TextureCompressor => config.texture.compressor.to_string(),
            ConfigKey::GpuXplaneDevice => config.gpu.xplane_device.clone(),
            ConfigKey::GpuDevices => config.gpu.devices.clone(),
            ConfigKey::GenerationTimeout => config.generation.timeout.to_string(),
            ConfigKey::XplaneSceneryDir => config
                .xplane
                .scenery_dir
                .as_ref()
                .map(|p| path_to_display(p))
                .unwrap_or_default(),
            ConfigKey::PackagesLibraryUrl => {
                config.packages.library_url.clone().unwrap_or_default()
            }
            ConfigKey::PackagesInstallLocation => config
                .packages
                .install_location
                .as_ref()
                .map(|p| path_to_display(p))
                .unwrap_or_default(),
            ConfigKey::PackagesCustomSceneryPath => config
                .packages
                .custom_scenery_path
                .as_ref()
                .map(|p| path_to_display(p))
                .unwrap_or_default(),
            ConfigKey::PackagesAutoInstallOverlays => {
                config.packages.auto_install_overlays.to_string()
            }
            ConfigKey::PackagesDisableOverlays => config.packages.disable_overlays.to_string(),
            ConfigKey::PackagesXworldPro => config.packages.xworld_pro.to_string(),
            ConfigKey::PackagesTempDir => config
                .packages
                .temp_dir
                .as_ref()
                .map(|p| path_to_display(p))
                .unwrap_or_default(),
            ConfigKey::PackagesConcurrentDownloads => {
                config.packages.concurrent_downloads.to_string()
            }
            ConfigKey::LoggingFile => path_to_display(&config.logging.file),
            ConfigKey::PrefetchEnabled => config.prefetch.enabled.to_string(),
            ConfigKey::PrefetchWebApiPort => config.prefetch.web_api_port.to_string(),
            ConfigKey::PrefetchCycleIntervalMs => config.prefetch.cycle_interval_ms.to_string(),
            ConfigKey::PrefetchTakeoffClimbFt => config.prefetch.takeoff_climb_ft.to_string(),
            ConfigKey::PrefetchTakeoffTimeoutSecs => {
                config.prefetch.takeoff_timeout_secs.to_string()
            }
            ConfigKey::PrefetchLandingHysteresisSecs => {
                config.prefetch.landing_hysteresis_secs.to_string()
            }
            ConfigKey::PrefetchRampDurationSecs => config.prefetch.ramp_duration_secs.to_string(),
            ConfigKey::PrefetchRampStartFraction => config.prefetch.ramp_start_fraction.to_string(),
            ConfigKey::PrefetchWindowBuffer => config.prefetch.window_buffer.to_string(),
            ConfigKey::PrefetchStaleRegionTimeout => {
                config.prefetch.stale_region_timeout.to_string()
            }
            ConfigKey::PrefetchBoxExtent => config.prefetch.box_extent.to_string(),
            ConfigKey::PrefetchBoxMaxBias => config.prefetch.box_max_bias.to_string(),
            ConfigKey::PrefetchCapacityShare => config.prefetch.capacity_share.to_string(),
            // Prewarm settings

            // Patches settings
            ConfigKey::PatchesEnabled => config.patches.enabled.to_string(),
            ConfigKey::PatchesDirectory => config
                .patches
                .directory
                .as_ref()
                .map(|p| path_to_display(p))
                .unwrap_or_default(),

            // Executor settings
            ConfigKey::ExecutorRequestTimeoutSecs => {
                config.executor.request_timeout_secs.to_string()
            }
            ConfigKey::ExecutorMaxRetries => config.executor.max_retries.to_string(),

            // FUSE settings
            ConfigKey::FuseMaxBackground => config.fuse.max_background.to_string(),
            ConfigKey::FuseCongestionThreshold => config.fuse.congestion_threshold.to_string(),
            ConfigKey::NightEnabled => config.night.enabled.to_string(),
            ConfigKey::TuiSymbols => config.tui.symbols.clone(),
            ConfigKey::NetworkConnections => config.network.connections.to_string(),
            ConfigKey::NightBrightness => config.night.brightness.to_string(),
        }
    }

    /// Set the value with validation, on this platform.
    pub fn set(&self, config: &mut ConfigFile, value: &str) -> Result<(), ConfigKeyError> {
        self.set_on(config, value, cfg!(target_os = "macos"))
    }

    /// [`set`](Self::set) on a Mac (`apple`) or another platform: a key
    /// that does not apply there is refused (#487).
    pub fn set_on(
        &self,
        config: &mut ConfigFile,
        value: &str,
        apple: bool,
    ) -> Result<(), ConfigKeyError> {
        if !self.applies_on(apple) {
            return Err(ConfigKeyError::NotOnThisPlatform(self.name().to_string()));
        }
        self.validate(value)?;
        self.set_unchecked(config, value);
        Ok(())
    }

    /// Whether the key is read and written on a Mac (`apple`) or another
    /// platform (#487): the `[gpu]` section is neither, on a Mac.
    pub fn applies_on(&self, apple: bool) -> bool {
        !(apple && self.section() == "gpu")
    }

    /// [`applies_on`](Self::applies_on) this platform.
    pub fn applies(&self) -> bool {
        self.applies_on(cfg!(target_os = "macos"))
    }

    /// Set the value without validation. Use `set()` for validated setting.
    fn set_unchecked(&self, config: &mut ConfigFile, value: &str) {
        match self {
            ConfigKey::GeneralUpdateCheck => {
                let v = value.to_lowercase();
                config.general.update_check = v == "true" || v == "1" || v == "yes" || v == "on";
            }
            ConfigKey::GeneralLayoutVersion => {
                if let Ok(n) = value.trim().parse::<u32>() {
                    config.general.layout_version = n;
                }
            }
            ConfigKey::ProviderType => {
                config.provider.provider_type = value.to_lowercase();
            }
            ConfigKey::ProviderGoogleApiKey => {
                config.provider.google_api_key = optional_string(value);
            }
            ConfigKey::ProviderMapboxAccessToken => {
                config.provider.mapbox_access_token = optional_string(value);
            }
            ConfigKey::CacheDirectory => {
                config.cache.directory = expand_tilde(value);
            }
            ConfigKey::CacheMemorySize => {
                // Validation ensures this won't panic
                config.cache.memory_size = parse_size(value).unwrap();
            }
            ConfigKey::CacheDiskSize => {
                config.cache.disk_size = parse_size(value).unwrap();
            }
            ConfigKey::CacheDdsDiskRatio => {
                config.cache.dds_disk_ratio = value.parse().unwrap();
            }
            ConfigKey::TextureCompressor => {
                config.texture.compressor = value.parse().unwrap();
            }
            ConfigKey::GpuXplaneDevice => {
                config.gpu.xplane_device = value.trim().to_string();
            }
            ConfigKey::GpuDevices => {
                config.gpu.devices = value.trim().to_string();
            }
            ConfigKey::GenerationTimeout => {
                config.generation.timeout = value.parse().unwrap();
            }
            ConfigKey::XplaneSceneryDir => {
                config.xplane.scenery_dir = optional_path(value);
            }
            ConfigKey::PackagesLibraryUrl => {
                config.packages.library_url = optional_string(value);
            }
            ConfigKey::PackagesInstallLocation => {
                config.packages.install_location = optional_path(value);
            }
            ConfigKey::PackagesCustomSceneryPath => {
                config.packages.custom_scenery_path = optional_path(value);
            }
            ConfigKey::PackagesAutoInstallOverlays => {
                let v = value.to_lowercase();
                config.packages.auto_install_overlays =
                    v == "true" || v == "1" || v == "yes" || v == "on";
            }
            ConfigKey::PackagesDisableOverlays => {
                let v = value.to_lowercase();
                config.packages.disable_overlays =
                    v == "true" || v == "1" || v == "yes" || v == "on";
            }
            ConfigKey::PackagesXworldPro => {
                let v = value.to_lowercase();
                config.packages.xworld_pro = v == "true" || v == "1" || v == "yes" || v == "on";
            }
            ConfigKey::PackagesTempDir => {
                config.packages.temp_dir = optional_path(value);
            }
            ConfigKey::PackagesConcurrentDownloads => {
                config.packages.concurrent_downloads = value.parse().unwrap();
            }
            ConfigKey::LoggingFile => {
                config.logging.file = expand_tilde(value);
            }
            ConfigKey::PrefetchEnabled => {
                let v = value.to_lowercase();
                config.prefetch.enabled = v == "true" || v == "1" || v == "yes" || v == "on";
            }
            ConfigKey::PrefetchWebApiPort => {
                config.prefetch.web_api_port = value.parse().unwrap();
            }
            ConfigKey::PrefetchCycleIntervalMs => {
                config.prefetch.cycle_interval_ms = value.parse().unwrap();
            }
            ConfigKey::PrefetchTakeoffClimbFt => {
                config.prefetch.takeoff_climb_ft = value.parse().unwrap();
            }
            ConfigKey::PrefetchTakeoffTimeoutSecs => {
                config.prefetch.takeoff_timeout_secs = value.parse().unwrap();
            }
            ConfigKey::PrefetchLandingHysteresisSecs => {
                config.prefetch.landing_hysteresis_secs = value.parse().unwrap();
            }
            ConfigKey::PrefetchRampDurationSecs => {
                config.prefetch.ramp_duration_secs = value.parse().unwrap();
            }
            ConfigKey::PrefetchRampStartFraction => {
                config.prefetch.ramp_start_fraction = value.parse().unwrap();
            }
            ConfigKey::PrefetchWindowBuffer => {
                config.prefetch.window_buffer = value.parse().unwrap();
            }
            ConfigKey::PrefetchStaleRegionTimeout => {
                config.prefetch.stale_region_timeout = value.parse().unwrap();
            }
            ConfigKey::PrefetchBoxExtent => {
                config.prefetch.box_extent = value.parse().unwrap();
            }
            ConfigKey::PrefetchBoxMaxBias => {
                config.prefetch.box_max_bias = value.parse().unwrap();
            }
            ConfigKey::PrefetchCapacityShare => {
                config.prefetch.capacity_share = value.parse().unwrap();
            }

            // Patches settings
            ConfigKey::PatchesEnabled => {
                let v = value.to_lowercase();
                config.patches.enabled = v == "true" || v == "1" || v == "yes" || v == "on";
            }
            ConfigKey::PatchesDirectory => {
                config.patches.directory = optional_path(value);
            }

            // Executor settings
            ConfigKey::ExecutorRequestTimeoutSecs => {
                config.executor.request_timeout_secs = value.parse().unwrap();
            }
            ConfigKey::ExecutorMaxRetries => {
                config.executor.max_retries = value.parse().unwrap();
            }

            // FUSE settings
            ConfigKey::FuseMaxBackground => {
                config.fuse.max_background = value.parse().unwrap();
            }
            ConfigKey::FuseCongestionThreshold => {
                config.fuse.congestion_threshold = value.parse().unwrap();
            }

            // Night lighting settings
            ConfigKey::NightEnabled => {
                config.night.enabled = super::parser::parse_bool(value);
            }
            ConfigKey::NightBrightness => {
                config.night.brightness = value.parse().unwrap();
            }

            // Terminal dashboard settings
            ConfigKey::TuiSymbols => {
                config.tui.symbols = value.to_lowercase();
            }

            // Network settings
            ConfigKey::NetworkConnections => {
                config.network.connections = value.parse().unwrap();
            }
        }
    }

    /// Validate a value according to this key's specification.
    pub fn validate(&self, value: &str) -> Result<(), ConfigKeyError> {
        self.specification()
            .is_satisfied_by(value)
            .map_err(|reason| ConfigKeyError::ValidationFailed {
                key: self.name().to_string(),
                reason,
            })
    }

    /// Whether this key's value must lie in a numeric range. Such a key is
    /// held to its range when `config.ini` is read, by the same rule
    /// [`ConfigKey::validate`] applies to `config set`, because the code that
    /// uses it assumes the range (#401: a `cache.dds_disk_ratio` above 1.0
    /// overflowed the disk budgets).
    pub fn is_range_checked(&self) -> bool {
        self.specification().is_range()
    }

    /// Get the validation specification for this key.
    fn specification(&self) -> Box<dyn ValueSpecification> {
        match self {
            ConfigKey::GeneralUpdateCheck => Box::new(BooleanSpec),
            ConfigKey::GeneralLayoutVersion => Box::new(PositiveIntegerSpec),
            ConfigKey::ProviderType => {
                Box::new(OneOfSpec::new(crate::provider::catalog::PROVIDER_KEYS))
            }
            ConfigKey::ProviderGoogleApiKey => Box::new(AnyStringSpec),
            ConfigKey::ProviderMapboxAccessToken => Box::new(AnyStringSpec),
            ConfigKey::CacheDirectory => Box::new(PathSpec),
            ConfigKey::CacheMemorySize => Box::new(SizeSpec),
            ConfigKey::CacheDiskSize => Box::new(SizeSpec),
            ConfigKey::CacheDdsDiskRatio => Box::new(FloatRangeSpec::new(0.0, 1.0)),
            ConfigKey::TextureCompressor => {
                Box::new(OneOfSpec::new(&crate::system::CompressorKind::NAMES))
            }
            ConfigKey::GpuXplaneDevice => Box::new(XplaneDeviceSpec),
            ConfigKey::GpuDevices => Box::new(GpuDevicesSpec),
            ConfigKey::GenerationTimeout => Box::new(PositiveIntegerSpec),
            ConfigKey::XplaneSceneryDir => Box::new(OptionalPathSpec),
            ConfigKey::PackagesLibraryUrl => Box::new(OptionalUrlSpec),
            ConfigKey::PackagesInstallLocation => Box::new(OptionalPathSpec),
            ConfigKey::PackagesCustomSceneryPath => Box::new(OptionalPathSpec),
            ConfigKey::PackagesAutoInstallOverlays => Box::new(BooleanSpec),
            ConfigKey::PackagesDisableOverlays => Box::new(BooleanSpec),
            ConfigKey::PackagesXworldPro => Box::new(BooleanSpec),
            ConfigKey::PackagesTempDir => Box::new(OptionalPathSpec),
            ConfigKey::PackagesConcurrentDownloads => Box::new(IntegerRangeSpec::new(1, 10)),
            ConfigKey::LoggingFile => Box::new(PathSpec),
            ConfigKey::PrefetchEnabled => Box::new(BooleanSpec),
            ConfigKey::PrefetchWebApiPort => Box::new(IntegerRangeSpec::new(1024, 65535)),
            ConfigKey::PrefetchCycleIntervalMs => Box::new(PositiveIntegerSpec),
            ConfigKey::PrefetchTakeoffClimbFt => Box::new(FloatRangeSpec::new(200.0, 5000.0)),
            ConfigKey::PrefetchTakeoffTimeoutSecs => Box::new(IntegerRangeSpec::new(30, 300)),
            ConfigKey::PrefetchLandingHysteresisSecs => Box::new(IntegerRangeSpec::new(5, 60)),
            ConfigKey::PrefetchRampDurationSecs => Box::new(IntegerRangeSpec::new(10, 120)),
            ConfigKey::PrefetchRampStartFraction => Box::new(FloatRangeSpec::new(0.1, 0.5)),
            ConfigKey::PrefetchWindowBuffer => Box::new(IntegerRangeSpec::new(0, 3)),
            ConfigKey::PrefetchStaleRegionTimeout => Box::new(IntegerRangeSpec::new(30, 600)),
            ConfigKey::PrefetchBoxExtent => Box::new(FloatRangeSpec::new(7.0, 15.0)),
            ConfigKey::PrefetchBoxMaxBias => Box::new(FloatRangeSpec::new(0.5, 0.9)),
            ConfigKey::PrefetchCapacityShare => Box::new(FloatRangeSpec::new(
                crate::executor::MIN_PREFETCH_CAPACITY_SHARE,
                crate::executor::MAX_PREFETCH_CAPACITY_SHARE,
            )),
            // Prewarm settings

            // Patches settings
            ConfigKey::PatchesEnabled => Box::new(BooleanSpec),
            ConfigKey::PatchesDirectory => Box::new(OptionalPathSpec),

            // Executor settings
            ConfigKey::ExecutorRequestTimeoutSecs => Box::new(PositiveIntegerSpec),
            ConfigKey::ExecutorMaxRetries => Box::new(PositiveIntegerSpec),

            // FUSE settings — range: 1-1024 for both
            ConfigKey::FuseMaxBackground => Box::new(IntegerRangeSpec::new(1, 1024)),
            ConfigKey::FuseCongestionThreshold => Box::new(IntegerRangeSpec::new(1, 1024)),
            ConfigKey::NightEnabled => Box::new(BooleanSpec),
            ConfigKey::NightBrightness => Box::new(FloatRangeSpec::new(0.5, 1.5)),
            ConfigKey::TuiSymbols => Box::new(OneOfSpec::new(super::defaults::TUI_SYMBOLS_VALUES)),
            ConfigKey::NetworkConnections => {
                Box::new(OneOfSpec::new(super::network::NETWORK_CONNECTIONS_VALUES))
            }
        }
    }

    /// Get all supported configuration keys.
    ///
    /// Note: Deprecated keys (like pipeline.*) are NOT included here.
    /// They remain parseable for backwards compatibility but are not
    /// expected in new configs. See upgrade.rs DEPRECATED_KEYS for the list.
    pub fn all() -> &'static [ConfigKey] {
        &[
            ConfigKey::GeneralUpdateCheck,
            ConfigKey::GeneralLayoutVersion,
            ConfigKey::ProviderType,
            ConfigKey::ProviderGoogleApiKey,
            ConfigKey::ProviderMapboxAccessToken,
            ConfigKey::CacheDirectory,
            ConfigKey::CacheMemorySize,
            ConfigKey::CacheDiskSize,
            ConfigKey::CacheDdsDiskRatio,
            ConfigKey::TextureCompressor,
            ConfigKey::GpuXplaneDevice,
            ConfigKey::GpuDevices,
            ConfigKey::GenerationTimeout,
            ConfigKey::XplaneSceneryDir,
            ConfigKey::PackagesLibraryUrl,
            ConfigKey::PackagesInstallLocation,
            ConfigKey::PackagesCustomSceneryPath,
            ConfigKey::PackagesAutoInstallOverlays,
            ConfigKey::PackagesDisableOverlays,
            ConfigKey::PackagesXworldPro,
            ConfigKey::PackagesTempDir,
            ConfigKey::PackagesConcurrentDownloads,
            ConfigKey::LoggingFile,
            ConfigKey::PrefetchEnabled,
            ConfigKey::PrefetchWebApiPort,
            ConfigKey::PrefetchCycleIntervalMs,
            ConfigKey::PrefetchTakeoffClimbFt,
            ConfigKey::PrefetchTakeoffTimeoutSecs,
            ConfigKey::PrefetchLandingHysteresisSecs,
            ConfigKey::PrefetchRampDurationSecs,
            ConfigKey::PrefetchRampStartFraction,
            ConfigKey::PrefetchWindowBuffer,
            ConfigKey::PrefetchStaleRegionTimeout,
            ConfigKey::PrefetchBoxExtent,
            ConfigKey::PrefetchBoxMaxBias,
            ConfigKey::PrefetchCapacityShare,
            // Patches settings
            ConfigKey::PatchesEnabled,
            ConfigKey::PatchesDirectory,
            // Executor settings
            ConfigKey::ExecutorRequestTimeoutSecs,
            ConfigKey::ExecutorMaxRetries,
            // FUSE settings
            ConfigKey::FuseMaxBackground,
            ConfigKey::FuseCongestionThreshold,
            // Night lighting settings
            ConfigKey::NightEnabled,
            ConfigKey::NightBrightness,
            // Terminal dashboard settings
            ConfigKey::TuiSymbols,
            // Network settings
            ConfigKey::NetworkConnections,
        ]
    }
}

// ============================================================================
// Value Specifications (Specification Pattern)
// ============================================================================

/// Trait for value validation specifications.
trait ValueSpecification {
    /// Check if the value satisfies this specification.
    /// Returns Ok(()) if valid, Err(reason) if invalid.
    fn is_satisfied_by(&self, value: &str) -> Result<(), String>;

    /// Whether this is a numeric range, which the parser also enforces when
    /// it reads `config.ini` (see [`ConfigKey::is_range_checked`]).
    fn is_range(&self) -> bool {
        false
    }
}

/// Specification that accepts any string value.
struct AnyStringSpec;

impl ValueSpecification for AnyStringSpec {
    fn is_satisfied_by(&self, _value: &str) -> Result<(), String> {
        Ok(())
    }
}

/// `gpu.devices` (#487): `auto`, or comma-separated GPUs, each once.
struct GpuDevicesSpec;

impl ValueSpecification for GpuDevicesSpec {
    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        crate::system::parse_gpu_devices(value).map(|_| ())
    }
}

/// `gpu.xplane_device` (#487): empty, or one GPU, a `pci:` selector being
/// an address.
struct XplaneDeviceSpec;

impl ValueSpecification for XplaneDeviceSpec {
    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        if value.contains(',') {
            Err("names one GPU: X-Plane renders with one".to_string())
        } else {
            crate::system::check_gpu_selector(value)
        }
    }
}

/// Specification that requires the value to be one of a set of options.
struct OneOfSpec {
    options: &'static [&'static str],
}

impl OneOfSpec {
    fn new(options: &'static [&'static str]) -> Self {
        Self { options }
    }
}

impl ValueSpecification for OneOfSpec {
    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        let lower = value.to_lowercase();
        if self.options.iter().any(|opt| *opt == lower) {
            Ok(())
        } else {
            Err(format!("must be one of: {}", self.options.join(", ")))
        }
    }
}

/// Specification for size values (e.g., "2GB", "500MB").
struct SizeSpec;

impl ValueSpecification for SizeSpec {
    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        parse_size(value)
            .map(|_| ())
            .map_err(|_| "must be a size like '2GB', '500MB', or '1024KB'".to_string())
    }
}

/// Specification for positive integer values.
struct PositiveIntegerSpec;

impl ValueSpecification for PositiveIntegerSpec {
    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        value
            .parse::<u64>()
            .map(|_| ())
            .map_err(|_| "must be a positive integer".to_string())
    }
}

/// Specification for integer values within an inclusive range.
struct IntegerRangeSpec {
    min: u64,
    max: u64,
}

impl IntegerRangeSpec {
    fn new(min: u64, max: u64) -> Self {
        Self { min, max }
    }
}

impl ValueSpecification for IntegerRangeSpec {
    fn is_range(&self) -> bool {
        true
    }

    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        value
            .parse::<u64>()
            .map_err(|_| format!("must be an integer between {} and {}", self.min, self.max))
            .and_then(|n| {
                if n >= self.min && n <= self.max {
                    Ok(())
                } else {
                    Err(format!(
                        "must be an integer between {} and {}",
                        self.min, self.max
                    ))
                }
            })
    }
}

/// Specification for floating-point values within an inclusive range.
struct FloatRangeSpec {
    min: f64,
    max: f64,
}

impl FloatRangeSpec {
    fn new(min: f64, max: f64) -> Self {
        Self { min, max }
    }
}

impl ValueSpecification for FloatRangeSpec {
    fn is_range(&self) -> bool {
        true
    }

    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        value
            .parse::<f64>()
            .map_err(|_| format!("must be a number between {} and {}", self.min, self.max))
            .and_then(|n| {
                if n >= self.min && n <= self.max {
                    Ok(())
                } else {
                    Err(format!(
                        "must be a number between {} and {}",
                        self.min, self.max
                    ))
                }
            })
    }
}

/// Specification for boolean values.
struct BooleanSpec;

impl ValueSpecification for BooleanSpec {
    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        let lower = value.to_lowercase();
        let valid = ["true", "false", "yes", "no", "1", "0", "on", "off"];
        if valid.contains(&lower.as_str()) {
            Ok(())
        } else {
            Err("must be true/false, yes/no, 1/0, or on/off".to_string())
        }
    }
}

/// Specification for path values (non-empty).
struct PathSpec;

impl ValueSpecification for PathSpec {
    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        if value.trim().is_empty() {
            Err("must be a valid path".to_string())
        } else {
            Ok(())
        }
    }
}

/// Specification for optional path values (empty allowed).
struct OptionalPathSpec;

impl ValueSpecification for OptionalPathSpec {
    fn is_satisfied_by(&self, _value: &str) -> Result<(), String> {
        // Empty is allowed for optional paths
        Ok(())
    }
}

/// Specification for optional URL values.
struct OptionalUrlSpec;

impl ValueSpecification for OptionalUrlSpec {
    fn is_satisfied_by(&self, value: &str) -> Result<(), String> {
        if value.is_empty() {
            return Ok(());
        }
        if value.starts_with("http://") || value.starts_with("https://") {
            Ok(())
        } else {
            Err("must be a URL starting with 'http://' or 'https://'".to_string())
        }
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Convert path to display string, collapsing home dir to ~.
fn path_to_display(path: &Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if let Ok(stripped) = path.strip_prefix(&home) {
            return format!("~/{}", stripped.display());
        }
    }
    path.display().to_string()
}

/// Convert empty string to None, non-empty to Some.
fn optional_string(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// Convert empty string to None, non-empty to Some path with tilde expansion.
fn optional_path(value: &str) -> Option<PathBuf> {
    if value.is_empty() {
        None
    } else {
        Some(expand_tilde(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_key_parsing() {
        assert_eq!(
            "packages.library_url".parse::<ConfigKey>().unwrap(),
            ConfigKey::PackagesLibraryUrl
        );
        assert_eq!(
            "provider.type".parse::<ConfigKey>().unwrap(),
            ConfigKey::ProviderType
        );
        // Case insensitive
        assert_eq!(
            "PACKAGES.LIBRARY_URL".parse::<ConfigKey>().unwrap(),
            ConfigKey::PackagesLibraryUrl
        );
        assert!("invalid.key".parse::<ConfigKey>().is_err());
        // Retired in #395: BC1 is the only format.
        assert!("texture.format".parse::<ConfigKey>().is_err());
    }

    #[test]
    fn test_key_name_parts() {
        assert_eq!(ConfigKey::PackagesLibraryUrl.section(), "packages");
        assert_eq!(ConfigKey::PackagesLibraryUrl.key_name(), "library_url");
        assert_eq!(ConfigKey::ProviderType.section(), "provider");
        assert_eq!(ConfigKey::ProviderType.key_name(), "type");
    }

    #[test]
    fn is_sensitive_returns_true_for_provider_credentials() {
        assert!(ConfigKey::ProviderGoogleApiKey.is_sensitive());
        assert!(ConfigKey::ProviderMapboxAccessToken.is_sensitive());
    }

    #[test]
    fn is_sensitive_returns_false_for_non_credential_keys() {
        // Spot-check across sections — anything that isn't a credential
        // must round-trip as non-sensitive so that masked output stays
        // narrowly scoped.
        assert!(!ConfigKey::GeneralUpdateCheck.is_sensitive());
        assert!(!ConfigKey::ProviderType.is_sensitive());
        assert!(!ConfigKey::CacheDirectory.is_sensitive());
        assert!(!ConfigKey::PackagesLibraryUrl.is_sensitive());
        assert!(!ConfigKey::LoggingFile.is_sensitive());
        assert!(!ConfigKey::PrefetchEnabled.is_sensitive());
    }

    #[test]
    fn night_enabled_parses_enumerates_and_validates() {
        assert_eq!(
            "night.enabled".parse::<ConfigKey>().unwrap(),
            ConfigKey::NightEnabled
        );
        assert!(ConfigKey::all().contains(&ConfigKey::NightEnabled));
        let mut config = ConfigFile::default();
        assert_eq!(ConfigKey::NightEnabled.get(&config), "true");
        ConfigKey::NightEnabled.set(&mut config, "false").unwrap();
        assert!(!config.night.enabled);
        assert_eq!(ConfigKey::NightEnabled.get(&config), "false");
        assert!(ConfigKey::NightEnabled.set(&mut config, "maybe").is_err());
        assert!(!config.night.enabled, "a rejected value changes nothing");
    }

    #[test]
    fn night_brightness_parses_enumerates_and_validates() {
        assert_eq!(
            "night.brightness".parse::<ConfigKey>().unwrap(),
            ConfigKey::NightBrightness
        );
        assert!(ConfigKey::all().contains(&ConfigKey::NightBrightness));
        let mut config = ConfigFile::default();
        assert_eq!(ConfigKey::NightBrightness.get(&config), "1");
        ConfigKey::NightBrightness.set(&mut config, "1.25").unwrap();
        assert_eq!(config.night.brightness, 1.25);
        assert!(ConfigKey::NightBrightness.set(&mut config, "2.0").is_err());
        assert!(ConfigKey::NightBrightness.set(&mut config, "0.4").is_err());
        assert_eq!(
            config.night.brightness, 1.25,
            "a rejected value changes nothing"
        );
    }

    #[test]
    fn layout_version_round_trips_through_get_and_set() {
        let mut config = ConfigFile::default();
        assert_eq!(ConfigKey::GeneralLayoutVersion.get(&config), "0");
        ConfigKey::GeneralLayoutVersion
            .set(&mut config, "1")
            .unwrap();
        assert_eq!(config.general.layout_version, 1);
        assert_eq!(ConfigKey::GeneralLayoutVersion.get(&config), "1");
    }

    #[test]
    fn layout_version_rejects_a_non_numeric_value() {
        let mut config = ConfigFile::default();
        assert!(ConfigKey::GeneralLayoutVersion
            .set(&mut config, "one")
            .is_err());
        assert_eq!(
            config.general.layout_version, 0,
            "a rejected value changes nothing"
        );
    }

    #[test]
    fn layout_version_is_enumerated_so_config_upgrade_knows_it() {
        // ConfigKey::all() is the valid-key set analyze_config compares
        // against. A key absent from it reads as unknown rather than missing,
        // which is a quieter failure than it sounds.
        assert!(
            ConfigKey::all().contains(&ConfigKey::GeneralLayoutVersion),
            "every key must be enumerated or config upgrade misreports it"
        );
        assert_eq!(
            ConfigKey::all().len(),
            ConfigKey::all()
                .iter()
                .map(|k| k.name())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            "enumerated keys must be unique"
        );
    }

    #[test]
    fn is_sensitive_covers_every_key_exhaustively() {
        // Guard against a future ConfigKey variant being added without
        // a deliberate sensitivity decision: every key in `all()` must
        // be classifiable, and the only `true` results allowed are the
        // two known credentials.
        let sensitive: Vec<ConfigKey> = ConfigKey::all()
            .iter()
            .copied()
            .filter(|k| k.is_sensitive())
            .collect();
        assert_eq!(
            sensitive,
            vec![
                ConfigKey::ProviderGoogleApiKey,
                ConfigKey::ProviderMapboxAccessToken,
            ]
        );
    }

    #[test]
    fn sensitive_value_mask_is_eight_x_chars() {
        // The mask is treated as a constant by the CLI; if it changes,
        // the change must be deliberate (and probably wants to update
        // diagnostics redaction too).
        assert_eq!(SENSITIVE_VALUE_MASK, "xxxxxxxx");
        assert_eq!(SENSITIVE_VALUE_MASK.len(), 8);
    }

    #[test]
    fn test_get_value() {
        let config = ConfigFile::default();

        assert_eq!(ConfigKey::ProviderType.get(&config), "bing");
        assert_eq!(ConfigKey::GenerationTimeout.get(&config), "10");
        assert_eq!(ConfigKey::PackagesAutoInstallOverlays.get(&config), "false");
    }

    #[test]
    fn test_set_value() {
        let mut config = ConfigFile::default();

        ConfigKey::ProviderType.set(&mut config, "google").unwrap();
        assert_eq!(config.provider.provider_type, "google");

        ConfigKey::GenerationTimeout.set(&mut config, "60").unwrap();
        assert_eq!(config.generation.timeout, 60);

        ConfigKey::PackagesAutoInstallOverlays
            .set(&mut config, "true")
            .unwrap();
        assert!(config.packages.auto_install_overlays);
    }

    #[test]
    fn test_validate_provider_type() {
        assert!(ConfigKey::ProviderType.validate("apple").is_ok());
        assert!(ConfigKey::ProviderType.validate("arcgis").is_ok());
        assert!(ConfigKey::ProviderType.validate("bing").is_ok());
        assert!(ConfigKey::ProviderType.validate("go2").is_ok());
        assert!(ConfigKey::ProviderType.validate("google").is_ok());
        assert!(ConfigKey::ProviderType.validate("mapbox").is_ok());
        assert!(ConfigKey::ProviderType.validate("usgs").is_ok());
        assert!(ConfigKey::ProviderType.validate("BING").is_ok()); // Case insensitive
        assert!(ConfigKey::ProviderType.validate("invalid").is_err());
    }

    #[test]
    fn test_validate_url() {
        assert!(ConfigKey::PackagesLibraryUrl.validate("").is_ok());
        assert!(ConfigKey::PackagesLibraryUrl
            .validate("https://example.com")
            .is_ok());
        assert!(ConfigKey::PackagesLibraryUrl
            .validate("http://example.com")
            .is_ok());
        assert!(ConfigKey::PackagesLibraryUrl.validate("not-a-url").is_err());
    }

    #[test]
    fn test_validate_size() {
        assert!(ConfigKey::CacheMemorySize.validate("2GB").is_ok());
        assert!(ConfigKey::CacheMemorySize.validate("500MB").is_ok());
        assert!(ConfigKey::CacheMemorySize.validate("1024KB").is_ok());
        assert!(ConfigKey::CacheMemorySize.validate("invalid").is_err());
    }

    #[test]
    fn test_validate_boolean() {
        for valid in &["true", "false", "yes", "no", "1", "0", "on", "off"] {
            assert!(
                ConfigKey::PackagesAutoInstallOverlays
                    .validate(valid)
                    .is_ok(),
                "Expected '{}' to be valid",
                valid
            );
        }
        assert!(ConfigKey::PackagesAutoInstallOverlays
            .validate("maybe")
            .is_err());
    }

    #[test]
    fn test_validate_positive_integer() {
        assert!(ConfigKey::GenerationTimeout.validate("30").is_ok());
        assert!(ConfigKey::GenerationTimeout.validate("0").is_ok());
        assert!(ConfigKey::GenerationTimeout.validate("-1").is_err());
        assert!(ConfigKey::GenerationTimeout.validate("abc").is_err());
    }

    #[test]
    fn test_set_invalid_value_fails() {
        let mut config = ConfigFile::default();

        let result = ConfigKey::ProviderType.set(&mut config, "invalid");
        assert!(result.is_err());

        // Config should be unchanged
        assert_eq!(config.provider.provider_type, "bing");
    }

    #[test]
    fn test_clear_optional_value() {
        let mut config = ConfigFile::default();

        // Set a value first
        ConfigKey::PackagesLibraryUrl
            .set(&mut config, "https://example.com")
            .unwrap();
        assert!(config.packages.library_url.is_some());

        // Clear it
        ConfigKey::PackagesLibraryUrl.set(&mut config, "").unwrap();
        assert!(config.packages.library_url.is_none());
    }

    #[test]
    fn test_all_keys() {
        let keys = ConfigKey::all();
        assert!(keys.len() > 10); // Sanity check
        assert!(keys.contains(&ConfigKey::ProviderType));
        assert!(keys.contains(&ConfigKey::PackagesLibraryUrl));
    }

    #[test]
    fn test_integer_range_spec() {
        let spec = IntegerRangeSpec::new(30, 300);
        assert!(spec.is_satisfied_by("30").is_ok());
        assert!(spec.is_satisfied_by("300").is_ok());
        assert!(spec.is_satisfied_by("90").is_ok());
        assert!(spec.is_satisfied_by("29").is_err());
        assert!(spec.is_satisfied_by("301").is_err());
        assert!(spec.is_satisfied_by("abc").is_err());
    }

    #[test]
    fn test_float_range_spec() {
        let spec = FloatRangeSpec::new(0.1, 0.5);
        assert!(spec.is_satisfied_by("0.1").is_ok());
        assert!(spec.is_satisfied_by("0.5").is_ok());
        assert!(spec.is_satisfied_by("0.25").is_ok());
        assert!(spec.is_satisfied_by("0.09").is_err());
        assert!(spec.is_satisfied_by("0.51").is_err());
        assert!(spec.is_satisfied_by("abc").is_err());
    }

    /// `f64::from_str` accepts these spellings, so the range check alone
    /// must keep them out (#401).
    #[test]
    fn float_range_spec_rejects_nan_and_infinities() {
        let spec = FloatRangeSpec::new(0.0, 1.0);
        for bad in ["NaN", "nan", "inf", "-inf", "infinity", "-infinity"] {
            assert!(spec.is_satisfied_by(bad).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn config_set_rejects_a_non_finite_dds_disk_ratio() {
        let mut config = ConfigFile::default();
        for bad in ["NaN", "inf", "-inf", "1.5", "-0.1"] {
            assert!(
                ConfigKey::CacheDdsDiskRatio.set(&mut config, bad).is_err(),
                "{bad} must be rejected"
            );
        }
        assert_eq!(
            config.cache.dds_disk_ratio,
            crate::config::DEFAULT_DDS_DISK_RATIO
        );
    }

    #[test]
    fn test_config_key_takeoff_climb_ft_round_trip() {
        let mut config = ConfigFile::default();
        let key = ConfigKey::PrefetchTakeoffClimbFt;
        assert_eq!(key.get(&config), "1000"); // default
        key.set(&mut config, "2000").unwrap();
        assert_eq!(key.get(&config), "2000");
    }

    #[test]
    fn test_window_buffer_config_key() {
        let key = ConfigKey::from_str("prefetch.window_buffer").unwrap();
        assert_eq!(key.name(), "prefetch.window_buffer");
        assert!(key.validate("1").is_ok());
        assert!(key.validate("0").is_ok());
        assert!(key.validate("3").is_ok());
        assert!(key.validate("4").is_err());
    }

    #[test]
    fn test_stale_region_timeout_config_key() {
        let key = ConfigKey::from_str("prefetch.stale_region_timeout").unwrap();
        assert_eq!(key.name(), "prefetch.stale_region_timeout");
        assert!(key.validate("120").is_ok());
        assert!(key.validate("30").is_ok());
        assert!(key.validate("600").is_ok());
        assert!(key.validate("29").is_err());
        assert!(key.validate("601").is_err());
    }

    #[test]
    fn test_packages_disable_overlays_round_trip() {
        let key = ConfigKey::from_str("packages.disable_overlays").unwrap();
        assert_eq!(key.name(), "packages.disable_overlays");
        assert_eq!(key.section(), "packages");
        assert!(!key.is_sensitive());

        let mut config = ConfigFile::default();
        // Default
        assert_eq!(key.get(&config), "false");
        assert!(!config.packages.disable_overlays);

        // Accepts every truthy form the BooleanSpec allows
        for truthy in &["true", "1", "yes", "on", "TRUE", "YES"] {
            key.set(&mut config, truthy).unwrap();
            assert!(
                config.packages.disable_overlays,
                "Expected '{}' to set true",
                truthy
            );
        }
        // And falsy
        key.set(&mut config, "false").unwrap();
        assert!(!config.packages.disable_overlays);

        // Validation rejects garbage
        assert!(key.validate("maybe").is_err());

        // Listed in all()
        assert!(ConfigKey::all().contains(&ConfigKey::PackagesDisableOverlays));
    }

    #[test]
    fn test_packages_xworld_pro_round_trip() {
        let key = ConfigKey::from_str("packages.xworld_pro").unwrap();
        assert_eq!(key.name(), "packages.xworld_pro");
        assert_eq!(key.section(), "packages");
        assert!(!key.is_sensitive());

        let mut config = ConfigFile::default();
        assert_eq!(key.get(&config), "false");
        assert!(!config.packages.xworld_pro);

        for truthy in &["true", "1", "yes", "on", "TRUE"] {
            key.set(&mut config, truthy).unwrap();
            assert!(
                config.packages.xworld_pro,
                "Expected '{}' to set true",
                truthy
            );
        }
        key.set(&mut config, "false").unwrap();
        assert!(!config.packages.xworld_pro);

        assert!(key.validate("maybe").is_err());
        assert!(ConfigKey::all().contains(&ConfigKey::PackagesXworldPro));
    }

    #[test]
    fn test_new_prefetch_keys_in_all() {
        let all = ConfigKey::all();
        assert!(all.contains(&ConfigKey::PrefetchWindowBuffer));
        assert!(all.contains(&ConfigKey::PrefetchStaleRegionTimeout));
    }

    #[test]
    fn test_boundary_prefetch_keys_round_trip() {
        let mut config = ConfigFile::default();

        ConfigKey::PrefetchWindowBuffer
            .set(&mut config, "2")
            .unwrap();
        assert_eq!(ConfigKey::PrefetchWindowBuffer.get(&config), "2");

        ConfigKey::PrefetchStaleRegionTimeout
            .set(&mut config, "300")
            .unwrap();
        assert_eq!(ConfigKey::PrefetchStaleRegionTimeout.get(&config), "300");
    }

    #[test]
    fn test_config_key_ramp_start_fraction_validation() {
        let key = ConfigKey::PrefetchRampStartFraction;
        assert!(key.validate("0.25").is_ok());
        assert!(key.validate("0.1").is_ok());
        assert!(key.validate("0.5").is_ok());
        assert!(key.validate("0.05").is_err());
        assert!(key.validate("0.6").is_err());
    }

    #[test]
    fn test_config_key_capacity_share_validation() {
        let key: ConfigKey = "prefetch.capacity_share".parse().unwrap();
        assert_eq!(key, ConfigKey::PrefetchCapacityShare);
        assert!(key.validate("0.05").is_ok());
        assert!(key.validate("0.35").is_ok());
        assert!(key.validate("0.50").is_ok());
        assert!(key.validate("0.04").is_err());
        assert!(key.validate("0.51").is_err());
        assert!(key.validate("abc").is_err());
    }

    #[test]
    fn test_config_key_capacity_share_round_trip() {
        let mut config = ConfigFile::default();
        assert_eq!(ConfigKey::PrefetchCapacityShare.get(&config), "0.35");
        ConfigKey::PrefetchCapacityShare
            .set(&mut config, "0.2")
            .unwrap();
        assert_eq!(config.prefetch.capacity_share, 0.2);
        assert_eq!(ConfigKey::PrefetchCapacityShare.get(&config), "0.2");
    }

    #[test]
    fn test_dds_disk_ratio_config_key_parse() {
        let key: ConfigKey = "cache.dds_disk_ratio".parse().unwrap();
        assert_eq!(key, ConfigKey::CacheDdsDiskRatio);
        assert_eq!(key.name(), "cache.dds_disk_ratio");
    }

    #[test]
    fn test_dds_disk_ratio_validation() {
        let key = ConfigKey::CacheDdsDiskRatio;
        assert!(key.validate("0.0").is_ok());
        assert!(key.validate("0.6").is_ok());
        assert!(key.validate("1.0").is_ok());
        assert!(key.validate("0.75").is_ok());
        assert!(key.validate("-0.1").is_err());
        assert!(key.validate("1.1").is_err());
        assert!(key.validate("abc").is_err());
    }

    #[test]
    fn test_dds_disk_ratio_round_trip() {
        let mut config = ConfigFile::default();
        let key = ConfigKey::CacheDdsDiskRatio;
        assert_eq!(key.get(&config), "0.6"); // default
        key.set(&mut config, "0.75").unwrap();
        assert_eq!(key.get(&config), "0.75");
        assert!((config.cache.dds_disk_ratio - 0.75).abs() < f64::EPSILON);
    }

    #[test]
    fn test_dds_disk_ratio_in_all_keys() {
        let all = ConfigKey::all();
        assert!(all.contains(&ConfigKey::CacheDdsDiskRatio));
    }

    #[test]
    fn test_texture_compressor_key_parse() {
        let key: ConfigKey = "texture.compressor".parse().unwrap();
        assert_eq!(key, ConfigKey::TextureCompressor);
        assert_eq!(key.name(), "texture.compressor");
    }

    #[test]
    fn the_gpu_keys_parse_and_the_retired_one_does_not() {
        for (name, key) in [
            ("gpu.xplane_device", ConfigKey::GpuXplaneDevice),
            ("gpu.devices", ConfigKey::GpuDevices),
        ] {
            assert_eq!(name.parse::<ConfigKey>().unwrap(), key);
            assert_eq!(key.name(), name);
            assert!(ConfigKey::all().contains(&key));
        }
        assert!(
            "texture.gpu_device".parse::<ConfigKey>().is_err(),
            "retired in #487"
        );
    }

    #[test]
    fn test_texture_compressor_validation() {
        let key = ConfigKey::TextureCompressor;
        assert!(key.validate("software").is_ok());
        assert!(key.validate("ispc").is_ok());
        assert!(key.validate("gpu").is_ok());
        assert!(key.validate("auto").is_ok());
        assert!(key.validate("AUTO").is_ok());
        assert!(key.validate("invalid").is_err());
    }

    #[test]
    fn the_gpu_keys_are_validated() {
        let devices = ConfigKey::GpuDevices;
        for ok in [
            "auto",
            "AUTO",
            "integrated",
            "integrated, RTX 4090",
            "pci:0000:01:00.0",
            "pci:01:00.0",
        ] {
            assert!(devices.validate(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "integrated,,discrete",
            "auto, integrated",
            "Radeon, radeon",
        ] {
            assert!(devices.validate(bad).is_err(), "{bad}");
        }
        let xplane = ConfigKey::GpuXplaneDevice;
        for ok in [
            "",
            "discrete",
            "NVIDIA GeForce RTX 5090",
            "pci:0000:01:00.0",
            "pci:01:00.0",
        ] {
            assert!(xplane.validate(ok).is_ok(), "{ok}");
        }
        assert!(
            xplane.validate("RTX 5090, RTX 4090").is_err(),
            "one GPU renders X-Plane"
        );
        for key in [ConfigKey::GpuDevices, ConfigKey::GpuXplaneDevice] {
            assert!(
                key.validate("pci:01:00").is_err(),
                "{key:?}: not an address"
            );
        }
    }

    /// On a Mac the `[gpu]` section is neither written nor read, so `config
    /// set` refuses its keys there (#487).
    #[test]
    fn the_gpu_keys_do_not_apply_on_a_mac() {
        let mut config = ConfigFile::default();
        for key in [ConfigKey::GpuXplaneDevice, ConfigKey::GpuDevices] {
            assert!(key.applies_on(false) && !key.applies_on(true));
            let error = key.set_on(&mut config, "discrete", true).unwrap_err();
            assert!(error.to_string().contains("macOS"), "{error}");
        }
        assert!(ConfigKey::TextureCompressor.applies_on(true));
        ConfigKey::GpuDevices
            .set_on(&mut config, "integrated, RTX 4090", false)
            .unwrap();
        assert_eq!(config.gpu.devices, "integrated, RTX 4090");
        assert_eq!(ConfigKey::GpuDevices.get(&config), "integrated, RTX 4090");
    }

    #[test]
    fn executor_pool_keys_are_no_longer_settable() {
        // Removed in #249. Pool sizing is derived from the tuned policy in
        // ResourcePoolConfig::default(); `config set` must not offer a lever
        // that would silently undo it.
        for key in [
            "executor.network_concurrent",
            "executor.cpu_concurrent",
            "executor.disk_io_concurrent",
        ] {
            assert!(
                ConfigKey::from_str(key).is_err(),
                "{key} should no longer resolve to a ConfigKey"
            );
        }
    }

    #[test]
    fn tui_symbols_parses_enumerates_and_validates() {
        assert_eq!(
            "tui.symbols".parse::<ConfigKey>().unwrap(),
            ConfigKey::TuiSymbols
        );
        assert!(ConfigKey::all().contains(&ConfigKey::TuiSymbols));
        let mut config = ConfigFile::default();
        assert_eq!(ConfigKey::TuiSymbols.get(&config), "auto");
        for value in ["emoji", "plain", "auto"] {
            ConfigKey::TuiSymbols.set(&mut config, value).unwrap();
            assert_eq!(ConfigKey::TuiSymbols.get(&config), value);
        }
        ConfigKey::TuiSymbols.set(&mut config, "PLAIN").unwrap();
        assert_eq!(config.tui.symbols, "plain");
        assert!(ConfigKey::TuiSymbols.set(&mut config, "ascii").is_err());
        assert_eq!(
            config.tui.symbols, "plain",
            "a rejected value changes nothing"
        );
    }

    #[test]
    fn network_connections_parses_enumerates_and_validates() {
        use crate::config::NetworkLevel;
        assert_eq!(
            "network.connections".parse::<ConfigKey>().unwrap(),
            ConfigKey::NetworkConnections
        );
        assert!(ConfigKey::all().contains(&ConfigKey::NetworkConnections));
        let mut config = ConfigFile::default();
        assert_eq!(ConfigKey::NetworkConnections.get(&config), "high");
        for value in ["max", "low", "medium", "high"] {
            ConfigKey::NetworkConnections
                .set(&mut config, value)
                .unwrap();
            assert_eq!(ConfigKey::NetworkConnections.get(&config), value);
        }
        ConfigKey::NetworkConnections
            .set(&mut config, "LOW")
            .unwrap();
        assert_eq!(config.network.connections, NetworkLevel::Low);
        assert!(ConfigKey::NetworkConnections
            .set(&mut config, "turbo")
            .is_err());
        assert_eq!(
            config.network.connections,
            NetworkLevel::Low,
            "a rejected value changes nothing"
        );
    }

    #[test]
    fn fuse_macos_backend_is_no_longer_a_setting() {
        // macOS mounts through macFUSE's FSKit backend only: nothing to choose.
        assert!("fuse.macos_backend".parse::<ConfigKey>().is_err());
    }

    #[test]
    fn prefetch_mode_is_no_longer_a_setting() {
        // #340: `prefetch.enabled` is the only switch.
        assert!("prefetch.mode".parse::<ConfigKey>().is_err());
    }

    #[test]
    fn calibration_keys_are_no_longer_settable() {
        for key in [
            "prefetch.calibration_aggressive_threshold",
            "prefetch.calibration_opportunistic_threshold",
            "prefetch.calibration_sample_duration",
        ] {
            assert!(key.parse::<ConfigKey>().is_err(), "{key}");
        }
    }
}
