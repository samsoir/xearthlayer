//! Service builder for constructing XEarthLayerService with smaller, focused units.
//!
//! This module extracts the complex initialization logic from the facade into
//! discrete, testable builder functions.

use super::config::ServiceConfig;
use super::error::ServiceError;
use crate::dds::DdsEncoder;
use crate::provider::{
    AsyncProviderFactory, AsyncProviderType, MultiplexedClient, ProtocolReader, ProviderConfig,
};
use std::sync::Arc;

/// Result of async-only provider initialization.
///
/// This struct is returned by `create_async_provider()` which only creates
/// the async provider without the legacy sync provider. This is used by
/// `XEarthLayerService::start()` where the sync provider is dead code.
pub struct AsyncProviderComponents {
    /// Async provider for the modern pipeline
    pub async_provider: Arc<AsyncProviderType>,
    /// Provider name for cache directories
    pub name: String,
    /// Maximum zoom level supported
    pub max_zoom: u8,
    /// Which protocol the imagery client's hosts speak, for the dashboard.
    pub imagery_protocol: ProtocolReader,
}

/// Create only the async provider from configuration.
///
/// This version is safe to call from within an async context and doesn't
/// create the sync provider (which would create its own internal Tokio runtime
/// via reqwest::blocking::Client).
///
/// Use this for `XEarthLayerService::start()` where the legacy sync pipeline
/// is not needed.
pub async fn create_async_provider(
    config: &ProviderConfig,
    network_level: crate::config::NetworkLevel,
    requests_in_flight: usize,
) -> Result<AsyncProviderComponents, ServiceError> {
    // The imagery client: requests in flight follow network.connections
    // (#367), carried on HTTP/2 where the host allows it.
    let async_http_client = MultiplexedClient::for_imagery(network_level, requests_in_flight)
        .map_err(|e| ServiceError::HttpClientError(e.to_string()))?;

    let reader_client = async_http_client.clone();

    // Create async provider
    let async_factory = AsyncProviderFactory::new(async_http_client);
    let (async_provider, name, max_zoom) = async_factory
        .create(config)
        .await
        .map_err(ServiceError::ProviderError)?;

    let imagery_protocol = async_provider.protocol_reader(&reader_client);

    Ok(AsyncProviderComponents {
        async_provider: Arc::new(async_provider),
        name,
        max_zoom,
        imagery_protocol,
    })
}

/// One GPU unit the service started (#475), for display.
#[derive(Debug, Clone)]
pub struct GpuUnitInfo {
    pub adapter: crate::system::GpuAdapter,
    /// The encoder policy's warning when this GPU is the one X-Plane
    /// renders with (#203).
    pub warning: Option<String>,
    /// Read every tick by the dashboard (#420).
    pub health: crate::dds::gpu_health::SharedGpuHealth,
}

/// The texture encoder the service built: what it selected, for display.
#[derive(Debug, Clone)]
pub enum EncoderBackend {
    /// The pure-Rust encoder on the CPU.
    Software,
    /// The ISPC SIMD encoder on the CPU.
    Ispc,
    /// `gpu` or `auto` (#475): the compute scheduler over the CPU (ISPC)
    /// and the GPUs started this session.
    Scheduled {
        /// `Gpu` or `Auto`.
        mode: crate::system::CompressorKind,
        /// The GPUs started, in the plan's order (`gpu.devices`).
        gpus: Vec<GpuUnitInfo>,
        /// Why `auto` encodes on the CPU alone, when it does.
        note: Option<String>,
    },
}

/// Result of [`create_encoder`].
pub struct EncoderComponents {
    /// The demand lane's texture encoder (and the service's, for sizes).
    pub encoder: Arc<DdsEncoder>,
    /// The prefetch lane's texture encoder: the same scheduler, its own
    /// lane (#421, #475).
    pub prefetch_encoder: Arc<DdsEncoder>,
    /// What was built, for display.
    pub backend: EncoderBackend,
    /// One worker per GPU unit, in the plan's order; stop each at shutdown
    /// ([`GpuWorkerHandle::stop`](crate::dds::gpu_channel::GpuWorkerHandle::stop))
    /// so the GPUs' resources are released.
    pub gpu_workers: Vec<crate::dds::gpu_channel::GpuWorkerHandle>,
    /// The scheduler both lanes' encoders route through (#475).
    pub scheduler: Arc<crate::dds::compute::Scheduler>,
}

