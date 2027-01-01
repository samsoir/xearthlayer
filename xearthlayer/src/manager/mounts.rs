//! Multi-mount manager for tracking and managing FUSE mounts.
//!
//! This module provides the `MountManager` which coordinates mounting
//! multiple ortho packages simultaneously. Each ortho package gets its
//! own FUSE mount where DDS files are generated on-demand.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::config::defaults::{
    DEFAULT_FUSE_CONGESTION_THRESHOLD, DEFAULT_FUSE_MAX_BACKGROUND, DEFAULT_GENERATION_TIMEOUT_SECS,
};
use crate::fuse::fuse3::Fuse3OrthoUnionFS;
use crate::fuse::SpawnedMountHandle;
use crate::geo_index::{DsfRegion, GeoIndex, PatchCoverage};
use crate::metrics::{RecentFuseDemand, TelemetrySnapshot};
use crate::ortho_union::{
    default_cache_path, IndexBuildProgressCallback, OrthoUnionIndex, OrthoUnionIndexBuilder,
};
use crate::patches::{extract_dsf_regions, PatchDiscovery};
use crate::prefetch::{PrefetchStateObserver, TileRequestCallback};
use crate::service::{ServiceConfig, ServiceError, XEarthLayerService};
use xearthlayer_package::{
    InstalledPackage as PackageInstalledPackage, Package as PackageCore, PackageType,
};

use super::local::LocalPackageStore;
use super::{ManagerError, ManagerResult};

/// The folder in Custom Scenery the consolidated ortho volume mounts on.
pub const ORTHO_MOUNT_FOLDER: &str = "zzXEL_ortho";

/// How long the ortho volume may take to appear in the mount table after
/// fuse3 returns from the mount, before the log says it never did.
const MOUNT_TABLE_DEADLINE: Duration = Duration::from_secs(2);

/// Logs the macFUSE volume serving the ortho mount and the macFUSE version,
/// once after mounting, so a flight log says what it was flown on (#362).
/// Read from the mount table, with a bounded wait because fuse3 can return
/// before the volume is listed. Warns when the volume never appears, or
/// appears without the `fskit` flag: XEarthLayer mounts through FSKit only.
fn log_macfuse_mount(mountpoint: &Path) {
    let version = crate::system::installed_macfuse_version();
    let version = version.as_deref().unwrap_or("unknown");
    match crate::system::wait_for_macfuse_mount(mountpoint, MOUNT_TABLE_DEADLINE) {
        Some(mount) if mount.fskit => tracing::info!(
            mountpoint = %mount.path,
            macfuse = version,
            "macFUSE FSKit volume mounted"
        ),
        Some(mount) => tracing::warn!(
            mountpoint = %mount.path,
            macfuse = version,
            "macFUSE volume mounted, but not served by FSKit: no fskit flag in the mount table"
        ),
        None => tracing::warn!(
            mountpoint = %mountpoint.display(),
            macfuse = version,
            timeout = ?MOUNT_TABLE_DEADLINE,
            "macFUSE volume not in the mount table after mounting"
        ),
    }
}

/// Information about an active mount.
#[derive(Debug)]
pub struct ActiveMount {
    /// The region code.
    pub region: String,
    /// The package type.
    pub package_type: PackageType,
    /// Path where the package is mounted.
    pub mountpoint: PathBuf,
}

/// Result of mounting the consolidated ortho union filesystem.
#[derive(Debug)]
pub struct ConsolidatedOrthoMountResult {
    /// Path where the consolidated ortho is mounted.
    pub mountpoint: PathBuf,
    /// Total number of sources (patches + packages).
    pub source_count: usize,
    /// Total files in the union index.
    pub file_count: usize,
    /// Names of patches included (if any).
    pub patch_names: Vec<String>,
    /// Regions of packages included.
    pub package_regions: Vec<String>,
    /// Whether the mount succeeded.
    pub success: bool,
    /// Error message if mount failed.
    pub error: Option<String>,
}

impl ConsolidatedOrthoMountResult {
    /// Create a successful consolidated mount result.
    pub fn success(
        mountpoint: PathBuf,
        source_count: usize,
        file_count: usize,
        patch_names: Vec<String>,
        package_regions: Vec<String>,
    ) -> Self {
        Self {
            mountpoint,
            source_count,
            file_count,
            patch_names,
            package_regions,
            success: true,
            error: None,
        }
    }

    /// Create a failed consolidated mount result.
    pub fn failure(mountpoint: PathBuf, error: String) -> Self {
        Self {
            mountpoint,
            source_count: 0,
            file_count: 0,
            patch_names: Vec::new(),
            package_regions: Vec::new(),
            success: false,
            error: Some(error),
        }
    }

    /// Create a result indicating no sources were found (not an error).
    pub fn no_sources() -> Self {
        Self {
            mountpoint: PathBuf::new(),
            source_count: 0,
            file_count: 0,
            patch_names: Vec::new(),
            package_regions: Vec::new(),
            success: true,
            error: None,
        }
    }
}

