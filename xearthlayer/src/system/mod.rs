//! System hardware detection and recommendation utilities.
//!
//! This module provides platform-independent detection of system hardware
//! (CPU, memory, storage) and recommends optimal XEarthLayer configuration
//! based on the detected capabilities.
//!
//! # Example
//!
//! ```
//! use std::path::Path;
//! use xearthlayer::system::SystemInfo;
//!
//! let cache_path = Path::new("/home/user/.xearthlayer/cache");
//! let info = SystemInfo::detect(cache_path);
//!
//! println!("CPU cores: {}", info.cpu_cores);
//! println!("Memory: {}", info.memory_display());
//! println!("Storage: {}", info.storage_display());
//! println!("Recommended cache: {}", info.recommended_memory_cache_display());
//! ```
//!
//! # Design Notes
//!
//! This module is designed to be reusable across different frontends:
//! - CLI setup wizard (`xearthlayer setup`)
//! - GTK4 desktop application (future)
//! - Any other UI that needs hardware detection

pub mod encoder_policy;
pub mod filesystem;
pub mod gpu;
mod hardware;
pub mod macfuse;
mod mount_folder;
pub mod process;
mod recommendations;
mod storage_detect;
pub mod unmount;

pub use encoder_policy::{
    plan_gpus, CompressorKind, DefaultEncoderPolicy, EncoderDecision, EncoderPolicy,
    HardwareProfile, PlannedGpu, UnitPlan, XPLANE_GPU_HINT,
};
pub use filesystem::{fs_info, is_immutable_os, FilesystemInfo};
pub use gpu::{
    check_gpu_selector, disown_display, enumerate as enumerate_gpus,
    enumerate_raw as enumerate_gpus_raw, exclude_implicit_vulkan_layers, find_adapter as find_gpu,
    matching_adapters, pane_names, parse_gpu_devices, resolve_gpus, select_adapter, xplane_gpu,
    GpuAdapter, GpuDevices, GpuInventory, GpuKind, GpuResolution, GpuSelectError, GpuSelection,
    XplaneGpu, GPU_DEVICES_AUTO, PANE_NAME_CHARS, PCI_SELECTOR_PREFIX,
};
pub use hardware::{detect_cpu_cores, detect_total_memory, StorageType, SystemInfo};
pub use macfuse::{
    installed_macfuse_version, macfuse_version_in, MACFUSE_BUNDLE, MACFUSE_INFO_PLIST,
    MACFUSE_MFMOUNT,
};
pub use mount_folder::{
    external_volume_root, ignores_ownership, prepare_mount_folder, volume_ignores_ownership,
    MountFolder, MNT_IGNORE_OWNERSHIP,
};
pub use recommendations::{
    recommended_disk_cache, recommended_memory_cache, RecommendedSettings, MIN_DISK_CACHE_BYTES,
    MIN_MEMORY_CACHE_BYTES,
};
pub use unmount::{
    is_path_mounted, is_stale_fuse_mount, macfuse_mount_in, macfuse_mounts_in, macos_mount_table,
    recover_stale_fuse_mount, unmount_fuse, wait_for_macfuse_mount, MacfuseMount,
};
