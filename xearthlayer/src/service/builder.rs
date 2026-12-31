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
    /// One worker per GPU unit, in the plan's order, each with its GPU;
    /// stop each at shutdown ([`GpuWorker::stop`]) so the GPUs' resources
    /// are released.
    pub gpu_workers: Vec<GpuWorker>,
    /// The session's compute units (#475): the GPU units started, and the
    /// scheduler both lanes' encoders route through.
    pub units: Arc<crate::dds::units::ComputeUnits>,
}

/// Both lanes' encoders on one scheduler, that of `units` (#475), `cpu` the
/// CPU unit's compressor: ISPC whenever a GPU may hand a tile back, so a
/// failed GPU's tiles are ISPC's bytes (#420).
pub(crate) fn lane_encoders(
    cpu: Arc<dyn crate::dds::ImageCompressor>,
    units: &Arc<crate::dds::units::ComputeUnits>,
    format: crate::dds::DdsFormat,
) -> (Arc<DdsEncoder>, Arc<DdsEncoder>) {
    use crate::dds::GpuLane;
    let on = |lane| {
        Arc::new(
            DdsEncoder::new(format)
                .with_compressor(Arc::clone(&cpu))
                .with_scheduler(Arc::clone(units), lane),
        )
    };
    (on(GpuLane::Demand), on(GpuLane::Prefetch))
}

/// Create texture encoder from configuration.
///
/// The backend is `texture.compressor`, a [`CompressorKind`]:
/// - `"ispc"`: SIMD-optimized via Intel ISPC (default)
/// - `"software"`: pure-Rust fallback
/// - `"gpu"`: every tile to a GPU, via wgpu
/// - `"auto"`: each tile to the CPU or a GPU, whichever finishes it first
///
/// The GPU paths build the units the `gpu-selection` preflight check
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

    let kind = config.texture().compressor();

    let format = config.texture().format();
    let cpu_only = |compressor: Arc<dyn crate::dds::ImageCompressor>, backend| {
        let units = Arc::new(crate::dds::units::ComputeUnits::cpu_only());
        let (encoder, prefetch_encoder) = lane_encoders(compressor, &units, format);
        EncoderComponents {
            encoder,
            prefetch_encoder,
            backend,
            gpu_workers: Vec::new(),
            units,
        }
    };

    match kind {
        CompressorKind::Gpu | CompressorKind::Auto => scheduled_components(config, kind),
        CompressorKind::Software => Ok(cpu_only(
            Arc::new(SoftwareCompressor),
            EncoderBackend::Software,
        )),
        CompressorKind::Ispc => Ok(cpu_only(Arc::new(IspcCompressor), EncoderBackend::Ispc)),
    }
}

