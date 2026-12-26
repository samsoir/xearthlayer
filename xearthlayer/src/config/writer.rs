//! INI serialization logic for converting `ConfigFile` → INI string.
//!
//! This module contains the `to_config_string()` function that produces
//! the commented INI representation written to `config.ini`.

use std::path::Path;

use super::help::ini_comment;
use super::keys::ConfigKey;
use super::settings::ConfigFile;
use super::size::format_size;

/// Convert a `ConfigFile` to a commented INI string for saving.
/// The `[packages]` comments come from [`super::help`], shared with the
/// package manager's Settings tab (#336).
///
/// As a Mac (`apple`) or another platform writes it: a Mac writes no `[gpu]`
/// section (#487).
pub(super) fn to_config_string(config: &ConfigFile, apple: bool) -> String {
    let google_api_key = config.provider.google_api_key.as_deref().unwrap_or("");
    let mapbox_access_token = config.provider.mapbox_access_token.as_deref().unwrap_or("");
    let scenery_dir = config
        .xplane
        .scenery_dir
        .as_ref()
        .map(|p| path_to_string(p))
        .unwrap_or_default();
    let library_url = config.packages.library_url.as_deref().unwrap_or("");
    let install_location = config
        .packages
        .install_location
        .as_ref()
        .map(|p| path_to_string(p))
        .unwrap_or_default();
    let custom_scenery_path = config
        .packages
        .custom_scenery_path
        .as_ref()
        .map(|p| path_to_string(p))
        .unwrap_or_default();
    let auto_install_overlays = if config.packages.auto_install_overlays {
        "true"
    } else {
        "false"
    };
    let disable_overlays = if config.packages.disable_overlays {
        "true"
    } else {
        "false"
    };
    let xworld_pro = if config.packages.xworld_pro {
        "true"
    } else {
        "false"
    };
    let temp_dir = config
        .packages
        .temp_dir
        .as_ref()
        .map(|p| path_to_string(p))
        .unwrap_or_default();

    let update_check = if config.general.update_check {
        "true"
    } else {
        "false"
    };

    format!(
        r#"[general]
; Check for new versions on startup (default: true)
; When enabled, performs a single HTTP request once per day (no telemetry)
update_check = {}

; Directory layout this configuration conforms to. Managed automatically:
; 0 means the layout predates versioning and files still live in ~/.xearthlayer.
; Do not edit unless you are recovering from a failed migration.
layout_version = {}

[provider]
; Imagery provider:
;   apple  - Apple Maps (free, tokens auto-acquired via DuckDuckGo)
;   arcgis - ArcGIS World Imagery (free, global coverage)
;   bing   - Bing Maps (free, no key required)
;   go2    - Google Maps via public tile servers (free, no key required, same as Ortho4XP)
;   google - Google Maps official API (paid, requires API key)
;   mapbox - MapBox satellite (free tier available, requires access token)
;   usgs   - USGS orthoimagery (free, US coverage only)
type = {}
; Google Maps API key (only required when type = google)
; Get one at: https://console.cloud.google.com (enable Map Tiles API)
google_api_key = {}
; MapBox access token (only required when type = mapbox)
; Get one at: https://www.mapbox.com/
mapbox_access_token = {}

[cache]
; Base directory for disk cache storage. Chunks are stored in <directory>/chunks/
; If empty, defaults to ~/.cache/xearthlayer (Linux) or platform cache directory
; Example: directory = /mnt/fast-ssd/xearthlayer
directory = {}
; Memory cache size (default: 2GB) - uses RAM for fastest access
; Supports: KB, MB, GB suffixes (e.g., 500MB, 2GB, 4GB)
memory_size = {}
; Disk cache size (default: 20GB) - persistent storage for tiles
; Supports: KB, MB, GB suffixes (e.g., 10GB, 20GB, 50GB)
disk_size = {}
; Fraction of disk cache allocated to DDS tiles (default: 0.6)
; Remainder goes to raw imagery chunk cache. Range: 0.0 - 1.0
dds_disk_ratio = {}

[texture]
; Texture compressor backend: ispc (SIMD on the CPU, recommended), software,
; gpu (every tile to a GPU) or auto (each tile to the CPU or a GPU, whichever
; finishes it first)
compressor = {}

{gpu_section}[generation]
; Timeout in seconds for generating a single tile (default: 10)
; If exceeded, returns a magenta placeholder texture
timeout = {}

[executor]
; Per-chunk download behaviour. Concurrency and resource pool sizes are
; derived from the host and are not configurable.

; HTTP request timeout in seconds for individual chunk downloads (default: 10)
request_timeout_secs = {}
; Maximum retry attempts per failed chunk download (default: 3)
max_retries = {}

[xplane]
; X-Plane Custom Scenery directory for mounting scenery packs
; If empty, auto-detects from the X-Plane install reference file
; (Linux: ~/.x-plane/x-plane_install_12.txt, macOS: ~/Library/Preferences/x-plane_install_12.txt)
; This is also where packages are installed by 'xearthlayer packages install'
scenery_dir = {}

[packages]
{help_library_url}
library_url = {}
{help_install_location}
install_location = {}
{help_custom_scenery_path}
custom_scenery_path = {}
{help_auto_install_overlays}
auto_install_overlays = {}
{help_disable_overlays}
disable_overlays = {}
{help_xworld_pro}
xworld_pro = {}
{help_temp_dir}
temp_dir = {}
{help_concurrent_downloads}
concurrent_downloads = {}

[logging]
; Log file path
; Default: {log_default}
file = {}

[prefetch]
; Enable predictive tile prefetching based on X-Plane telemetry (default: true)
; Telemetry comes from the X-Plane Web API (web_api_port); no X-Plane setup is needed
enabled = {}
; Web API port for X-Plane SimState polling (default: 8086, range: 1024-65535)
web_api_port = {}

; Interval between prefetch cycles in milliseconds (default: 2000)
; Currently has no effect: cycles run at a fixed 2 second interval
cycle_interval_ms = {}

; Transition ramp settings (takeoff phase management)
; Altitude climb (feet) above takeoff MSL to release transition hold (default: 1000, range: 200-5000)
takeoff_climb_ft = {}
; Maximum seconds before timeout release if climb not reached (default: 90, range: 30-300)
takeoff_timeout_secs = {}
; Sustained seconds at GS < 40kt before landing detection (default: 15, range: 5-60)
landing_hysteresis_secs = {}
; Duration (secs) of linear ramp from start fraction to full rate (default: 30, range: 10-120)
ramp_duration_secs = {}
; Starting prefetch fraction when ramp begins (default: 0.25, range: 0.1-0.5)
ramp_start_fraction = {}

; Region lifecycle settings
; Regions retained beyond the prefetch box on each side (default: 1, range: 0-3)
window_buffer = {}
; InProgress staleness timeout in seconds (default: 120, range: 30-600)
stale_region_timeout = {}

; Prefetch box settings (used by both ground and cruise phases)
; Total prefetch box extent per axis in degrees (default: 7.0, range: 7.0-15.0)
; On the ground: used directly with symmetric bias, producing a square box centered on the aircraft.
; In cruise: the maximum of a speed-proportional ramp from box_min_extent, with heading bias.
box_extent = {}
; Maximum forward bias fraction (default: 0.8, range: 0.5-0.9)
; Controls how much the prefetch box shifts forward in the direction of travel
; 0.5 = symmetric, 0.8 = 80% ahead / 20% behind on the primary axis
box_max_bias = {}
; Share of the machine given to prefetch, as a fraction of the capacity FUSE
; demand gets (default: 0.35, range: 0.05-0.50). Prefetch never delays X-Plane's
; own tile requests; this sets how much CPU it may use alongside the simulator.
; Download connections are not limited by it. Lower it if prefetch costs frame rate.
capacity_share = {}

[patches]
; Settings for custom Ortho4XP tile patches (airport addon mesh/elevation support).
; Patches provide custom elevation/mesh data while XEL generates textures dynamically.

; Enable/disable patches functionality (default: true)
; When enabled, XEL will mount patch tiles from the patches directory.
enabled = {}
; Directory containing patch tiles
; Default: {patches_default}
; Each subdirectory should be a complete Ortho4XP tile with:
;   - Earth nav data/*.dsf (custom mesh/elevation)
;   - terrain/*.ter (terrain definition files)
;   - textures/ (optional - XEL generates these on-demand)
; Priority is determined by alphabetical folder naming (A < B < Z)
directory = {}

[fuse]
; FUSE kernel settings for concurrent background request limits.
; Higher values allow more concurrent X-Plane scenery reads, preventing
; freezes at DSF boundaries. Only modify if you understand FUSE internals.

; Maximum pending background FUSE requests before the kernel queues (default: 256, range: 1-1024)
; The Linux kernel default of 12 severely limits X-Plane's concurrent scenery reads.
max_background = {}
; Congestion threshold for background FUSE requests (default: 192, range: 1-1024)
; Kernel starts throttling when pending requests exceed this. Convention: 75% of max_background.
congestion_threshold = {}

[night]
; Night lighting from OXO night recipes in installed packages.
; Lit textures are generated from your own X-Plane lit art. false = always dark.
enabled = {}
; Overall lit brightness, 0.5 to 1.5. A development setting.
brightness = {}

[tui]
; Status pane symbols: auto, emoji or plain (default: auto).
; auto uses emoji when the terminal can draw them and plain symbols otherwise.
symbols = {}

[network]
{help_network_connections}
connections = {}
"#,
        update_check,
        config.general.layout_version,
        config.provider.provider_type,
        google_api_key,
        mapbox_access_token,
        path_to_string(&config.cache.directory),
        format_size(config.cache.memory_size),
        format_size(config.cache.disk_size),
        config.cache.dds_disk_ratio,
        config.texture.compressor,
        config.generation.timeout,
        // Executor settings
        config.executor.request_timeout_secs,
        config.executor.max_retries,
        scenery_dir,
        library_url,
        install_location,
        custom_scenery_path,
        auto_install_overlays,
        disable_overlays,
        xworld_pro,
        temp_dir,
        config.packages.concurrent_downloads,
        path_to_string(&config.logging.file),
        config.prefetch.enabled,
        config.prefetch.web_api_port,
        config.prefetch.cycle_interval_ms,
        config.prefetch.takeoff_climb_ft,
        config.prefetch.takeoff_timeout_secs,
        config.prefetch.landing_hysteresis_secs,
        config.prefetch.ramp_duration_secs,
        config.prefetch.ramp_start_fraction,
        config.prefetch.window_buffer,
        config.prefetch.stale_region_timeout,
        config.prefetch.box_extent,
        config.prefetch.box_max_bias,
        config.prefetch.capacity_share,
        config.patches.enabled,
        config
            .patches
            .directory
            .as_ref()
            .map(|p| path_to_string(p))
            .unwrap_or_default(),
        // FUSE settings
        config.fuse.max_background,
        config.fuse.congestion_threshold,
        // Night lighting settings
        config.night.enabled,
        config.night.brightness,
        // Terminal dashboard settings
        config.tui.symbols,
        // Network settings
        config.network.connections,
        gpu_section = gpu_section(config, apple),
        help_library_url = ini_comment(ConfigKey::PackagesLibraryUrl),
        help_network_connections = ini_comment(ConfigKey::NetworkConnections),
        help_install_location = ini_comment(ConfigKey::PackagesInstallLocation),
        help_custom_scenery_path = ini_comment(ConfigKey::PackagesCustomSceneryPath),
        help_auto_install_overlays = ini_comment(ConfigKey::PackagesAutoInstallOverlays),
        help_disable_overlays = ini_comment(ConfigKey::PackagesDisableOverlays),
        help_xworld_pro = ini_comment(ConfigKey::PackagesXworldPro),
        help_temp_dir = ini_comment(ConfigKey::PackagesTempDir),
        help_concurrent_downloads = ini_comment(ConfigKey::PackagesConcurrentDownloads),
        log_default = path_to_string(&crate::paths::log_file()),
        patches_default = path_to_string(&crate::paths::patches_dir()),
    )
}

/// The `[gpu]` section (#487), or nothing on a Mac, where it is neither
/// written nor read.
fn gpu_section(config: &ConfigFile, apple: bool) -> String {
    if apple {
        return String::new();
    }
    format!(
        "[gpu]\n\
         ; The GPU X-Plane renders with: integrated, discrete, part of its name,\n\
         ; or pci:<address> (two GPUs of one name). Empty: XEarthLayer assumes\n\
         ; the discrete GPU, else the integrated GPU; with several discrete GPUs,\n\
         ; auto encodes on none of them. Run xearthlayer config gpu to choose.\n\
         ; auto never encodes on X-Plane's GPU unless devices names it; gpu falls\n\
         ; back on it, with a warning, when devices selects no other GPU.\n\
         xplane_device = {}\n\
         ; The GPUs XEarthLayer encodes on with texture.compressor = gpu or auto:\n\
         ; auto (every GPU except X-Plane's) or a comma-separated list.\n\
         devices = {}\n\n",
        config.gpu.xplane_device, config.gpu.devices
    )
}

/// Convert path to string, collapsing home dir to ~.
pub(super) fn path_to_string(path: &Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if let Ok(stripped) = path.strip_prefix(&home) {
            return format!("~/{}", stripped.display());
        }
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::super::defaults::*;
    use super::super::settings::ConfigFile;
    use tempfile::TempDir;

    #[test]
    fn test_save_and_load() {
        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().join("config.ini");

        let mut config = ConfigFile::default();
        config.provider.provider_type = "google".to_string();
        config.provider.google_api_key = Some("test-api-key".to_string());
        config.cache.memory_size = 4 * 1024 * 1024 * 1024; // 4GB
        config.executor.request_timeout_secs = 60;

        config.save_to(&config_path).unwrap();

        let loaded = ConfigFile::load_from(&config_path).unwrap();

        assert_eq!(loaded.provider.provider_type, "google");
        assert_eq!(
            loaded.provider.google_api_key,
            Some("test-api-key".to_string())
        );
        assert_eq!(loaded.cache.memory_size, 4 * 1024 * 1024 * 1024); // 4GB from config
        assert_eq!(loaded.executor.request_timeout_secs, 60);
    }

    #[test]
    fn test_packages_config_defaults() {
        let config = ConfigFile::default();
        // Default library URL is the official XEarthLayer package library
        assert_eq!(
            config.packages.library_url,
            Some(DEFAULT_LIBRARY_URL.to_string())
        );
        assert!(config.packages.temp_dir.is_none());
    }

    #[test]
    fn test_patches_config_defaults() {
        let config = ConfigFile::default();
        assert!(config.patches.enabled);
        // Default directory comes from the paths resolver
        assert!(config.patches.directory.is_some());
        let dir = config.patches.directory.unwrap();
        assert!(dir.ends_with("patches"));
    }

    #[test]
    fn xworld_pro_survives_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        let mut config = ConfigFile::default();
        config.packages.xworld_pro = true;
        config.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("xworld_pro = true"), "{text}");
        assert!(ConfigFile::load_from(&path).unwrap().packages.xworld_pro);
    }

    /// `[gpu]` follows `[texture]`, except on a Mac, where it is neither
    /// written nor read; `texture.gpu_device` is never written (#487).
    #[test]
    fn the_gpu_section_is_written_after_texture_except_on_a_mac() {
        let mut config = ConfigFile::default();
        config.gpu.xplane_device = "NVIDIA GeForce RTX 5090".to_string();
        config.gpu.devices = "integrated, RTX 4090".to_string();
        let linux = super::to_config_string(&config, false);
        let texture = linux.find("[texture]").unwrap();
        let gpu = linux.find("[gpu]").expect("written");
        let generation = linux.find("[generation]").unwrap();
        assert!(texture < gpu && gpu < generation, "{linux}");
        assert!(
            linux.contains("xplane_device = NVIDIA GeForce RTX 5090\n"),
            "{linux}"
        );
        assert!(
            linux.contains("devices = integrated, RTX 4090\n"),
            "{linux}"
        );
        let mac = super::to_config_string(&config, true);
        assert!(
            !mac.contains("[gpu]") && !mac.contains("xplane_device"),
            "{mac}"
        );
        for text in [&linux, &mac] {
            assert!(!text.contains("gpu_device"), "{text}");
        }
    }

    /// The `[gpu]` comment says what the file takes, `pci:` addresses
    /// included, what empty means, the command that writes it (#487), and
    /// last when X-Plane's GPU is used: never by `auto` unless `devices`
    /// names it, by `gpu` as a warned fallback (Ruling 37).
    #[test]
    fn the_gpu_comment_names_addresses_the_assumption_and_config_gpu() {
        let text = super::to_config_string(&ConfigFile::default(), false);
        let section = &text[text.find("[gpu]").unwrap()..text.find("[generation]").unwrap()];
        for said in [
            "pci:<address>",
            "Empty: XEarthLayer assumes",
            "several discrete GPUs",
            "xearthlayer config gpu",
            "; auto never encodes on X-Plane's GPU unless devices names it; gpu falls\n",
            "; back on it, with a warning, when devices selects no other GPU.\nxplane_device",
        ] {
            assert!(section.contains(said), "{said}: {section}");
        }
        assert!(!section.contains('\u{2014}') && !section.contains('\u{2013}'));
    }

    #[test]
    fn the_gpu_section_survives_a_save_and_a_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        let mut config = ConfigFile::default();
        config.gpu.xplane_device = "Radeon".to_string();
        config.gpu.devices = "RTX 4090".to_string();
        config.save_to_on(&path, false).unwrap();
        let loaded = ConfigFile::load_from_on(&path, false).unwrap();
        assert_eq!(
            (
                loaded.gpu.xplane_device.as_str(),
                loaded.gpu.devices.as_str()
            ),
            ("Radeon", "RTX 4090")
        );
    }
}