/// The prefetch lane's GPU channel capacity (#421): its CPU pool, as no
/// more of its encode tasks can run at once.
fn prefetch_gpu_capacity(config: &ServiceConfig) -> usize {
    crate::executor::LaneSizing::from_configured_share(config.prefetch_capacity_share())
        .prefetch
        .cpu
}

/// Both lanes' encoders on one scheduler (#475), `cpu` the CPU unit's
/// compressor: ISPC whenever a GPU may hand a tile back, so a failed GPU's
/// tiles are ISPC's bytes (#420).
pub(crate) fn lane_encoders(
    cpu: Arc<dyn crate::dds::ImageCompressor>,
    scheduler: &Arc<crate::dds::compute::Scheduler>,
    format: crate::dds::DdsFormat,
) -> (Arc<DdsEncoder>, Arc<DdsEncoder>) {
    use crate::dds::gpu_channel::GpuLane;
    let on = |lane| {
        Arc::new(
            DdsEncoder::new(format)
                .with_compressor(Arc::clone(&cpu))
                .with_scheduler(Arc::clone(scheduler), lane),
        )
    };
    (on(GpuLane::Demand), on(GpuLane::Prefetch))
}

/// Create texture encoder from configuration.
///
/// The backend is `texture.compressor`, parsed as a [`CompressorKind`]:
/// - `"ispc"` — SIMD-optimized via Intel ISPC (default)
/// - `"software"` — Pure-Rust fallback
/// - `"gpu"` — GPU compute via wgpu
///
/// The GPU path builds the units the `gpu-selection` preflight check
/// planned on the adapters `gpu-detect` found, both carried by `config`
/// (#475): nothing is enumerated or selected here.
pub fn create_encoder(config: &ServiceConfig) -> Result<EncoderComponents, ServiceError> {
    use crate::dds::{IspcCompressor, SoftwareCompressor};
    use crate::system::CompressorKind;

    // Before anything else, the GPU device in particular: an unsupported
    // format fails at startup rather than once per tile (#395).
    config
        .texture()
        .format()
        .ensure_supported()
        .map_err(|e| ServiceError::ConfigError(format!("Texture format: {e}")))?;

    let kind = CompressorKind::parse(config.texture().compressor()).ok_or_else(|| {
        ServiceError::ConfigError(format!(
            "Unknown texture compressor '{}'. Valid options: software, ispc, gpu",
            config.texture().compressor()
        ))
    })?;

    let format = config.texture().format();
    let cpu_only = |compressor: Arc<dyn crate::dds::ImageCompressor>, backend| {
        let scheduler = Arc::new(crate::dds::compute::Scheduler::cpu_only());
        let (encoder, prefetch_encoder) = lane_encoders(compressor, &scheduler, format);
        EncoderComponents {
            encoder,
            prefetch_encoder,
            backend,
            gpu_workers: Vec::new(),
            scheduler,
        }
    };

    match kind {
        CompressorKind::Gpu => scheduled_components(config, kind),
        CompressorKind::Software => Ok(cpu_only(
            Arc::new(SoftwareCompressor),
            EncoderBackend::Software,
        )),
        CompressorKind::Ispc => Ok(cpu_only(Arc::new(IspcCompressor), EncoderBackend::Ispc)),
    }
}