/// `gpu` and `auto` (#475, #487): one unit per GPU the `gpu-selection`
/// preflight check planned, on the adapters `gpu-detect` found, each with
/// its own device, worker, channels, upload slots (#486) and start trial,
/// under one scheduler; with `auto` and a GPU, the CPU's own trial on a
/// thread of its own. Nothing is enumerated or selected here, and nothing
/// of the plan is logged again: the check reported its warnings and logged
/// the startup line. A GPU that cannot be started stops `gpu`; `auto`
/// leaves it out, warned, and carries on.
fn scheduled_components(
    config: &ServiceConfig,
    kind: crate::system::CompressorKind,
) -> Result<EncoderComponents, ServiceError> {
    use crate::dds::calibration::TrialTile;
    use crate::dds::gpu_channel::WgpuTileProcessor;
    use crate::dds::units::ComputeUnits;
    use crate::dds::{Bc1Kernel, IspcCompressor, TILE_PIXELS};

    let gpus = config.gpus().ok_or_else(|| {
        ServiceError::ConfigError(format!(
            "texture.compressor = {kind} needs the GPU plan, which the gpu-selection \
             preflight check contributes: it did not run"
        ))
    })?;
    // The plan's entries index the detected adapters, which open them.
    let (plan, inventory) = (gpus.plan(), gpus.inventory());
    let mode = routing_of(kind);
    let tile = TrialTile::new(TILE_PIXELS);

    let started = start_units(
        plan,
        inventory.adapters(),
        kind,
        Some(&tile),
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

    let note = cpu_alone_note(kind, plan, started.units.len());
    let units = Arc::new(ComputeUnits::with_adapters(
        mode,
        started.units,
        inventory.adapters(),
    ));
    start_cpu_trial_for_auto(units.scheduler(), tile);
    let (encoder, prefetch_encoder) =
        lane_encoders(Arc::new(IspcCompressor), &units, config.texture().format());
    Ok(EncoderComponents {
        encoder,
        prefetch_encoder,
        backend: EncoderBackend::Scheduled {
            mode: kind,
            gpus: started.infos,
            note,
        },
        gpu_workers: started.workers,
        units,
    })
}

/// How a compressor's units are scheduled (#475): `gpu` forces every tile
/// to a GPU; `auto` routes each tile before its send. Either way a tile
/// sent to a GPU waits for one of its upload slots, never for room in its
/// channel (#486).
fn routing_of(kind: crate::system::CompressorKind) -> crate::dds::compute::RouteMode {
    use crate::dds::compute::RouteMode;
    match kind {
        crate::system::CompressorKind::Gpu => RouteMode::Forced,
        // `ispc` and `software` have no GPU unit: the CPU alone, routed as
        // `auto` with nothing to route to.
        crate::system::CompressorKind::Auto
        | crate::system::CompressorKind::Ispc
        | crate::system::CompressorKind::Software => RouteMode::Auto,
    }
}

/// Why `kind` encodes on the CPU alone, when it does (#475, #487): the
/// plan's reason, or, under `auto`, every planned GPU left out (`started`
/// is how many units were started).
fn cpu_alone_note(
    kind: crate::system::CompressorKind,
    plan: &crate::system::UnitPlan,
    started: usize,
) -> Option<String> {
    plan.note.clone().or_else(|| {
        (kind == crate::system::CompressorKind::Auto && started == 0 && !plan.gpus.is_empty()).then(
            || {
                "texture.compressor = auto could start none of its GPUs: encoding on the CPU"
                    .to_string()
            },
        )
    })
}

/// Starts the CPU's trial ([`start_cpu_trial`]) when `scheduler` routes
/// tile by tile (`auto`) and has a GPU to route to; `gpu` and the CPU
/// alone never compare against `C`, so they start none. Whether it was
/// started.
fn start_cpu_trial_for_auto(
    scheduler: &Arc<crate::dds::compute::Scheduler>,
    tile: crate::dds::calibration::TrialTile,
) -> bool {
    let wanted = wants_cpu_trial(scheduler);
    if wanted {
        start_cpu_trial(scheduler, tile);
    }
    wanted
}

/// Whether `scheduler` wants the CPU's trial: it routes tile by tile
/// (`auto`) and has a GPU to route to.
fn wants_cpu_trial(scheduler: &crate::dds::compute::Scheduler) -> bool {
    scheduler.mode() == crate::dds::compute::RouteMode::Auto && !scheduler.gpus().is_empty()
}

/// Seeds the CPU's `C` with one ISPC thread's time for the trial tile
/// (#475), on a thread of its own so the mount never waits for it. Until
/// it is seeded a GPU takes a demand tile only when nothing is ahead of
/// it, and the CPU's own tiles give `C` its first figure.
fn start_cpu_trial(
    scheduler: &Arc<crate::dds::compute::Scheduler>,
    tile: crate::dds::calibration::TrialTile,
) {
    use crate::dds::calibration::{cpu_trial, TRIAL_RUNS};
    let scheduler = Arc::clone(scheduler);
    let started = std::thread::Builder::new()
        .name("xel-cpu-trial".to_string())
        .spawn(move || {
            let took = cpu_trial(tile.image(), TRIAL_RUNS);
            seed_cpu_figure(scheduler.cpu(), took);
        });
    if let Err(e) = started {
        tracing::warn!(
            error = %e,
            "CPU start trial not started: the CPU's figure comes from its first tiles"
        );
    }
}

/// The CPU trial's median `took` as `cpu`'s first `C`, logged; a zero is a
/// trial that timed nothing (every run failed), which seeds nothing and is
/// warned about instead.
fn seed_cpu_figure(cpu: &crate::dds::compute::CpuUnitLoad, took: std::time::Duration) {
    if took.is_zero() {
        tracing::warn!(
            "CPU start trial timed nothing: the CPU's figure comes from its first tiles"
        );
        return;
    }
    cpu.compress.seed(took);
    tracing::info!(
        median_ms = (took.as_secs_f64() * 1e5).round() / 100.0,
        "CPU start trial: one ISPC thread"
    );
}

/// How long a GPU worker is waited for after it is stopped, at shutdown and
/// when a startup is refused: it finishes the tiles it has begun first (two
/// at most, #425), each bounded by its deadline from when it was taken, and
/// the second is taken while the first is on the GPU, so both end within
/// about one deadline.
pub(super) const GPU_WORKER_STOP: std::time::Duration = std::time::Duration::from_secs(5);

/// A GPU unit's worker and the GPU it runs on, paired where the unit is
/// started ([`start_units`]), so a stop names each worker by its own GPU.
///
/// It has no `Drop`: a worker that is not stopped ([`stop`](Self::stop))
/// ends only when its channels close.
#[must_use = "a GPU worker that is not stopped ends only when its channels close"]
pub struct GpuWorker {
    adapter: crate::system::GpuAdapter,
    handle: crate::dds::gpu_channel::GpuWorkerHandle,
}

impl GpuWorker {
    /// Stops the worker, waits up to [`GPU_WORKER_STOP`] for it and logs
    /// how it ended, naming the GPU. A worker that has not ended by then is
    /// left to the process exit.
    pub(super) fn stop(mut self) {
        let adapter = &self.adapter;
        match self.handle.stop_blocking(GPU_WORKER_STOP) {
            Some(Ok(())) => {
                tracing::info!(device = %adapter, "GPU pipeline worker shut down cleanly")
            }
            Some(Err(_)) => {
                tracing::warn!(device = %adapter, "GPU pipeline worker thread panicked")
            }
            None => tracing::warn!(
                device = %adapter,
                "GPU pipeline worker did not stop within {}s",
                GPU_WORKER_STOP.as_secs()
            ),
        }
    }
}

/// The GPU units [`start_units`] started, in the plan's order.
#[derive(Default)]
struct StartedUnits {
    units: Vec<crate::dds::gpu_channel::GpuUnit>,
    workers: Vec<GpuWorker>,
    infos: Vec<GpuUnitInfo>,
}

/// One started GPU unit: what [`start_units`] keeps of it.
struct StartedUnit {
    unit: crate::dds::gpu_channel::GpuUnit,
    worker: GpuWorker,
    info: GpuUnitInfo,
}

/// Starts one unit per GPU of `plan` (#475), each at its place among the
/// units started, on the processor `open` makes for it with the unit's own
/// health, with `trial`'s start trial when given. A GPU that cannot be started stops `gpu` with
/// an error naming it and why, the units already started stopped and
/// their workers joined first ([`GpuWorker::stop`]); `auto` leaves it out
/// with a WARN naming it and the error, and starts the others
/// ([`start_each`]).
fn start_units<P: crate::dds::gpu_channel::PipelinedProcessor + 'static>(
    plan: &crate::system::UnitPlan,
    adapters: &[crate::system::GpuAdapter],
    kind: crate::system::CompressorKind,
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
    // The units started so far: the next one's place, its number in the
    // registry and in the scheduler.
    let mut place = 0;
    let start = |planned: &crate::system::PlannedGpu, adapter: &crate::system::GpuAdapter| {
        let health = SharedGpuHealth::new();
        let mut spec = UnitSpec::new(adapter.clone());
        if let Some(tile) = trial {
            spec = spec.with_trial(StartTrial::new(tile.clone()));
        }
        let (unit, worker) = open(planned, &health).and_then(|processor| {
            start_gpu_unit(processor, spec, shutdown.clone(), health.clone())
                .map_err(|e| format!("GPU worker thread: {e}"))
        })?;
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
        place += 1;
        Ok(StartedUnit {
            unit,
            worker: GpuWorker {
                adapter: adapter.clone(),
                handle: worker,
            },
            info: GpuUnitInfo {
                adapter: adapter.clone(),
                warning: planned.warning.clone(),
                health,
            },
        })
    };
    // A GPU that cannot be started: the units started so far are stopped
    // and their workers joined before the error is returned, so none is
    // still in its trial or dropping its device while the process exits.
    let stop_started = |started: Vec<StartedUnit>| {
        shutdown.cancel();
        let (units, workers): (Vec<_>, Vec<_>) = started
            .into_iter()
            .map(|started| (started.unit, started.worker))
            .unzip();
        for worker in workers {
            worker.stop();
        }
        drop(units);
    };
    let started = start_each(plan, adapters, kind, start, stop_started)?;
    let mut units = StartedUnits::default();
    for (_, started) in started {
        units.units.push(started.unit);
        units.workers.push(started.worker);
        units.infos.push(started.info);
    }
    Ok(units)
}