/// Manager for multiple FUSE mounts.
///
/// Coordinates mounting and unmounting of ortho packages. Each ortho
/// package gets its own FUSE mount where DDS textures are generated
/// on-demand as X-Plane requests them.
///
/// Overlay packages are not mounted via FUSE since they contain only
/// static DSF files that don't need on-demand generation.
pub struct MountManager {
    /// Active mount sessions, keyed by region.
    /// Uses SpawnedMountHandle which can be safely dropped from any context.
    sessions: HashMap<String, SpawnedMountHandle>,
    /// Services that own the Tokio runtimes - MUST be kept alive while sessions are active.
    /// The service contains the runtime that processes DDS generation requests.
    services: HashMap<String, XEarthLayerService>,
    /// Mount information for display purposes.
    mounts: HashMap<String, ActiveMount>,
    /// Target scenery directory for mounts (e.g., X-Plane Custom Scenery).
    /// If None, packages are mounted in-place.
    scenery_path: Option<PathBuf>,
    /// Active patches union filesystem mount (if any).
    patches_session: Option<SpawnedMountHandle>,
    /// Patches mount info for display.
    patches_mount: Option<ActiveMount>,
    /// Service for patches (owns the runtime for DDS generation).
    patches_service: Option<XEarthLayerService>,
    /// Consolidated ortho union filesystem mount (if any).
    consolidated_session: Option<SpawnedMountHandle>,
    /// Consolidated ortho mount info for display.
    consolidated_mount: Option<ActiveMount>,
    /// Service for consolidated ortho (owns the runtime for DDS generation).
    consolidated_service: Option<XEarthLayerService>,
    /// OrthoUnionIndex for DSF tile enumeration (tile-based prefetch).
    /// This is populated when mounting consolidated ortho.
    ortho_union_index: Option<Arc<OrthoUnionIndex>>,
    /// Geospatial reference index for region-level ownership queries.
    /// Populated with PatchCoverage data when mounting consolidated ortho.
    geo_index: Option<Arc<GeoIndex>>,
    /// Maximum pending background FUSE requests (kernel limit).
    fuse_max_background: u16,
    /// Congestion threshold for background FUSE requests (kernel limit).
    fuse_congestion_threshold: u16,
    /// Upper bound in seconds for a single DDS generation behind a FUSE read.
    generation_timeout_secs: u64,
    /// Whether the ortho mount serves generated night lighting (`night.enabled`).
    night_enabled: bool,
    /// Outcome of the last night lit source resolution.
    night_lighting: crate::night::NightLighting,
    /// Overall lit brightness multiplier (`night.brightness`).
    night_brightness: f64,
    /// The ortho mount's lit source, told to stop its background work
    /// before the mount comes down.
    lit_source: Option<Arc<dyn crate::night::LitTextureSource>>,
}

