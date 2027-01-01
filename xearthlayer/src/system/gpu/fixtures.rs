//! Adapters the GPU modules' tests describe hosts with.

use super::{GpuAdapter, GpuDevices, GpuKind};

pub(super) fn adapter(name: &str, kind: GpuKind) -> GpuAdapter {
    GpuAdapter {
        name: name.to_string(),
        kind,
        backend: "vulkan".to_string(),
        pci_bus: String::new(),
    }
}

pub(super) fn list(entries: &[&str]) -> GpuDevices {
    GpuDevices::List(entries.iter().map(|e| e.to_string()).collect())
}

pub(super) fn igpu_and_dgpu() -> Vec<GpuAdapter> {
    vec![
        adapter("AMD Radeon 890M", GpuKind::Integrated),
        adapter("NVIDIA GeForce RTX 5070", GpuKind::Discrete),
    ]
}

pub(super) fn at(name: &str, kind: GpuKind, pci_bus: &str) -> GpuAdapter {
    GpuAdapter {
        pci_bus: pci_bus.to_string(),
        ..adapter(name, kind)
    }
}

/// Two RTX 4090s on their PCI addresses, and an integrated GPU.
pub(super) fn twin_4090s() -> Vec<GpuAdapter> {
    vec![
        at("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:01:00.0"),
        at("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:02:00.0"),
        at("AMD Radeon Graphics", GpuKind::Integrated, "0000:7c:00.0"),
    ]
}
