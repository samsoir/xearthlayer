//! The GPU a hardware test runs on (#475): the host's adapters, detected
//! once as the `gpu-detect` preflight check detects them
//! ([`GpuInventory::detect`]), and the one a suite's selector names, planned
//! as the `gpu-selection` check plans `texture.compressor = gpu` with the
//! selector as `gpu.devices` and `gpu.xplane_device` left empty
//! ([`plan_gpus`]). So a test picks its adapter by a session's rules:
//!
//! - `integrated` or `discrete` is the first real GPU of that kind that is
//!   not the one X-Plane is assumed to render with, and that one, with the
//!   plan's warning, when the host has no other;
//! - a name or a `pci:` address is the adapter it names, a software
//!   rasteriser included: the only way to one;
//! - a selector no adapter matches is refused, and the test skips.
//!
//! Each suite reads its selector from its own environment variable
//! (`XEL_TEST_GPU_DEVICE`, `XEL_BENCH_GPUS`); nothing here reads the
//! environment.
//!
//! Shared by the hardware suites under `tests/`, each of which includes this
//! file with `#[path]`, and by the crate's own ignored GPU tests, for which
//! `dds/mod.rs` includes it under `cfg(test)`; hence the library is named
//! `xearthlayer` here, which `lib.rs` makes true inside the crate's tests
//! too. Every includer uses every item, so the file needs no `dead_code`
//! allowance: keep it to what all of them need.

use std::sync::OnceLock;

use xearthlayer::dds::gpu_health::SharedGpuHealth;
use xearthlayer::system::{plan_gpus, CompressorKind, GpuInventory};

/// The adapter a suite's selector names: its place in the inventory the
/// process detected.
pub struct SuiteGpu {
    /// The host's adapters, detected once for the process.
    pub inventory: &'static GpuInventory,
    /// The adapter's index in [`GpuInventory::adapters`].
    pub index: usize,
}

impl SuiteGpu {
    /// The adapter `selector` names, by the rules above. The plan's
    /// warnings and the adapter go to stderr, so a run's output says which
    /// GPU it measured.
    ///
    /// # Errors
    ///
    /// What the `gpu-selection` check refuses, in its words: no adapter, or
    /// none `selector` matches.
    pub fn select(selector: &str) -> Result<Self, String> {
        static INVENTORY: OnceLock<GpuInventory> = OnceLock::new();
        let inventory = INVENTORY.get_or_init(GpuInventory::detect);
        let plan = plan_gpus(
            inventory.profile(),
            CompressorKind::Gpu,
            "",
            selector,
            cfg!(target_os = "macos"),
        )?;
        for warning in plan.all_warnings() {
            eprintln!("GPU `{selector}`: {warning}");
        }
        let index = plan
            .gpus
            .first()
            .ok_or_else(|| format!("`{selector}` selects no GPU"))?
            .index;
        eprintln!("GPU `{selector}`: {}", inventory.adapters()[index]);
        Ok(Self { inventory, index })
    }

    /// A device and queue on the adapter, as the service opens a planned
    /// GPU (`create_gpu_device` on the inventory's handle): timestamp
    /// queries where the adapter has them, and its loss failing `health`.
    ///
    /// # Errors
    ///
    /// The driver lists the adapter and cannot open it.
    pub fn open(&self, health: &SharedGpuHealth) -> Result<(wgpu::Device, wgpu::Queue), String> {
        let handle = self
            .inventory
            .handle(self.index)
            .ok_or("the inventory only describes this adapter")?;
        xearthlayer::dds::create_gpu_device(handle, health).map_err(|e| e.to_string())
    }
}
