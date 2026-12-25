//! GPU adapter enumeration: the `gpu-detect` preflight check's [`GpuInventory`], read by the service, the setup wizard and the diagnostics report (#475).
//!
//! Wraps `wgpu::Instance::enumerate_adapters` so callers don't have to
//! depend on wgpu types directly. Also provides the inverse mapping, from
//! an adapter to the entry of `gpu.devices` that selects it
//! ([`GpuAdapter::config_value`]), so the wizard's selection reads back to
//! the GPUs chosen.
//!
//! # Cost
//!
//! Enumeration takes a noticeable amount of time on multi-adapter
//! systems (observed ~30s on a host with NVIDIA + AMD + GL fallback)
//! because each adapter opens its driver to query info. Callers should
//! treat this as blocking I/O and either do it on a worker thread or
//! show a progress indicator.

mod adapter;
mod environment;
#[cfg(test)]
mod fixtures;
mod inventory;
mod selector;
mod xplane;

pub use adapter::{pane_names, GpuAdapter, GpuKind, PANE_NAME_CHARS};
pub use environment::{disown_display, exclude_implicit_vulkan_layers};
pub use inventory::{enumerate_raw, find_adapter, GpuInventory, GpuSelection};
pub use selector::{
    check_gpu_selector, matching_adapters, parse_gpu_devices, GpuDevices, GpuSelectError,
    GPU_DEVICES_AUTO, PCI_SELECTOR_PREFIX,
};
pub use xplane::{resolve_gpus, xplane_gpu, GpuResolution, XplaneGpu};