/// `gpu` (#475, #487): one unit per GPU the `gpu-selection` preflight check
/// planned, on the adapters `gpu-detect` found, each with its own device,
/// worker, channels, upload slots (#486) and start trial, under one
/// scheduler. Nothing is enumerated or selected here, and nothing of the
/// plan is logged again: the check reported its warnings and logged the
/// startup line.
fn scheduled_components(
    config: &ServiceConfig,
    kind: crate::system::CompressorKind,
) -> Result<EncoderComponents, ServiceError> {
    use crate::dds::calibration::TrialTile;
    use crate::dds::compute::Scheduler;
    use crate::dds::gpu_channel::WgpuTileProcessor;
    use crate::dds::{Bc1Kernel, IspcCompressor, TILE_PIXELS};
    use crate::system::GpuInventory;

    let missing = |value: &str, check: &str| {
        ServiceError::ConfigError(format!(
            "texture.compressor = {kind} needs {value}, which the {check} preflight check \
             contributes: it did not run"
        ))
    };
    let plan = config
        .gpu_plan()
        .ok_or_else(|| missing("the GPU plan", "gpu-selection"))?;
    // The detected adapters open the planned GPUs, and are needed only then.
    let inventory = match config.gpu_inventory() {
        Some(inventory) => inventory.clone(),
        None if plan.gpus.is_empty() => GpuInventory::default(),
        None => return Err(missing("the detected GPUs", "gpu-detect")),
    };
    let (mode, demand) = routing_of(kind);

    let started = start_units(
        plan,
        inventory.adapters(),
        demand,
        prefetch_gpu_capacity(config),
        Some(&TrialTile::new(TILE_PIXELS)),
        |planned, health| {
            let handle = inventory
                .handle(planned.index)
                .ok_or("no wgpu adapter to open: the inventory only describes it")?;
            let (device, queue) =
                crate::dds::create_gpu_device(handle, health).map_err(|e| e.to_string())?;
            Ok(WgpuTileProcessor::new(device, queue, Bc1Kernel::default())
                .with_upload_slots(TILE_PIXELS, health.clone()))
        },
    )?;

    let scheduler = Arc::new(Scheduler::new(mode, started.units));
    let (encoder, prefetch_encoder) = lane_encoders(
        Arc::new(IspcCompressor),
        &scheduler,
        config.texture().format(),
    );
    Ok(EncoderComponents {
        encoder,
        prefetch_encoder,
        backend: EncoderBackend::Scheduled {
            mode: kind,
            gpus: started.infos,
            note: plan.note.clone(),
        },
        gpu_workers: started.workers,
        scheduler,
    })
}

/// How a compressor's units are scheduled (#475): `gpu` forces every tile
/// to a GPU and its demand channel waits, as before #502; `auto` routes
/// each tile before its send, which never waits.
fn routing_of(
    kind: crate::system::CompressorKind,
) -> (
    crate::dds::compute::RouteMode,
    crate::dds::gpu_channel::DemandChannel,
) {
    use crate::dds::compute::RouteMode;
    use crate::dds::gpu_channel::DemandChannel;
    match kind {
        crate::system::CompressorKind::Gpu => (RouteMode::Forced, DemandChannel::FORCED),
        _ => (RouteMode::Auto, DemandChannel::SCHEDULED),
    }
}

/// How long a GPU worker is waited for after it is stopped, at shutdown and
/// when a startup is refused: it finishes the tiles it has begun first (two
/// at most, #425), each bounded by its deadline from when it was taken, and
/// the second is taken while the first is on the GPU, so both end within
/// about one deadline.
pub(super) const GPU_WORKER_STOP: std::time::Duration = std::time::Duration::from_secs(5);

/// Stops `worker`, the worker of the GPU `adapter`, waits up to
/// [`GPU_WORKER_STOP`] for it and logs how it ended, naming the GPU. A
/// worker that has not ended by then is left to the process exit.
pub(super) fn stop_gpu_worker(
    adapter: &crate::system::GpuAdapter,
    worker: &mut crate::dds::gpu_channel::GpuWorkerHandle,
) {
    match worker.stop_blocking(GPU_WORKER_STOP) {
        Some(Ok(())) => {
            tracing::info!(device = %adapter, "GPU pipeline worker shut down cleanly")
        }
        Some(Err(_)) => tracing::warn!(device = %adapter, "GPU pipeline worker thread panicked"),
        None => tracing::warn!(
            device = %adapter,
            "GPU pipeline worker did not stop within {}s",
            GPU_WORKER_STOP.as_secs()
        ),
    }
}

/// The GPU units [`start_units`] started, in the plan's order.
#[derive(Default)]
struct StartedUnits {
    units: Vec<crate::dds::compute::GpuUnit>,
    workers: Vec<crate::dds::gpu_channel::GpuWorkerHandle>,
    infos: Vec<GpuUnitInfo>,
}