impl MountManager {
    /// Create a new mount manager that mounts packages in-place.
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            services: HashMap::new(),
            mounts: HashMap::new(),
            scenery_path: None,
            patches_session: None,
            patches_mount: None,
            patches_service: None,
            consolidated_session: None,
            consolidated_mount: None,
            consolidated_service: None,
            ortho_union_index: None,
            geo_index: None,
            fuse_max_background: DEFAULT_FUSE_MAX_BACKGROUND,
            fuse_congestion_threshold: DEFAULT_FUSE_CONGESTION_THRESHOLD,
            generation_timeout_secs: DEFAULT_GENERATION_TIMEOUT_SECS,
            night_enabled: false,
            night_lighting: crate::night::NightLighting::Off,
            night_brightness: crate::night::DEFAULT_NIGHT_BRIGHTNESS,
            lit_source: None,
        }
    }

    /// Create a new mount manager that mounts packages to a target scenery directory.
    ///
    /// When a scenery path is set, packages from `install_location` are mounted
    /// as directories in the scenery path (e.g., Custom Scenery).
    pub fn with_scenery_path(scenery_path: &std::path::Path) -> Self {
        let mut manager = Self::new();
        manager.scenery_path = Some(scenery_path.to_path_buf());
        manager
    }

    /// Set the FUSE kernel background request limits.
    ///
    /// These control how many concurrent background requests the Linux kernel
    /// allows before throttling FUSE operations. Higher values prevent X-Plane
    /// sim freezes at DSF boundaries.
    pub fn set_fuse_limits(&mut self, max_background: u16, congestion_threshold: u16) {
        self.fuse_max_background = max_background;
        self.fuse_congestion_threshold = congestion_threshold;
    }

    /// Enable or disable generated night lighting for the ortho mount.
    ///
    /// Off by default; the service turns it on from `night.enabled`. When on
    /// but the X-Plane installation cannot be found, lit textures stay black.
    pub fn set_night_lighting(&mut self, enabled: bool) {
        self.night_enabled = enabled;
    }

    /// What night lighting is doing this session: off, lit, or enabled but
    /// dark because the X-Plane installation was not found. `Off` until the
    /// ortho mount is built.
    pub fn night_lighting(&self) -> crate::night::NightLighting {
        self.night_lighting
    }

    /// Resolve the lit source for the ortho mount and record the outcome for
    /// [`night_lighting`](Self::night_lighting).
    fn resolve_night_lit_source(
        &mut self,
        index: &OrthoUnionIndex,
        disk: Option<Arc<dyn crate::cache::Cache>>,
        memory: Option<crate::night::LitMemoryBudget>,
        ortho_mount: &Path,
        demand: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Option<Arc<dyn crate::night::LitTextureSource>> {
        let source = self.night_lit_source(index, disk, memory, ortho_mount, demand);
        self.lit_source = source.clone();
        self.night_lighting = if source.is_some() {
            crate::night::NightLighting::Lit
        } else {
            crate::night::NightLighting::Dark
        };
        source
    }

    /// Overall lit brightness for the night lit source (`night.brightness`).
    pub fn set_night_brightness(&mut self, brightness: f64) {
        self.night_brightness = brightness;
    }

    /// The lit source for this installation, or `None` (black) when the
    /// X-Plane installation behind the scenery path cannot be found. `disk`
    /// is the lit disk tier, `None` when caching is off. `memory` is its
    /// payload memory, the session's share of `cache.memory_size` (the
    /// source's floor when `None`). `ortho_mount` is
    /// XEL's own mount point, which the road service must not read back.
    /// `demand` is `true` while ortho demand is in flight; pre-generation
    /// waits for it to clear.
    /// Nothing is read from the installation here: the road service lists
    /// its scenery packs on the first DSF hint.
    fn night_lit_source(
        &self,
        index: &OrthoUnionIndex,
        disk: Option<Arc<dyn crate::cache::Cache>>,
        memory: Option<crate::night::LitMemoryBudget>,
        ortho_mount: &Path,
        demand: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Option<Arc<dyn crate::night::LitTextureSource>> {
        let scenery = self.scenery_path.as_ref()?;
        let env = match crate::xplane::XPlaneEnvironment::from_custom_scenery_path(scenery) {
            Ok(env) => env,
            Err(e) => {
                tracing::warn!(error = %e, "Night lighting: X-Plane installation not found; lit textures stay dark");
                return None;
            }
        };
        let art_root = env
            .resources_path()
            .join("default scenery")
            .join("1000 world terrain");
        let prefs = env
            .installation_path()
            .join("Output")
            .join("preferences")
            .join("X-Plane.prf");
        // The lit disk tier's one set of permits, shared by the source and
        // the road service: the night permit budget counts it once.
        let disk_permits = crate::night::LitDiskPermits::new();
        let mut source = crate::night::NightLitSource::new(
            Arc::new(crate::night::RecipeStore::from_index(index)),
            Arc::new(crate::night::LaminarArt::new(art_root)),
            Arc::new(crate::night::StartupTextureSetting::read(&prefs)),
            disk_permits.clone(),
        )
        .with_brightness(self.night_brightness);
        let roads = crate::night::roads::service::RoadService::new(
            env.installation_path().to_path_buf(),
            vec![ortho_mount.to_path_buf()],
            disk.clone(),
            disk_permits,
        );
        source = source.with_roads(roads);
        if let Some(disk) = disk {
            source = source.with_disk_cache(disk);
        }
        if let Some(demand) = demand {
            source = source.with_demand_gate(demand);
        }
        if let Some(memory) = memory {
            source = source.with_memory_budget(memory);
        }
        // Shared, so it pre-generates what its probe answers lit (#433).
        Some(source.shared())
    }

    /// Set the upper bound for a single DDS generation behind a FUSE read.
    ///
    /// This is the only limit on how long a FUSE `read()` on a virtual DDS tile
    /// can block; on expiry a placeholder texture is returned.
    pub fn set_generation_timeout(&mut self, timeout_secs: u64) {
        self.generation_timeout_secs = timeout_secs;
    }

    /// Get the number of active mounts.
    pub fn mount_count(&self) -> usize {
        self.sessions.len()
    }

    /// Check if any mounts are active.
    pub fn has_mounts(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// List active mounts.
    pub fn list_mounts(&self) -> Vec<&ActiveMount> {
        self.mounts.values().collect()
    }

    /// Check if a specific region is mounted.
    pub fn is_mounted(&self, region: &str) -> bool {
        self.sessions.contains_key(&region.to_lowercase())
    }

    /// Check if patches are mounted.
    pub fn has_patches(&self) -> bool {
        self.patches_session.is_some()
    }

    /// Get patches mount info (if mounted).
    pub fn patches_mount(&self) -> Option<&ActiveMount> {
        self.patches_mount.as_ref()
    }

    /// Mount all ortho sources as a single consolidated FUSE filesystem.
    ///
    /// This method creates a unified mount at `zzXEL_ortho` that includes:
    /// - All patches from `patches_dir` (highest priority via `_patches/` prefix)
    /// - All installed ortho packages from `store` (sorted alphabetically by region)
    ///
    /// This is the recommended mounting method as it provides:
    /// - Single mount point for X-Plane scenery management
    /// - Shared DDS generation resources
    /// - Unified file resolution with clear precedence rules
    ///
    /// # Arguments
    ///
    /// * `patches_dir` - Directory containing patch folders
    /// * `store` - Local package store for discovering installed packages
    /// * `service_builder` - Builder for creating the shared DDS service
    ///
    /// # Returns
    ///
    /// `ConsolidatedOrthoMountResult` indicating success/failure and source counts.
    pub fn mount_consolidated_ortho(
        &mut self,
        patches_dir: &std::path::Path,
        store: &LocalPackageStore,
        service_builder: &ServiceBuilder,
    ) -> ConsolidatedOrthoMountResult {
        self.mount_consolidated_ortho_with_progress(patches_dir, store, service_builder, None)
    }

    /// Mount consolidated ortho with progress callback.
    ///
    /// This variant allows tracking the index building progress for UI feedback.
    /// The progress callback is called during index building with updates about
    /// the current phase, sources being scanned, and files indexed.
    ///
    /// # Arguments
    ///
    /// * `patches_dir` - Path to patches directory
    /// * `store` - Local package store
    /// * `service_builder` - Service builder for FUSE mount
    /// * `progress` - Optional callback for progress updates
    pub fn mount_consolidated_ortho_with_progress(
        &mut self,
        patches_dir: &std::path::Path,
        store: &LocalPackageStore,
        service_builder: &ServiceBuilder,
        progress: Option<IndexBuildProgressCallback>,
    ) -> ConsolidatedOrthoMountResult {
        // Skip if already mounted
        if self.consolidated_session.is_some() {
            return ConsolidatedOrthoMountResult::failure(
                PathBuf::new(),
                "Consolidated ortho already mounted".to_string(),
            );
        }

        // Determine mountpoint
        let mountpoint = if let Some(ref scenery_path) = self.scenery_path {
            scenery_path.join(ORTHO_MOUNT_FOLDER)
        } else {
            return ConsolidatedOrthoMountResult::failure(
                PathBuf::new(),
                "No scenery path configured for consolidated mount".to_string(),
            );
        };

        // Build the union index with patches and packages
        let mut builder = OrthoUnionIndexBuilder::new();

        // Add patches (if patches directory exists)
        builder = builder.with_patches_dir(patches_dir);

        // Collect patch names for result (before building index)
        let patch_names: Vec<String> = {
            let discovery = PatchDiscovery::new(patches_dir);
            if discovery.exists() {
                discovery
                    .find_valid_patches()
                    .unwrap_or_default()
                    .iter()
                    .map(|p| p.name.clone())
                    .collect()
            } else {
                Vec::new()
            }
        };

        // Discover and add installed ortho packages
        let packages = match store.list() {
            Ok(p) => p,
            Err(e) => {
                return ConsolidatedOrthoMountResult::failure(
                    mountpoint,
                    format!("Failed to list packages: {}", e),
                );
            }
        };

        let mut package_regions = Vec::new();
        for pkg in packages {
            // Only include enabled ortho packages
            if pkg.package_type() != PackageType::Ortho {
                continue;
            }

            // Convert manager's InstalledPackage to package's InstalledPackage
            let core_pkg =
                PackageCore::new(pkg.region(), pkg.package_type(), pkg.version().clone());
            let pkg_installed = PackageInstalledPackage::new(core_pkg, &pkg.path);
            builder = builder.add_package(pkg_installed);
            package_regions.push(pkg.region().to_string());
        }

        // Check if there are any sources
        if patch_names.is_empty() && package_regions.is_empty() {
            tracing::info!("No patches or packages found, skipping consolidated mount");
            return ConsolidatedOrthoMountResult::no_sources();
        }

        // Build the index with optional progress reporting and caching
        let cache_path = default_cache_path();
        let index = match builder.build_with_progress(progress, cache_path.as_deref()) {
            Ok(i) => i,
            Err(e) => {
                return ConsolidatedOrthoMountResult::failure(
                    mountpoint,
                    format!("Failed to build ortho union index: {}", e),
                );
            }
        };

        let source_count = index.source_count();
        let file_count = index.file_count();

        // Build GeoIndex by extracting DSF regions from patch sources
        let geo_index = Arc::new(GeoIndex::new());
        let mut patched_entries = Vec::new();
        for source in index.sources() {
            if source.is_patch() {
                for (lat, lon) in extract_dsf_regions(&source.source_path) {
                    patched_entries.push((
                        DsfRegion::new(lat, lon),
                        PatchCoverage {
                            patch_name: source.display_name.clone(),
                        },
                    ));
                }
            }
        }
        if !patched_entries.is_empty() {
            geo_index.populate(patched_entries);
            tracing::info!(
                regions = geo_index.count::<PatchCoverage>(),
                "GeoIndex populated with patch coverage"
            );
        }

        tracing::info!(
            sources = source_count,
            files = file_count,
            patches = patch_names.len(),
            packages = package_regions.len(),
            "Built consolidated ortho union index"
        );

        // A previous run that died hard (crash, SIGKILL, system sleep) can
        // leave a stale FUSE mount on the mountpoint; mounting over it fails
        // (macFUSE: ENXIO "Device not configured"). A stale mount also makes
        // exists() report false, so recovery must happen before the directory
        // check below.
        crate::system::recover_stale_fuse_mount(&mountpoint);

        // Create the mountpoint directory. On macOS an empty one is recreated
        // first: fskitd refuses a folder made while its drive ignored
        // ownership, even after ownership is turned back on (#369).
        match crate::system::prepare_mount_folder(&mountpoint, cfg!(target_os = "macos")) {
            Ok(crate::system::MountFolder::Recreated) => {
                tracing::info!(mountpoint = %mountpoint.display(), "Recreated the empty mount folder");
            }
            Ok(_) => {}
            Err(e) => {
                return ConsolidatedOrthoMountResult::failure(
                    mountpoint,
                    format!("Failed to create mountpoint directory: {}", e),
                );
            }
        }

        // Create the service (owns the Tokio runtime for DDS generation)
        // Use XEarthLayerService::start() with integrated cache and metrics.
        //
        // The blocking pool is sized from the executor's pool capacities
        // rather than tokio's 512 default: it carries DDS encoding and disk
        // I/O, and at 512 threads it ratchets glibc's arena high-water mark on
        // every excursion. See runtime::build_service_runtime and issue #227.
        //
        // The cap covers both lanes (#296), each with its own CPU and disk
        // I/O pools. `LaneSizing::from_configured_share` is the single source
        // of that sizing, here and in the runtime builder that sizes the
        // pools, so the cap and the pools it bounds cannot diverge.
        let blocking_cap = crate::executor::LaneSizing::from_configured_share(
            service_builder.service_config().prefetch_capacity_share(),
        )
        .blocking_threads_required();
        let runtime = match crate::runtime::build_service_runtime(blocking_cap) {
            Ok(r) => r,
            Err(e) => {
                return ConsolidatedOrthoMountResult::failure(
                    mountpoint,
                    format!("Failed to create runtime for service: {}", e),
                );
            }
        };

        let mut service = match runtime.block_on(service_builder.build_service_async()) {
            Ok(s) => s,
            Err(e) => {
                return ConsolidatedOrthoMountResult::failure(
                    mountpoint,
                    format!("Failed to create service: {}", e),
                );
            }
        };

        // Transfer runtime ownership to the service so it stays alive
        service.set_owned_runtime(runtime);

        // Get DdsClient and runtime from the service
        let dds_client = match service.dds_client() {
            Some(client) => client,
            None => {
                return ConsolidatedOrthoMountResult::failure(
                    mountpoint,
                    "DDS client not available (async provider required)".to_string(),
                );
            }
        };
        let expected_dds_size = service.expected_dds_size();
        let runtime_handle = service.runtime_handle().clone();

        // Store the index for tile-based prefetcher to use later
        let index_for_prefetch = Arc::new(index);

        // Build the prefetch state observer (#176): detects when FUSE has to
        // generate a tile on demand in a region prefetch already marked
        // Prefetched or NoCoverage, and demotes that region so it is
        // re-prefetched instead of leaving a stale, contradicted claim.
        let metrics_client = service.metrics_client();
        let mut state_observer = PrefetchStateObserver::new(Arc::clone(&geo_index));
        if let Some(ref metrics) = metrics_client {
            state_observer = state_observer.with_metrics_client(metrics.clone());
        }
        let state_observer = Arc::new(state_observer);

        // Create and mount the consolidated ortho union filesystem with DDS access channel
        // Wire FUSE kernel limits for concurrent background request control
        // The client carries the pinned-tile budget it reports FUSE demand from,
        // so the filesystem accounts against the same one prefetch reads (#246).
        let pinned_budget = dds_client.pinned_budget();

        let mut ortho_union_fs =
            Fuse3OrthoUnionFS::new((*index_for_prefetch).clone(), dds_client, expected_dds_size)
                .with_geo_index(Arc::clone(&geo_index))
                .with_state_observer(state_observer)
                .with_fuse_limits(self.fuse_max_background, self.fuse_congestion_threshold)
                .with_timeout(Duration::from_secs(self.generation_timeout_secs));

        if let Some(budget) = pinned_budget {
            ortho_union_fs = ortho_union_fs.with_pinned_budget(budget);
        }

        if self.night_enabled {
            if let Some(source) = self.resolve_night_lit_source(
                &index_for_prefetch,
                service.lit_disk_cache(),
                service.lit_memory_budget(),
                &mountpoint,
                service.demand_in_flight(),
            ) {
                ortho_union_fs = ortho_union_fs.with_lit_source(source);
            }
        }

        // Wire metrics client for coalesced request tracking
        if let Some(metrics) = metrics_client {
            ortho_union_fs = ortho_union_fs.with_metrics(metrics);
        }
        let mountpoint_str = mountpoint.to_string_lossy();

        let mount_result = runtime_handle.block_on(ortho_union_fs.mount_spawned(&mountpoint_str));

        match mount_result {
            Ok(session) => {
                let mount_info = ActiveMount {
                    region: "consolidated".to_string(),
                    package_type: PackageType::Ortho,
                    mountpoint: mountpoint.clone(),
                };

                // Store service to keep runtime alive, then store session and mount info
                self.consolidated_service = Some(service);
                self.consolidated_session = Some(session);
                self.consolidated_mount = Some(mount_info);

                // Store indexes for tile-based prefetcher
                self.ortho_union_index = Some(index_for_prefetch);
                self.geo_index = Some(geo_index);

                tracing::info!(
                    mountpoint = %mountpoint.display(),
                    sources = source_count,
                    files = file_count,
                    "Consolidated ortho union filesystem mounted"
                );

                if cfg!(target_os = "macos") {
                    log_macfuse_mount(&mountpoint);
                }

                ConsolidatedOrthoMountResult::success(
                    mountpoint,
                    source_count,
                    file_count,
                    patch_names,
                    package_regions,
                )
            }
            Err(e) => {
                ConsolidatedOrthoMountResult::failure(mountpoint, format!("Failed to mount: {}", e))
            }
        }
    }

    /// Check if consolidated ortho is mounted.
    pub fn has_consolidated_ortho(&self) -> bool {
        self.consolidated_session.is_some()
    }

    /// Get consolidated ortho mount info (if mounted).
    pub fn consolidated_mount(&self) -> Option<&ActiveMount> {
        self.consolidated_mount.as_ref()
    }

    /// Get a reference to the OrthoUnionIndex for tile-based prefetching.
    ///
    /// The index is created when mounting consolidated ortho and can be used
    /// by the tile-based prefetcher to enumerate DDS files within DSF tiles.
    ///
    /// # Returns
    ///
    /// `Some(index)` if consolidated ortho is mounted, `None` otherwise.
    pub fn ortho_union_index(&self) -> Option<Arc<OrthoUnionIndex>> {
        self.ortho_union_index.clone()
    }

    /// Get the GeoIndex for geospatial ownership queries.
    ///
    /// The index is created when mounting consolidated ortho and populated
    /// with PatchCoverage data from patch sources.
    pub fn geo_index(&self) -> Option<Arc<GeoIndex>> {
        self.geo_index.clone()
    }

    /// Unmount a specific region.
    ///
    /// # Arguments
    ///
    /// * `region` - The region code to unmount
    pub fn unmount(&mut self, region: &str) -> ManagerResult<()> {
        let key = region.to_lowercase();

        if !self.sessions.contains_key(&key) {
            return Err(ManagerError::PackageNotFound {
                region: region.to_string(),
                package_type: "ortho".to_string(),
            });
        }

        // Remove session first - Drop will trigger unmount via fusermount
        self.sessions.remove(&key);
        // Then remove service - this shuts down the runtime
        self.services.remove(&key);
        self.mounts.remove(&key);

        Ok(())
    }

    /// Unmount all packages.
    ///
    /// Sessions are unmounted in reverse order of mounting.
    /// Patches are unmounted last (they were mounted first).
    pub fn unmount_all(&mut self) {
        // Background lit work stops first: nothing it would do is wanted.
        if let Some(source) = self.lit_source.take() {
            source.shutdown();
        }

        // Collect keys to unmount (reverse order for clean shutdown)
        let keys: Vec<String> = self.sessions.keys().cloned().collect();

        for key in keys.into_iter().rev() {
            // Remove session first - Drop will trigger unmount via fusermount
            self.sessions.remove(&key);
            // Then remove service - this shuts down the runtime
            self.services.remove(&key);
            self.mounts.remove(&key);
        }

        // Unmount patches (if mounted separately)
        self.patches_session = None;
        self.patches_mount = None;
        self.patches_service = None;

        // Unmount consolidated ortho (if mounted)
        self.consolidated_session = None;
        self.consolidated_mount = None;
        self.consolidated_service = None;

        // Clear tile-based prefetch resources
        self.ortho_union_index = None;
        self.geo_index = None;
    }

    /// Get a reference to a mounted service (if any).
    ///
    /// This returns a reference to the first available service, useful for
    /// accessing shared components such as the DDS client for prefetch.
    pub fn get_service(&self) -> Option<&XEarthLayerService> {
        // Prefer consolidated service, then patches, then per-region services
        self.consolidated_service
            .as_ref()
            .or(self.patches_service.as_ref())
            .or_else(|| self.services.values().next())
    }

    /// Get aggregated telemetry from all mounted services.
    ///
    /// This combines metrics from all active service instances into a single
    /// snapshot for display purposes.
    pub fn aggregated_telemetry(&self) -> TelemetrySnapshot {
        let mut total = TelemetrySnapshot {
            uptime: Duration::ZERO,
            fuse_tiles_served: 0,
            fuse_tiles_incomplete: 0,
            fuse_tiles_failed: 0,
            fuse_requests_active: 0,
            fuse_requests_waiting: 0,
            jobs_submitted: 0,
            fuse_jobs_submitted: 0,
            jobs_completed: 0,
            jobs_failed: 0,
            jobs_timed_out: 0,
            jobs_active: 0,
            jobs_coalesced: 0,
            chunks_downloaded: 0,
            chunks_failed: 0,
            chunks_retried: 0,
            bytes_downloaded: 0,
            downloads_active: 0,
            memory_cache_hits: 0,
            memory_cache_misses: 0,
            memory_cache_hit_rate: 0.0,
            fuse_memory_cache_hits: 0,
            fuse_memory_cache_misses: 0,
            fuse_memory_cache_hit_rate: 0.0,
            memory_cache_size_bytes: 0,
            dds_disk_cache_hits: 0,
            dds_disk_cache_misses: 0,
            dds_disk_cache_hit_rate: 0.0,
            fuse_dds_disk_cache_hits: 0,
            fuse_dds_disk_cache_misses: 0,
            fuse_dds_disk_cache_hit_rate: 0.0,
            dds_disk_cache_size_bytes: 0,
            dds_disk_bytes_read: 0,
            chunk_disk_cache_hits: 0,
            chunk_disk_cache_misses: 0,
            chunk_disk_cache_hit_rate: 0.0,
            chunk_disk_cache_size_bytes: 0,
            chunk_disk_bytes_written: 0,
            dds_disk_bytes_written: 0,
            chunk_disk_bytes_read: 0,
            encodes_completed: 0,
            encodes_active: 0,
            bytes_encoded: 0,
            jobs_per_second: 0.0,
            fuse_jobs_per_second: 0.0,
            chunks_per_second: 0.0,
            bytes_per_second: 0.0,
            peak_bytes_per_second: 0.0,
            total_download_time_ms: 0,
            total_assembly_time_ms: 0,
            total_encode_time_ms: 0,
            fuse_recent: RecentFuseDemand::default(),
            fuse_session_timeouts: 0,
            demand_in_flight: 0,
            prefetch_paused: false,
            prefetch_lane_load: 0.0,
            prefetch_lane_running: 0,
            prefetch_lane_queued: 0,
        };

        // Collect all services: per-region + patches + consolidated
        let all_services: Vec<&XEarthLayerService> = self
            .services
            .values()
            .chain(self.patches_service.as_ref())
            .chain(self.consolidated_service.as_ref())
            .collect();

        for service in all_services {
            let snapshot = service.telemetry_snapshot();

            // Use the longest uptime (first service started)
            if snapshot.uptime > total.uptime {
                total.uptime = snapshot.uptime;
            }

            // Sum all counters
            total.fuse_tiles_served += snapshot.fuse_tiles_served;
            total.fuse_tiles_incomplete += snapshot.fuse_tiles_incomplete;
            total.fuse_tiles_failed += snapshot.fuse_tiles_failed;
            total.fuse_requests_active += snapshot.fuse_requests_active;
            total.fuse_requests_waiting += snapshot.fuse_requests_waiting;
            total.jobs_submitted += snapshot.jobs_submitted;
            total.fuse_jobs_submitted += snapshot.fuse_jobs_submitted;
            total.jobs_completed += snapshot.jobs_completed;
            total.jobs_failed += snapshot.jobs_failed;
            total.jobs_timed_out += snapshot.jobs_timed_out;
            total.jobs_active += snapshot.jobs_active;
            total.jobs_coalesced += snapshot.jobs_coalesced;
            total.chunks_downloaded += snapshot.chunks_downloaded;
            total.chunks_failed += snapshot.chunks_failed;
            total.chunks_retried += snapshot.chunks_retried;
            total.bytes_downloaded += snapshot.bytes_downloaded;
            total.downloads_active += snapshot.downloads_active;
            total.memory_cache_hits += snapshot.memory_cache_hits;
            total.memory_cache_misses += snapshot.memory_cache_misses;
            total.fuse_memory_cache_hits += snapshot.fuse_memory_cache_hits;
            total.fuse_memory_cache_misses += snapshot.fuse_memory_cache_misses;
            // Use max() for cache sizes since all services share the same cache
            // (summing would incorrectly report N times the actual size)
            total.memory_cache_size_bytes = total
                .memory_cache_size_bytes
                .max(snapshot.memory_cache_size_bytes);
            total.dds_disk_cache_hits += snapshot.dds_disk_cache_hits;
            total.dds_disk_cache_misses += snapshot.dds_disk_cache_misses;
            total.fuse_dds_disk_cache_hits += snapshot.fuse_dds_disk_cache_hits;
            total.fuse_dds_disk_cache_misses += snapshot.fuse_dds_disk_cache_misses;
            total.chunk_disk_cache_hits += snapshot.chunk_disk_cache_hits;
            total.chunk_disk_cache_misses += snapshot.chunk_disk_cache_misses;
            // Disk caches are also shared across services, so use max()
            total.dds_disk_cache_size_bytes = total
                .dds_disk_cache_size_bytes
                .max(snapshot.dds_disk_cache_size_bytes);
            total.chunk_disk_cache_size_bytes = total
                .chunk_disk_cache_size_bytes
                .max(snapshot.chunk_disk_cache_size_bytes);
            total.chunk_disk_bytes_written = total
                .chunk_disk_bytes_written
                .max(snapshot.chunk_disk_bytes_written);
            total.dds_disk_bytes_written = total
                .dds_disk_bytes_written
                .max(snapshot.dds_disk_bytes_written);
            total.dds_disk_bytes_read = total.dds_disk_bytes_read.max(snapshot.dds_disk_bytes_read);
            total.chunk_disk_bytes_read = total
                .chunk_disk_bytes_read
                .max(snapshot.chunk_disk_bytes_read);
            total.encodes_completed += snapshot.encodes_completed;
            total.encodes_active += snapshot.encodes_active;
            total.bytes_encoded += snapshot.bytes_encoded;
            total.total_download_time_ms += snapshot.total_download_time_ms;
            total.total_assembly_time_ms += snapshot.total_assembly_time_ms;
            total.total_encode_time_ms += snapshot.total_encode_time_ms;

            // Lane gauges: each service runs its own lanes, and only the
            // consolidated service has real values. Latency is not summable,
            // so take the first sample present rather than a blend.
            if total.fuse_recent == RecentFuseDemand::default() {
                total.fuse_recent = snapshot.fuse_recent;
            }
            total.fuse_session_timeouts += snapshot.fuse_session_timeouts;
            total.demand_in_flight += snapshot.demand_in_flight;
            total.prefetch_paused |= snapshot.prefetch_paused;
            total.prefetch_lane_load = total.prefetch_lane_load.max(snapshot.prefetch_lane_load);
            total.prefetch_lane_running += snapshot.prefetch_lane_running;
            total.prefetch_lane_queued += snapshot.prefetch_lane_queued;

            // Use the highest peak from any service
            if snapshot.peak_bytes_per_second > total.peak_bytes_per_second {
                total.peak_bytes_per_second = snapshot.peak_bytes_per_second;
            }
        }

        // Recalculate rates based on aggregated data
        let uptime_secs = total.uptime.as_secs_f64().max(0.001);
        total.jobs_per_second = total.jobs_completed as f64 / uptime_secs;
        total.fuse_jobs_per_second = total.fuse_jobs_submitted as f64 / uptime_secs;
        total.chunks_per_second = total.chunks_downloaded as f64 / uptime_secs;
        total.bytes_per_second = total.bytes_downloaded as f64 / uptime_secs;

        // Recalculate cache hit rates
        let memory_total = total.memory_cache_hits + total.memory_cache_misses;
        total.memory_cache_hit_rate = if memory_total > 0 {
            total.memory_cache_hits as f64 / memory_total as f64
        } else {
            0.0
        };

        let fuse_memory_total = total.fuse_memory_cache_hits + total.fuse_memory_cache_misses;
        total.fuse_memory_cache_hit_rate = if fuse_memory_total > 0 {
            total.fuse_memory_cache_hits as f64 / fuse_memory_total as f64
        } else {
            0.0
        };

        let fuse_dds_disk_total = total.fuse_dds_disk_cache_hits + total.fuse_dds_disk_cache_misses;
        total.fuse_dds_disk_cache_hit_rate = if fuse_dds_disk_total > 0 {
            total.fuse_dds_disk_cache_hits as f64 / fuse_dds_disk_total as f64
        } else {
            0.0
        };

        let dds_disk_total = total.dds_disk_cache_hits + total.dds_disk_cache_misses;
        total.dds_disk_cache_hit_rate = if dds_disk_total > 0 {
            total.dds_disk_cache_hits as f64 / dds_disk_total as f64
        } else {
            0.0
        };

        let chunk_disk_total = total.chunk_disk_cache_hits + total.chunk_disk_cache_misses;
        total.chunk_disk_cache_hit_rate = if chunk_disk_total > 0 {
            total.chunk_disk_cache_hits as f64 / chunk_disk_total as f64
        } else {
            0.0
        };

        total
    }
}

impl Default for MountManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Unmounts everything still mounted.
///
/// This is how a panic on the main thread during `run` removes the mount: it
/// unwinds through `run`, which drops the orchestrator owning this manager.
/// The panic hook leaves mounts alone, because it cannot tell a panic that
/// will be caught from one that ends the process (#418, `crate::panic`).
impl Drop for MountManager {
    fn drop(&mut self) {
        self.unmount_all();
    }
}

/// Builder for creating services for each package.
///
/// This helper creates properly configured service instances for mounting.
/// Uses [`XEarthLayerService::start()`] to create services with integrated
/// cache and metrics.
pub struct ServiceBuilder {
    service_config: ServiceConfig,
    provider_config: crate::provider::ProviderConfig,
    /// Shared tile request callback for FUSE-based position inference.
    /// When set, all services forward tile requests to this callback.
    tile_request_callback: Option<TileRequestCallback>,
}

impl ServiceBuilder {
    /// Create a new service builder.
    pub fn new(
        service_config: ServiceConfig,
        provider_config: crate::provider::ProviderConfig,
    ) -> Self {
        Self {
            service_config,
            provider_config,
            tile_request_callback: None,
        }
    }

    /// The service configuration every built service starts from.
    pub fn service_config(&self) -> &ServiceConfig {
        &self.service_config
    }

    /// Set the tile request callback for FUSE-based position inference.
    ///
    /// When set, all services built by this builder will forward tile requests
    /// to this callback. This enables the `FuseRequestAnalyzer` to track tile
    /// loading patterns for position inference when telemetry is unavailable.
    ///
    /// # Arguments
    ///
    /// * `callback` - The callback to invoke for each tile request
    pub fn with_tile_request_callback(mut self, callback: TileRequestCallback) -> Self {
        self.tile_request_callback = Some(callback);
        self
    }

    /// Build a service using `XEarthLayerService::start()`.
    ///
    /// Creates a service with integrated metrics and cache, ensuring
    /// MetricsSystem, CacheLayer, and GC daemon are properly wired.
    ///
    /// # Errors
    ///
    /// Returns an error if any component fails to initialize.
    pub async fn build_service_async(&self) -> Result<XEarthLayerService, ServiceError> {
        let mut service =
            XEarthLayerService::start(self.service_config.clone(), self.provider_config.clone())
                .await?;

        // Wire tile request callback for FUSE-based position inference
        if let Some(ref callback) = self.tile_request_callback {
            service.set_tile_request_callback(callback.clone());
        }

        tracing::info!(
            "Built service with integrated cache and metrics (XEarthLayerService::start)"
        );
        Ok(service)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mount_manager_new() {
        let manager = MountManager::new();
        assert_eq!(manager.mount_count(), 0);
        assert!(!manager.has_mounts());
    }

    #[test]
    fn test_night_lighting_off_by_default_and_settable() {
        let mut manager = MountManager::new();
        assert!(!manager.night_enabled);
        manager.set_night_lighting(true);
        assert!(manager.night_enabled);
    }

    #[test]
    fn night_lighting_reports_off_when_disabled() {
        let manager = MountManager::new();
        assert_eq!(manager.night_lighting(), crate::night::NightLighting::Off);
    }

    #[test]
    fn night_lighting_reports_lit_once_the_installation_is_found() {
        let install = tempfile::tempdir().unwrap();
        let scenery = install.path().join("Custom Scenery");
        let mut manager = MountManager::with_scenery_path(&scenery);
        manager.set_night_lighting(true);

        // The install has no `scenery_packs.ini`: building the source must not
        // read the install (the pack index is built on the first hint).
        let source = manager.resolve_night_lit_source(
            &OrthoUnionIndex::default(),
            None,
            Some(crate::night::LitMemoryBudget::FLOOR),
            std::path::Path::new("/nonexistent/zzXEL_ortho"),
            None,
        );

        let source = source.expect("a lit source");
        assert!(
            source.wants_dsf_hints(),
            "roads are attached, so the filesystem should send DSF hints"
        );
        assert_eq!(manager.night_lighting(), crate::night::NightLighting::Lit);
    }

    #[test]
    fn unmounting_tells_the_lit_source_to_stop_its_background_work() {
        #[derive(Default)]
        struct Counting(std::sync::atomic::AtomicUsize);
        impl crate::night::LitTextureSource for Counting {
            fn size<'a>(
                &'a self,
                _: &'a crate::fuse::DdsFilename,
            ) -> futures::future::BoxFuture<'a, u64> {
                Box::pin(async { 0 })
            }
            fn read<'a>(
                &'a self,
                _: &'a crate::fuse::DdsFilename,
                _: u64,
                _: u32,
            ) -> futures::future::BoxFuture<'a, bytes::Bytes> {
                Box::pin(async { bytes::Bytes::new() })
            }
            fn shutdown(&self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let source = Arc::new(Counting::default());
        let mut manager = MountManager::new();
        manager.lit_source = Some(source.clone());
        manager.unmount_all();
        manager.unmount_all();
        assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn night_lighting_reports_dark_when_the_installation_is_missing() {
        let mut manager = MountManager::with_scenery_path(std::path::Path::new(
            "/nonexistent/xel-test/X-Plane 12/Custom Scenery",
        ));
        manager.set_night_lighting(true);

        let source = manager.resolve_night_lit_source(
            &OrthoUnionIndex::default(),
            None,
            None,
            std::path::Path::new("/nonexistent/zzXEL_ortho"),
            None,
        );

        assert!(source.is_none());
        assert_eq!(manager.night_lighting(), crate::night::NightLighting::Dark);
    }

    #[test]
    fn test_night_brightness_defaults_to_one_and_is_settable() {
        let mut manager = MountManager::new();
        assert_eq!(manager.night_brightness, 1.0);
        manager.set_night_brightness(1.25);
        assert_eq!(manager.night_brightness, 1.25);
    }

    #[test]
    fn test_mount_manager_default() {
        let manager = MountManager::default();
        assert_eq!(manager.mount_count(), 0);
    }

    #[test]
    fn test_list_mounts_empty() {
        let manager = MountManager::new();
        assert!(manager.list_mounts().is_empty());
    }

    #[test]
    fn test_is_mounted_empty() {
        let manager = MountManager::new();
        assert!(!manager.is_mounted("na"));
    }

    #[test]
    fn dropping_the_manager_signals_its_session_to_unmount() {
        // #418: a panic on the main thread unwinds through the manager's
        // drop, which is what ends the mount. The handle has no task, so
        // the drop only signals; no unmount command runs.
        let (unmount_tx, mut unmount_rx) = tokio::sync::oneshot::channel::<()>();
        let mut manager = MountManager::new();
        manager.consolidated_session = Some(SpawnedMountHandle::signal_only(
            unmount_tx,
            PathBuf::from("/xearthlayer-test/never-mounted"),
        ));

        drop(manager);

        assert!(unmount_rx.try_recv().is_ok());
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    fn a_panic_unwinding_through_the_manager_signals_its_ortho_session_to_unmount() {
        // #418: the panic hook never unmounts, so a panic on the main thread
        // during `run` relies on the unwind reaching the session. This holds
        // through `unmount_all` in `Drop`, and through the field drop of
        // `consolidated_session` alone, which is also declared before the
        // service that owns the runtime; the order against a real service is
        // not checked here. A stand-in for the FUSE task records whether it
        // was told to unmount; the mountpoint is a temporary folder that is
        // not in the mount table, so no unmount command runs.
        use std::sync::atomic::{AtomicBool, Ordering};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let mountpoint = folder.path().join(ORTHO_MOUNT_FOLDER);
        let told_to_unmount = Arc::new(AtomicBool::new(false));

        let (unmount_tx, unmount_rx) = tokio::sync::oneshot::channel::<()>();
        let recorded = Arc::clone(&told_to_unmount);
        let fuse_task = runtime.spawn(async move {
            // Ok only when the handle sent the signal, not when it was
            // dropped unsent.
            recorded.store(unmount_rx.await.is_ok(), Ordering::SeqCst);
            Ok(())
        });
        let session = SpawnedMountHandle::new(fuse_task, unmount_tx, mountpoint.clone());

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut manager = MountManager::new();
            manager.consolidated_session = Some(session);
            manager.consolidated_mount = Some(ActiveMount {
                region: "consolidated".to_string(),
                package_type: PackageType::Ortho,
                mountpoint,
            });
            panic!("main thread panic during run");
        }));

        assert!(unwound.is_err());
        assert!(
            told_to_unmount.load(Ordering::SeqCst),
            "dropping the manager while unwinding must unmount its session"
        );
    }

    // Note: Integration tests requiring actual FUSE mounts are in integration tests
}
