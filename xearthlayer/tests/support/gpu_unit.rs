//! A real GPU unit for the hardware tests (#475), started as the service
//! starts one (`service::builder`'s `scheduled_components` and
//! `start_units`): the production processor on the opened device with its
//! two upload slots (#486), [`start_gpu_unit`] (the worker thread, a channel
//! per lane holding one request per slot, the unit's load), the start trial
//! that keeps the faster BC1 kernel (#484), and the unit registry with its
//! scheduler over the one unit (`ComputeUnits`). So what a suite measures
//! is the path that ships.
//!
//! Two things a suite chooses that a session does not:
//!
//! - the tile size. A unit's slots take tiles of one size, 4096 in the
//!   service; a suite about small tiles starts a unit of that size.
//! - the kernel. `None` runs the start trial, as the service does; a suite
//!   that compares kernels names one, and that unit runs it with no trial.
//!
//! The scheduler forces every tile to the GPU, as `texture.compressor =
//! gpu` does: `auto` would send a tile to the CPU whenever that is sooner,
//! and the suites measure the GPU. The per-minute `GPU encode sample` log
//! is not started, so a suite that takes the channels' samples loses none.
//!
//! Included beside `gpu_adapter.rs`, which it names as its sibling, by the
//! suites that start a unit and by the crate's own ignored GPU tests.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use xearthlayer::dds::calibration::{StartTrial, TrialTile};
use xearthlayer::dds::compute::RouteMode;
use xearthlayer::dds::gpu_channel::{start_gpu_unit, GpuWorkerHandle, UnitSpec, WgpuTileProcessor};
use xearthlayer::dds::gpu_health::SharedGpuHealth;
use xearthlayer::dds::units::ComputeUnits;
use xearthlayer::dds::Bc1Kernel;

use super::gpu_adapter::SuiteGpu;

/// How long a unit is waited for before its first tile: its start trial
/// (two kernels, six tiles each) and the shaders' compilation. A guard
/// against a hang, far from any expected time.
const READY_WITHIN: Duration = Duration::from_secs(120);

/// How long a unit that did not become ready is given to stop.
const STOP_WITHIN: Duration = Duration::from_secs(10);

/// Starts a unit on `gpu` for `tile` x `tile` tiles, on the `device` and
/// `queue` opened on it with `health` ([`SuiteGpu::open`]), and waits until
/// it is ready for its first tile. Returns the registry that holds the
/// unit (`gpus()[0]`: its adapter, health, load and each lane's channel)
/// with its scheduler, and the worker's handle, which the caller stops.
///
/// # Errors
///
/// The OS refused a thread, the start trial failed the GPU, or the unit was
/// not ready within [`READY_WITHIN`]; the worker is stopped first.
pub fn start_unit(
    gpu: &SuiteGpu,
    device: wgpu::Device,
    queue: wgpu::Queue,
    health: SharedGpuHealth,
    tile: u32,
    kernel: Option<Bc1Kernel>,
) -> Result<(Arc<ComputeUnits>, GpuWorkerHandle), String> {
    let adapters = gpu.inventory.adapters();
    let processor = WgpuTileProcessor::new(device, queue, kernel.unwrap_or_default())
        .with_upload_slots(tile, health.clone());
    let mut spec = UnitSpec::new(0, adapters[gpu.index].clone());
    if kernel.is_none() {
        spec = spec.with_trial(StartTrial::new(TrialTile::new(tile)));
    }
    let (unit, mut worker) =
        start_gpu_unit(processor, spec, CancellationToken::new(), health.clone())
            .map_err(|e| format!("GPU worker thread: {e}"))?;
    let give_up = Instant::now() + READY_WITHIN;
    while !unit.load.is_ready() {
        let refused = match health.failure() {
            Some(reason) => Some(format!("the GPU failed before its first tile: {reason}")),
            None if Instant::now() >= give_up => Some(format!(
                "the GPU unit was not ready within {} s",
                READY_WITHIN.as_secs()
            )),
            None => None,
        };
        if let Some(refused) = refused {
            let _ = worker.stop_blocking(STOP_WITHIN);
            return Err(refused);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let units = ComputeUnits::with_adapters(RouteMode::Forced, vec![unit], adapters);
    Ok((Arc::new(units), worker))
}