/// Starts one unit per GPU of `plan` (#475), each at its place among the
/// units started, on the processor `open` makes for it with the unit's own
/// health, with `trial`'s start trial when given. A GPU that cannot be
/// started stops the startup with an error naming it and why; the units
/// already started are stopped and their workers joined first
/// ([`stop_gpu_worker`]).
fn start_units<P: crate::dds::gpu_channel::PipelinedProcessor + 'static>(
    plan: &crate::system::UnitPlan,
    adapters: &[crate::system::GpuAdapter],
    demand: crate::dds::gpu_channel::DemandChannel,
    prefetch_capacity: usize,
    trial: Option<&crate::dds::calibration::TrialTile>,
    mut open: impl FnMut(
        &crate::system::PlannedGpu,
        &crate::dds::gpu_health::SharedGpuHealth,
    ) -> Result<P, String>,
) -> Result<StartedUnits, ServiceError> {
    use crate::dds::calibration::StartTrial;
    use crate::dds::gpu_channel::{start_gpu_unit, GpuLane, UnitSpec};
    use crate::dds::gpu_health::SharedGpuHealth;

    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut started = StartedUnits::default();
    // A GPU that cannot be started: the units started so far are stopped
    // and their workers joined before the error is returned, so none is
    // still in its trial or dropping its device while the process exits.
    let refuse = |started: StartedUnits, error: ServiceError| {
        shutdown.cancel();
        for (info, mut worker) in started.infos.iter().zip(started.workers) {
            stop_gpu_worker(&info.adapter, &mut worker);
        }
        error
    };
    for planned in &plan.gpus {
        let Some(adapter) = adapters.get(planned.index).cloned() else {
            let error = ServiceError::ConfigError(format!(
                "the GPU plan names adapter {}, which the detected GPUs do not hold",
                planned.index
            ));
            return Err(refuse(started, error));
        };
        // Its place among the units started: the scheduler's index.
        let place = started.units.len();
        let health = SharedGpuHealth::new();
        let mut spec = UnitSpec::new(place, adapter.clone(), demand, prefetch_capacity);
        if let Some(tile) = trial {
            spec = spec.with_trial(StartTrial::new(tile.clone()));
        }
        let opened = open(planned, &health).and_then(|processor| {
            start_gpu_unit(processor, spec, shutdown.clone(), health.clone())
                .map_err(|e| format!("GPU worker thread: {e}"))
        });
        let (unit, worker) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                let error = ServiceError::ConfigError(format!(
                    "GPU compressor: {adapter} could not be started: {error}"
                ));
                return Err(refuse(started, error));
            }
        };
        // Each lane's per-minute `GPU encode sample` line, ended with the
        // worker by the shutdown token (#419, #421).
        for lane in GpuLane::ALL {
            crate::dds::gpu_stats::start_sample_log(
                lane,
                Arc::downgrade(unit.channel(lane).stats()),
                health.clone(),
                shutdown.clone(),
            );
        }
        tracing::info!(
            unit = place + 1,
            adapter = %adapter,
            "GPU unit started; its start trial runs before its first tile"
        );
        started.units.push(unit);
        started.workers.push(worker);
        started.infos.push(GpuUnitInfo {
            adapter,
            warning: planned.warning.clone(),
            health,
        });
    }
    Ok(started)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TextureConfig;
    use crate::dds::DdsFormat;

    /// A PC with an integrated and a discrete GPU, described only (no
    /// adapter can be opened), and `kind`'s plan on it with `gpu.devices`
    /// set to `devices`: what the preflight checks contribute on such a
    /// host.
    fn described_gpus(
        kind: crate::system::CompressorKind,
        devices: &str,
    ) -> (crate::system::GpuInventory, crate::system::UnitPlan) {
        use crate::system::{plan_gpus, GpuAdapter, GpuInventory, GpuKind, HardwareProfile};
        let gpu = |name: &str, gpu_kind| GpuAdapter {
            name: name.to_string(),
            kind: gpu_kind,
            backend: "vulkan".to_string(),
        };
        let hw = HardwareProfile::new(vec![
            gpu("AMD Radeon 780M", GpuKind::Integrated),
            gpu("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ]);
        let plan = plan_gpus(&hw, kind, "", devices, false).unwrap();
        (GpuInventory::described(hw), plan)
    }

    /// `compressor` on this host's GPUs, detected and planned as the
    /// `gpu-detect` and `gpu-selection` checks do with the default GPU
    /// settings; `None` when that plan is refused (no GPU for `gpu`).
    fn detected_config(compressor: &str) -> Option<ServiceConfig> {
        use crate::system::{plan_gpus, CompressorKind, GpuInventory};
        let kind = CompressorKind::parse(compressor)?;
        let inventory = GpuInventory::detect();
        let plan = plan_gpus(
            inventory.profile(),
            kind,
            "",
            "auto",
            cfg!(target_os = "macos"),
        )
        .ok()?;
        Some(
            ServiceConfig::builder()
                .texture(TextureConfig::default().with_compressor(compressor.to_string()))
                .gpu_inventory(Some(inventory))
                .gpu_plan(Some(plan))
                .build(),
        )
    }

    #[test]
    fn test_create_encoder_default_is_ispc() {
        let config = ServiceConfig::default();
        let components = create_encoder(&config).unwrap();
        assert_eq!(components.encoder.format(), DdsFormat::BC1);
        assert!(
            matches!(components.backend, EncoderBackend::Ispc) && components.gpu_workers.is_empty()
        );
    }

    #[test]
    fn test_create_encoder_software_compressor() {
        let config = ServiceConfig::builder()
            .texture(TextureConfig::default().with_compressor("software".to_string()))
            .build();
        let components = create_encoder(&config).unwrap();
        assert_eq!(components.encoder.format(), DdsFormat::BC1);
        assert!(matches!(components.backend, EncoderBackend::Software));
    }

    /// An unsupported format fails when the encoder is built, for every
    /// backend, and before the GPU path enumerates or opens a device: the
    /// error names the format whether or not this host has a GPU.
    #[tokio::test]
    async fn test_create_encoder_rejects_unsupported_format() {
        for compressor in ["software", "ispc", "gpu"] {
            let config = ServiceConfig::builder()
                .texture(TextureConfig::new(DdsFormat::BC3).with_compressor(compressor.to_string()))
                .build();
            match create_encoder(&config) {
                Err(ServiceError::ConfigError(msg)) => assert!(
                    msg.contains("BC3") && msg.contains("BC1"),
                    "{compressor}: the error names the format: {msg}"
                ),
                Err(other) => panic!("{compressor}: expected a config error, got {other:?}"),
                Ok(_) => panic!("{compressor}: an unsupported format must be refused"),
            }
        }
    }

    #[test]
    fn test_create_encoder_unknown_compressor_fails() {
        let config = ServiceConfig::builder()
            .texture(TextureConfig::default().with_compressor("invalid".to_string()))
            .build();
        assert!(create_encoder(&config).is_err());
    }

    #[tokio::test]
    #[ignore = "needs a GPU"]
    async fn test_create_encoder_gpu_compiles() {
        // This host's GPUs, as preflight detects and plans them. A host
        // with no GPU has no plan for `gpu`, and nothing to build.
        let Some(config) = detected_config("gpu") else {
            return;
        };
        let plan = config.gpu_plan().cloned().expect("planned");
        match create_encoder(&config) {
            Ok(components) => {
                let EncoderBackend::Scheduled { mode, gpus, note } = &components.backend else {
                    panic!("a GPU encoder reports the scheduled backend");
                };
                assert_eq!(*mode, crate::system::CompressorKind::Gpu);
                assert!(note.is_none());
                assert_eq!(gpus.len(), plan.gpus.len(), "one unit per planned GPU");
                assert_eq!(components.gpu_workers.len(), gpus.len());
                assert_eq!(components.scheduler.gpus().len(), gpus.len());
                assert_eq!(
                    components.scheduler.mode(),
                    crate::dds::compute::RouteMode::Forced
                );
                let debug = format!("{:?}", components.encoder);
                assert!(debug.contains(r#"cpu: "ispc""#), "{debug}");
                // Each unit is its planned GPU, with the plan's #203 warning.
                let inventory = config.gpu_inventory().expect("detected");
                for (gpu, planned) in gpus.iter().zip(&plan.gpus) {
                    assert!(!gpu.health.is_failed(), "a new GPU is healthy");
                    assert_eq!(gpu.adapter, inventory.adapters()[planned.index]);
                    assert_eq!(gpu.warning, planned.warning);
                }
                let mut workers = components.gpu_workers;
                for worker in &mut workers {
                    let _ = worker.stop(std::time::Duration::from_secs(30)).await;
                }
            }
            // A GPU the driver lists but cannot open.
            Err(e) => assert!(
                e.to_string().contains("GPU"),
                "error should mention GPU, got: {e}"
            ),
        }
    }

    /// GPU worker handle must complete when the encoder (channel sender) is dropped.
    /// This is the shutdown contract: store the handle, drop the encoder, await the handle.
    /// If the handle doesn't complete, the process hangs on exit.
    #[tokio::test]
    #[ignore] // Requires GPU hardware
    async fn test_gpu_worker_handle_completes_on_encoder_drop() {
        let Some(config) = detected_config("gpu") else {
            return; // No GPU available
        };
        let components = match create_encoder(&config) {
            Ok(c) => c,
            Err(_) => return, // No GPU available
        };
        let mut workers = components.gpu_workers;
        // Drop both lanes' encoders and the scheduler, which holds the
        // units' channels too: the channels close and the worker exits.
        drop(components.encoder);
        drop(components.prefetch_encoder);
        drop(components.scheduler);
        let mut worker_handle = workers.remove(0);

        // The worker must end. The bound is a guard against a hang, not a
        // measurement: dropping the device can take seconds on a discrete
        // GPU (5 s timed out once on a discrete NVIDIA GPU, #471).
        let ended = worker_handle
            .wait(std::time::Duration::from_secs(30))
            .await
            .expect("GPU worker should complete within 30s after channel close");
        assert!(ended.is_ok(), "GPU worker should not panic during shutdown");
    }

    /// Every compressor gives each lane its own encoder on one scheduler,
    /// so the CPU's tiles are counted by lane (#475); with `ispc` and
    /// `software` the scheduler has no GPU.
    #[test]
    fn each_lane_has_its_own_encoder_on_one_scheduler() {
        for compressor in ["software", "ispc"] {
            let config = ServiceConfig::builder()
                .texture(TextureConfig::default().with_compressor(compressor.to_string()))
                .build();
            let components = create_encoder(&config).unwrap();
            let (demand, demand_lane) = components.encoder.scheduled().expect("scheduled");
            let (prefetch, prefetch_lane) =
                components.prefetch_encoder.scheduled().expect("scheduled");
            assert!(Arc::ptr_eq(demand, prefetch) && Arc::ptr_eq(demand, &components.scheduler));
            assert_eq!(
                (demand_lane, prefetch_lane),
                (
                    crate::dds::gpu_channel::GpuLane::Demand,
                    crate::dds::gpu_channel::GpuLane::Prefetch
                ),
                "{compressor}"
            );
            assert!(components.scheduler.gpus().is_empty());
            assert!(components.gpu_workers.is_empty());
        }
    }

    /// `gpu` without the values preflight contributes is refused, naming
    /// the value and the check that owes it (#475): the builder never
    /// enumerates or selects in their place.
    #[test]
    fn gpu_without_the_preflight_values_is_refused_naming_them() {
        let gpu = || {
            ServiceConfig::builder()
                .texture(TextureConfig::default().with_compressor("gpu".to_string()))
        };
        let error = create_encoder(&gpu().build()).err().expect("no plan");
        assert!(error.to_string().contains("gpu-selection"), "{error}");
        let (_, plan) = described_gpus(crate::system::CompressorKind::Gpu, "auto");
        let error = create_encoder(&gpu().gpu_plan(Some(plan)).build())
            .err()
            .expect("no detected GPUs");
        assert!(error.to_string().contains("gpu-detect"), "{error}");
    }

    /// A planned GPU that cannot be started stops a `gpu` startup, naming
    /// it and why (#475). The inventory only describes its adapters, so
    /// opening one fails on any host. The plan's warnings (the `discrete`
    /// entry skipped, #203's warning on X-Plane's GPU, which `gpu` falls
    /// back on) were the `gpu-selection` check's to report: the builder
    /// logs none of them.
    #[test]
    fn gpu_stops_when_a_planned_gpu_cannot_be_started() {
        use crate::dds::gpu_health::tests::{capture, warnings};
        let (inventory, plan) = described_gpus(crate::system::CompressorKind::Gpu, "discrete");
        assert_eq!(
            plan.all_warnings().len(),
            2,
            "a plan with warnings to not log"
        );
        let config = ServiceConfig::builder()
            .texture(TextureConfig::default().with_compressor("gpu".to_string()))
            .gpu_inventory(Some(inventory))
            .gpu_plan(Some(plan))
            .build();
        let (result, events) = capture(|| create_encoder(&config));
        let error = result.err().expect("refused");
        assert!(
            error.to_string().contains("NVIDIA GeForce RTX 4070"),
            "{error}"
        );
        assert!(warnings(&events).is_empty(), "{events:?}");
    }

    /// `gpu` forces every tile to a GPU, whose demand channel waits as
    /// before #502 (#475): checked without a GPU.
    #[test]
    fn gpu_is_routed_forced_on_a_waiting_demand_channel() {
        assert_eq!(
            routing_of(crate::system::CompressorKind::Gpu),
            (
                crate::dds::compute::RouteMode::Forced,
                crate::dds::gpu_channel::DemandChannel::FORCED
            )
        );
    }

    /// A GPU that cannot be started stops the units already started, and
    /// their workers are joined before the error is returned (#475): no
    /// worker thread outlives a refused startup, still in its trial or
    /// dropping its device while the process exits. The first unit's
    /// processor is slow to drop, as a device can be, so a worker left
    /// detached has not dropped it when the error comes back.
    #[tokio::test]
    async fn a_gpu_that_cannot_start_stops_the_units_already_started() {
        use crate::dds::gpu_upload::test_slots::SlottedProcessor;
        use crate::system::PlannedGpu;
        use std::sync::atomic::Ordering;

        let (inventory, mut plan) = described_gpus(crate::system::CompressorKind::Gpu, "auto");
        plan.gpus = (0..2)
            .map(|index| PlannedGpu {
                index,
                warning: None,
            })
            .collect();
        let first = SlottedProcessor::new()
            .on_drop(|| std::thread::sleep(std::time::Duration::from_millis(300)));
        let dropped = first.dropped();
        let mut first = Some(first);
        let result = start_units(
            &plan,
            inventory.adapters(),
            crate::dds::gpu_channel::DemandChannel::FORCED,
            4,
            None,
            |planned, _health| match planned.index {
                0 => Ok(first.take().expect("opened once")),
                _ => Err("test: the device cannot be opened".to_string()),
            },
        );
        let error = result.err().expect("the second GPU stops the startup");
        let error = error.to_string();
        assert!(
            error.contains("NVIDIA GeForce RTX 4070")
                && error.contains("test: the device cannot be opened"),
            "{error}"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "the first unit's worker ended and was joined before the error"
        );
    }

    /// The prefetch lane's GPU channel holds its CPU pool's worth of
    /// requests (#421).
    #[test]
    fn the_prefetch_gpu_channel_is_sized_by_the_prefetch_cpu_pool() {
        let config = ServiceConfig::builder()
            .prefetch_capacity_share(0.2)
            .build();
        assert_eq!(
            prefetch_gpu_capacity(&config),
            crate::executor::LaneSizing::from_configured_share(0.2)
                .prefetch
                .cpu
        );
    }

    /// Non-GPU encoders should not return a worker handle.
    #[test]
    fn test_ispc_encoder_has_no_worker_handle() {
        let config = ServiceConfig::default(); // defaults to ispc
        let components = create_encoder(&config).unwrap();
        assert!(
            components.gpu_workers.is_empty(),
            "ISPC compressor should not have a GPU worker handle"
        );
        assert!(matches!(components.backend, EncoderBackend::Ispc));
    }
}