/// Starts one unit per GPU of `plan`, in its order, each by `start` on the
/// detected adapter the plan names: the start-failure policy (#475). A
/// GPU that cannot be started stops `gpu` with an error naming it and why;
/// `auto` leaves it out with a WARN naming it and the error, and the next
/// GPU started takes its place. A plan naming an adapter `adapters` does
/// not hold stops either. Before any error is returned, the units started
/// so far are handed to `stop_started`. Returns each unit started with its
/// adapter, in the order started.
fn start_each<U>(
    plan: &crate::system::UnitPlan,
    adapters: &[crate::system::GpuAdapter],
    kind: crate::system::CompressorKind,
    mut start: impl FnMut(&crate::system::PlannedGpu, &crate::system::GpuAdapter) -> Result<U, String>,
    mut stop_started: impl FnMut(Vec<U>),
) -> Result<Vec<(crate::system::GpuAdapter, U)>, ServiceError> {
    let mut started: Vec<(crate::system::GpuAdapter, U)> = Vec::new();
    let mut refuse = |started: Vec<(crate::system::GpuAdapter, U)>, error: ServiceError| {
        stop_started(started.into_iter().map(|(_, unit)| unit).collect());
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
        match start(planned, &adapter) {
            Ok(unit) => started.push((adapter, unit)),
            // `auto` carries on with the other units, the CPU when none is
            // left (#475).
            Err(error) if kind == crate::system::CompressorKind::Auto => {
                tracing::warn!(
                    adapter = %adapter,
                    error = %error,
                    "GPU left out: it could not be started; auto carries on without it"
                );
            }
            Err(error) => {
                let error = ServiceError::ConfigError(format!(
                    "GPU compressor: {adapter} could not be started: {error}"
                ));
                return Err(refuse(started, error));
            }
        }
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
            pci_bus: String::new(),
        };
        let hw = HardwareProfile::new(vec![
            gpu("AMD Radeon 780M", GpuKind::Integrated),
            gpu("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ]);
        let plan = plan_gpus(&hw, kind, "", devices, false).unwrap();
        (GpuInventory::described(hw), plan)
    }

    /// `plan` on `inventory`, as `run` passes them.
    fn session(
        inventory: crate::system::GpuInventory,
        plan: crate::system::UnitPlan,
    ) -> crate::service::SessionGpus {
        crate::service::SessionGpus::new(inventory, plan).expect("planned on these GPUs")
    }

    /// `compressor` on this host's GPUs, detected and planned as the
    /// `gpu-detect` and `gpu-selection` checks do with the default GPU
    /// settings; `None` when that plan is refused (no GPU for `gpu`).
    fn detected_config(compressor: &str) -> Option<ServiceConfig> {
        use crate::system::{plan_gpus, CompressorKind, GpuInventory};
        let kind: CompressorKind = compressor.parse().ok()?;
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
                .texture(TextureConfig::default().with_compressor(kind))
                .gpus(Some(session(inventory, plan)))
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
            .texture(
                TextureConfig::default().with_compressor(crate::system::CompressorKind::Software),
            )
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
        for compressor in crate::system::CompressorKind::ALL {
            let config = ServiceConfig::builder()
                .texture(TextureConfig::new(DdsFormat::BC3).with_compressor(compressor))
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

    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn test_create_encoder_gpu_compiles() {
        // This host's GPUs, as preflight detects and plans them. A host
        // with no GPU has no plan for `gpu`, and nothing to build.
        let Some(config) = detected_config("gpu") else {
            return;
        };
        let plan = config.gpus().expect("planned").plan().clone();
        match create_encoder(&config) {
            Ok(components) => {
                let EncoderBackend::Scheduled { mode, gpus, note } = &components.backend else {
                    panic!("a GPU encoder reports the scheduled backend");
                };
                assert_eq!(*mode, crate::system::CompressorKind::Gpu);
                assert!(note.is_none());
                assert_eq!(gpus.len(), plan.gpus.len(), "one unit per planned GPU");
                assert_eq!(components.gpu_workers.len(), gpus.len());
                assert_eq!(components.units.gpus().len(), gpus.len());
                assert_eq!(
                    components.units.scheduler().mode(),
                    crate::dds::compute::RouteMode::Forced
                );
                let debug = format!("{:?}", components.encoder);
                assert!(debug.contains(r#"cpu: "ispc""#), "{debug}");
                // Each unit is its planned GPU, with the plan's #203 warning.
                let inventory = config.gpus().expect("detected").inventory();
                for (gpu, planned) in gpus.iter().zip(&plan.gpus) {
                    assert!(!gpu.health.is_failed(), "a new GPU is healthy");
                    assert_eq!(gpu.adapter, inventory.adapters()[planned.index]);
                    assert_eq!(gpu.warning, planned.warning);
                }
                let mut workers = components.gpu_workers;
                for worker in &mut workers {
                    let _ = worker.handle.stop(std::time::Duration::from_secs(30)).await;
                }
            }
            // A GPU the driver lists but cannot open.
            Err(e) => assert!(
                e.to_string().contains("GPU"),
                "error should mention GPU, got: {e}"
            ),
        }
    }

    /// `auto` on this host's GPUs, as preflight detects and plans them:
    /// the scheduled backend in `Auto` mode, one unit per planned GPU that
    /// started, and with a GPU the CPU's trial seeds `C` on its own thread.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn test_create_encoder_auto_on_this_host() {
        let config = detected_config("auto").expect("auto always plans");
        let plan = config.gpus().expect("planned").plan().clone();
        let components = create_encoder(&config).expect("auto carries on");
        let EncoderBackend::Scheduled { mode, gpus, note } = &components.backend else {
            panic!("auto reports the scheduled backend");
        };
        assert_eq!(*mode, crate::system::CompressorKind::Auto);
        assert_eq!(
            components.units.scheduler().mode(),
            crate::dds::compute::RouteMode::Auto
        );
        assert!(gpus.len() <= plan.gpus.len());
        assert_eq!(components.gpu_workers.len(), gpus.len());
        assert_eq!(components.units.gpus().len(), gpus.len());
        assert_eq!(note.is_some(), gpus.is_empty(), "{note:?}");
        if !gpus.is_empty() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            while components.units.scheduler().cpu().compress.get().is_none() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the CPU trial seeds C"
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        let mut workers = components.gpu_workers;
        for worker in &mut workers {
            let _ = worker.handle.stop(std::time::Duration::from_secs(30)).await;
        }
    }

    /// GPU worker handle must complete when the encoder (channel sender) is dropped.
    /// This is the shutdown contract: store the handle, drop the encoder, await the handle.
    /// If the handle doesn't complete, the process hangs on exit.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn test_gpu_worker_handle_completes_on_encoder_drop() {
        let Some(config) = detected_config("gpu") else {
            return; // No GPU available
        };
        let components = match create_encoder(&config) {
            Ok(c) => c,
            Err(_) => return, // No GPU available
        };
        let mut workers = components.gpu_workers;
        // Drop both lanes' encoders and the unit registry, which holds the
        // units' channels too: the channels close and the worker exits.
        drop(components.encoder);
        drop(components.prefetch_encoder);
        drop(components.units);
        let mut worker_handle = workers.remove(0).handle;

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
                .texture(TextureConfig::default().with_compressor(compressor.parse().unwrap()))
                .build();
            let components = create_encoder(&config).unwrap();
            let (demand, demand_lane) = components.encoder.scheduled().expect("scheduled");
            let (prefetch, prefetch_lane) =
                components.prefetch_encoder.scheduled().expect("scheduled");
            assert!(Arc::ptr_eq(demand, prefetch) && Arc::ptr_eq(demand, &components.units));
            assert_eq!(
                (demand_lane, prefetch_lane),
                (
                    crate::dds::gpu_channel::GpuLane::Demand,
                    crate::dds::gpu_channel::GpuLane::Prefetch
                ),
                "{compressor}"
            );
            assert!(components.units.gpus().is_empty());
            assert!(components.gpu_workers.is_empty());
        }
    }

    /// `gpu` without the GPUs preflight contributes is refused, naming the
    /// check that owes them (#475): the builder never enumerates or selects
    /// in their place. A plan without the adapters it names cannot reach
    /// it: `SessionGpus` pairs them.
    #[test]
    fn gpu_without_the_preflight_values_is_refused_naming_them() {
        let config = ServiceConfig::builder()
            .texture(TextureConfig::default().with_compressor(crate::system::CompressorKind::Gpu))
            .build();
        let error = create_encoder(&config).err().expect("no plan");
        assert!(error.to_string().contains("gpu-selection"), "{error}");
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
            .texture(TextureConfig::default().with_compressor(crate::system::CompressorKind::Gpu))
            .gpus(Some(session(inventory, plan)))
            .build();
        let (result, events) = capture(|| create_encoder(&config));
        let error = result.err().expect("refused");
        assert!(
            error.to_string().contains("NVIDIA GeForce RTX 4070"),
            "{error}"
        );
        assert!(warnings(&events).is_empty(), "{events:?}");
    }

    /// `gpu` forces every tile to a GPU (#475): checked without a GPU.
    #[test]
    fn gpu_is_routed_forced() {
        assert_eq!(
            routing_of(crate::system::CompressorKind::Gpu),
            crate::dds::compute::RouteMode::Forced
        );
    }

    /// A GPU that cannot be started stops the units already started, and
    /// their workers are joined before the error is returned (#475): no
    /// worker thread outlives a refused startup, still in its trial or
    /// dropping its device while the process exits. The first unit's
    /// processor is slow to drop, as a device can be, so a worker left
    /// detached has not dropped it when the error comes back.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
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
            crate::system::CompressorKind::Gpu,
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

    /// `auto` whose plan has no GPU (here `gpu.devices` matched none)
    /// encodes on the CPU, starts no worker, needs no detected GPUs and
    /// says why (#487).
    #[tokio::test]
    async fn auto_with_no_gpu_of_its_own_encodes_on_the_cpu() {
        let (_, plan) = described_gpus(crate::system::CompressorKind::Auto, "no such GPU 7f3e");
        assert!(plan.gpus.is_empty());
        let config = ServiceConfig::builder()
            .texture(TextureConfig::default().with_compressor(crate::system::CompressorKind::Auto))
            .gpus(Some(session(crate::system::GpuInventory::default(), plan)))
            .build();
        let components = create_encoder(&config).unwrap();
        let EncoderBackend::Scheduled { mode, gpus, note } = &components.backend else {
            panic!("auto reports the scheduled backend");
        };
        assert_eq!(*mode, crate::system::CompressorKind::Auto);
        assert!(gpus.is_empty() && components.gpu_workers.is_empty());
        assert!(components.units.gpus().is_empty());
        assert_eq!(
            components.units.scheduler().mode(),
            crate::dds::compute::RouteMode::Auto
        );
        let note = note.as_deref().expect("says why");
        assert!(note.contains("CPU"), "{note}");
    }

    /// Under `auto` a planned GPU that cannot be started is left out with
    /// one warning naming it and the error, and the startup carries on with
    /// the other units: here none, so the CPU alone, saying why (#475). The
    /// plan's own warning (the `Tesla` entry that matches nothing) was the
    /// `gpu-selection` check's to report, not the builder's.
    #[test]
    fn auto_leaves_out_a_gpu_that_cannot_be_started() {
        use crate::dds::gpu_health::tests::{capture, warnings};
        let (inventory, plan) =
            described_gpus(crate::system::CompressorKind::Auto, "Tesla, integrated");
        assert_eq!(plan.gpus.len(), 1);
        let config = ServiceConfig::builder()
            .texture(TextureConfig::default().with_compressor(crate::system::CompressorKind::Auto))
            .gpus(Some(session(inventory, plan)))
            .build();
        let (components, events) = capture(|| create_encoder(&config).expect("auto carries on"));
        let EncoderBackend::Scheduled { gpus, note, .. } = &components.backend else {
            panic!("auto reports the scheduled backend");
        };
        assert!(gpus.is_empty() && components.gpu_workers.is_empty());
        assert!(components.units.gpus().is_empty());
        assert!(
            note.as_deref().is_some_and(|n| n.contains("CPU")),
            "{note:?}"
        );
        let warned = warnings(&events);
        assert_eq!(warned.len(), 1, "{events:?}");
        assert!(
            warned[0]
                .fields
                .get("adapter")
                .is_some_and(|a| a.contains("AMD Radeon 780M")),
            "{:?}",
            warned[0]
        );
        assert!(warned[0].fields.contains_key("error"), "{:?}", warned[0]);
    }

    /// Both GPUs of the described PC planned, for the seam tests.
    fn both_gpus_planned() -> (crate::system::GpuInventory, crate::system::UnitPlan) {
        let (inventory, mut plan) = described_gpus(crate::system::CompressorKind::Auto, "auto");
        plan.gpus = (0..2)
            .map(|index| crate::system::PlannedGpu {
                index,
                warning: None,
            })
            .collect();
        (inventory, plan)
    }

    /// Under `gpu` a GPU that cannot be started stops the startup with an
    /// error naming it and why, and the units started before it are handed
    /// to be stopped before the error comes back; so is every unit started
    /// before a planned GPU the detected adapters do not hold.
    /// Catches: the error returned with units still running, a unit
    /// stopped twice or not at all, or the failed GPU left out under `gpu`.
    #[test]
    fn a_gpu_that_cannot_start_stops_those_started_before_the_error() {
        let (inventory, plan) = both_gpus_planned();
        let mut stopped = Vec::new();
        let result = start_each(
            &plan,
            inventory.adapters(),
            crate::system::CompressorKind::Gpu,
            |planned, _adapter| match planned.index {
                0 => Ok(0),
                _ => Err("test: the device cannot be opened".to_string()),
            },
            |started| stopped.push(started),
        );
        let error = result.err().expect("the second GPU stops the startup");
        assert_eq!(stopped, [vec![0]]);
        let error = error.to_string();
        assert!(
            error.contains("NVIDIA GeForce RTX 4070")
                && error.contains("test: the device cannot be opened"),
            "{error}"
        );

        let (inventory, mut plan) = both_gpus_planned();
        plan.gpus[1].index = 7;
        let mut stopped = Vec::new();
        let result = start_each(
            &plan,
            inventory.adapters(),
            crate::system::CompressorKind::Auto,
            |planned, _adapter| Ok(planned.index),
            |started| stopped.push(started),
        );
        let error = result.err().expect("an adapter the plan names is missing");
        assert_eq!(stopped, [vec![0]]);
        assert!(error.to_string().contains("adapter 7"), "{error}");
    }

    /// Under `auto` a GPU that cannot be started is left out, warned once
    /// with its name and the error, and the next takes its place: the
    /// first unit started, paired with its own GPU; nothing is stopped.
    /// Catches: `auto` stopping at the failure, the failed GPU's place kept
    /// (the next unit numbered after it), or a unit paired with another
    /// GPU.
    #[test]
    fn auto_puts_the_next_gpu_in_the_place_of_one_that_cannot_start() {
        use crate::dds::gpu_health::tests::{capture, warnings};

        let (inventory, plan) = both_gpus_planned();
        let mut stopped: Vec<Vec<usize>> = Vec::new();
        let (result, events) = capture(|| {
            start_each(
                &plan,
                inventory.adapters(),
                crate::system::CompressorKind::Auto,
                |planned, _adapter| match planned.index {
                    0 => Err("test: the device cannot be opened".to_string()),
                    index => Ok(index),
                },
                |started| stopped.push(started),
            )
        });
        let started = result.expect("auto carries on");
        assert_eq!(started.len(), 1);
        assert_eq!(
            (started[0].0.name.as_str(), started[0].1),
            ("NVIDIA GeForce RTX 4070", 1)
        );
        assert!(stopped.is_empty());
        let warned = warnings(&events);
        assert_eq!(warned.len(), 1, "{events:?}");
        assert!(
            warned[0]
                .fields
                .get("adapter")
                .is_some_and(|a| a.contains("AMD Radeon 780M")),
            "{:?}",
            warned[0]
        );
    }

    /// The CPU's trial is wanted only by `auto` with a GPU to route to:
    /// `gpu` never compares against `C`, and the CPU alone has nothing to
    /// compare it with. A GPU's health and load are enough to decide it;
    /// no worker is started.
    /// Catches: a trial started under `gpu` or for the CPU alone, or none
    /// under `auto` with a GPU.
    #[test]
    fn the_cpu_trial_is_wanted_only_by_auto_with_a_gpu() {
        use crate::dds::compute::{GpuUnitLoad, RouteMode, ScheduledGpu, Scheduler};
        let gpu = || ScheduledGpu {
            health: crate::dds::gpu_health::SharedGpuHealth::new(),
            load: Arc::new(GpuUnitLoad::new()),
        };
        assert!(wants_cpu_trial(&Scheduler::new(
            RouteMode::Auto,
            vec![gpu()]
        )));
        assert!(!wants_cpu_trial(&Scheduler::new(
            RouteMode::Forced,
            vec![gpu()]
        )));
        assert!(!wants_cpu_trial(&Scheduler::new(RouteMode::Auto, vec![])));
    }

    /// Under `auto` the first GPU failing to start leaves it out, warned
    /// once with its name and the error, and the second is started in its
    /// place, the scheduler's first GPU (#475); no error.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn auto_starts_the_other_gpus_when_one_cannot_start() {
        use crate::dds::gpu_health::tests::{capture, warnings};
        use crate::dds::gpu_upload::test_slots::SlottedProcessor;

        let (inventory, plan) = both_gpus_planned();
        let mut second = Some(SlottedProcessor::new());
        let (result, events) = capture(|| {
            start_units(
                &plan,
                inventory.adapters(),
                crate::system::CompressorKind::Auto,
                None,
                |planned, _health| match planned.index {
                    0 => Err("test: the device cannot be opened".to_string()),
                    _ => Ok(second.take().expect("opened once")),
                },
            )
        });
        let mut started = result.expect("auto carries on");
        assert_eq!(started.units.len(), 1);
        assert_eq!(started.units[0].adapter.name, "NVIDIA GeForce RTX 4070");
        assert_eq!(started.infos.len(), 1);
        let warned = warnings(&events);
        assert_eq!(warned.len(), 1, "{events:?}");
        assert!(
            warned[0]
                .fields
                .get("adapter")
                .is_some_and(|a| a.contains("AMD Radeon 780M")),
            "{:?}",
            warned[0]
        );
        assert!(
            warned[0]
                .fields
                .get("error")
                .is_some_and(|e| e.contains("test: the device cannot be opened")),
            "{:?}",
            warned[0]
        );
        assert_eq!(started.workers.len(), 1);
        assert_eq!(
            started.workers[0].adapter.name, "NVIDIA GeForce RTX 4070",
            "each worker is paired with the GPU it was started on"
        );
        started.workers.remove(0).stop();
    }

    /// Under `auto` every GPU failing to start leaves the CPU alone, with a
    /// warning for each and no error, and the note says why (#475).
    #[test]
    fn auto_with_every_gpu_failing_encodes_on_the_cpu_and_says_why() {
        use crate::dds::gpu_health::tests::{capture, warnings};
        use crate::dds::gpu_upload::test_slots::SlottedProcessor;

        let (inventory, plan) = both_gpus_planned();
        let (result, events) = capture(|| {
            start_units(
                &plan,
                inventory.adapters(),
                crate::system::CompressorKind::Auto,
                None,
                |_planned, _health| -> Result<SlottedProcessor, String> {
                    Err("test: the device cannot be opened".to_string())
                },
            )
        });
        let started = result.expect("auto carries on");
        assert!(started.units.is_empty() && started.workers.is_empty());
        assert_eq!(warnings(&events).len(), 2, "{events:?}");
        let note = cpu_alone_note(crate::system::CompressorKind::Auto, &plan, 0).expect("says why");
        assert!(note.contains("CPU"), "{note}");
        assert!(
            cpu_alone_note(crate::system::CompressorKind::Auto, &plan, 1).is_none(),
            "a GPU started: nothing to say"
        );
    }

    /// `auto` routes each tile before its send (#475).
    #[test]
    fn auto_is_routed_tile_by_tile() {
        assert_eq!(
            routing_of(crate::system::CompressorKind::Auto),
            crate::dds::compute::RouteMode::Auto
        );
    }

    /// The CPU trial's figure seeds `C`; a trial that timed nothing (every
    /// run failed) seeds nothing and warns, naming no median of zero.
    #[test]
    fn the_cpu_trial_seeds_c_and_a_trial_that_timed_nothing_warns() {
        use crate::dds::compute::CpuUnitLoad;
        use crate::dds::gpu_health::tests::{capture, warnings};
        use std::time::Duration;

        let cpu = CpuUnitLoad::default();
        let ((), events) = capture(|| seed_cpu_figure(&cpu, Duration::ZERO));
        assert_eq!(cpu.compress.get(), None);
        let warned = warnings(&events);
        assert_eq!(warned.len(), 1, "{events:?}");
        assert!(
            warned[0]
                .message()
                .is_some_and(|m| m.contains("timed nothing")),
            "{:?}",
            warned[0]
        );
        assert!(!events.iter().any(|e| e.fields.contains_key("median_ms")));

        let ((), events) = capture(|| seed_cpu_figure(&cpu, Duration::from_millis(40)));
        assert_eq!(cpu.compress.get(), Some(Duration::from_millis(40)));
        assert!(warnings(&events).is_empty(), "{events:?}");
        assert!(
            events.iter().any(|e| e
                .fields
                .get("median_ms")
                .is_some_and(|m| m.parse::<f64>() == Ok(40.0))),
            "{events:?}"
        );
    }

    /// One started `SlottedProcessor` unit (no GPU) under a scheduler in
    /// `kind`'s mode, and its worker to stop.
    fn one_fake_unit(
        kind: crate::system::CompressorKind,
    ) -> (crate::dds::units::ComputeUnits, GpuWorker) {
        use crate::dds::gpu_upload::test_slots::SlottedProcessor;
        let (inventory, mut plan) = both_gpus_planned();
        plan.gpus.truncate(1);
        let mut started = start_units(
            &plan,
            inventory.adapters(),
            kind,
            None,
            |_planned, _health| Ok(SlottedProcessor::new()),
        )
        .expect("started");
        let worker = started.workers.remove(0);
        let units = crate::dds::units::ComputeUnits::new(routing_of(kind), started.units);
        (units, worker)
    }

    /// Under `auto` with a GPU the CPU's trial runs on its own thread and
    /// seeds `C` (#475).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn auto_with_a_gpu_seeds_c_from_the_cpu_trial() {
        let (units, worker) = one_fake_unit(crate::system::CompressorKind::Auto);
        let scheduler = units.scheduler();
        assert_eq!(scheduler.cpu().compress.get(), None);
        assert!(start_cpu_trial_for_auto(
            scheduler,
            crate::dds::calibration::TrialTile::new(64)
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while scheduler.cpu().compress.get().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the CPU trial seeds C"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        worker.stop();
    }

    /// `gpu` never compares against `C`: no CPU trial starts, and `C` stays
    /// unknown; nor under `auto` with no GPU (#475).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn gpu_and_auto_without_a_gpu_start_no_cpu_trial() {
        let (units, worker) = one_fake_unit(crate::system::CompressorKind::Gpu);
        let scheduler = units.scheduler();
        assert!(!start_cpu_trial_for_auto(
            scheduler,
            crate::dds::calibration::TrialTile::new(64)
        ));
        assert_eq!(scheduler.cpu().compress.get(), None);
        worker.stop();
        let alone = Arc::new(crate::dds::compute::Scheduler::new(
            crate::dds::compute::RouteMode::Auto,
            Vec::new(),
        ));
        assert!(!start_cpu_trial_for_auto(
            &alone,
            crate::dds::calibration::TrialTile::new(64)
        ));
        assert_eq!(alone.cpu().compress.get(), None);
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
