//! The one WARN of a GPU encoder failure (#420), counted in a process of its
//! own.
//!
//! Every worker-loop unit test can fail a health and emit this WARN from a
//! blocking thread. A callsite caches its interest when first hit, and while
//! one scoped dispatcher exists tracing-core asks only the hitting thread's,
//! so in the library's test binary a thread-local capture can miss it. Here
//! a global subscriber sees every thread, and nothing else runs.
//!
//! No GPU is needed: a GPU unit's real worker loop runs around a processor
//! that panics, behind the encoder the service builds
//! (`DdsEncoder::with_scheduler`).

#[path = "support/scheduled_encode.rs"]
mod scheduled_encode;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use image::RgbaImage;
use scheduled_encode::encode_scheduled;
use tokio_util::sync::CancellationToken;
use xearthlayer::dds::compute::RouteMode;
use xearthlayer::dds::gpu_channel::{
    start_gpu_unit, Clock, GpuLane, GpuTileTiming, SharedClock, TileProcessor, UnitSpec,
};
use xearthlayer::dds::gpu_health::{device_lost, SharedGpuHealth};
use xearthlayer::dds::units::ComputeUnits;
use xearthlayer::dds::{DdsEncoder, DdsError, DdsFormat, IspcCompressor};
use xearthlayer::system::{GpuAdapter, GpuKind};

/// Every WARN event's fields, from every thread.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<HashMap<String, String>>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        struct Visitor<'a>(&'a mut HashMap<String, String>);
        impl tracing::field::Visit for Visitor<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.insert(field.name().to_string(), format!("{v:?}"));
            }
            fn record_str(&mut self, field: &tracing::field::Field, v: &str) {
                self.0.insert(field.name().to_string(), v.to_string());
            }
        }
        let mut fields = HashMap::new();
        event.record(&mut Visitor(&mut fields));
        self.0.lock().unwrap().push(fields);
    }
}

/// A clock that never moves, shared by the channel and its worker: no
/// request is ever waited out, however slowly the test runs.
struct Frozen(Instant);

impl Clock for Frozen {
    fn now(&self) -> Instant {
        self.0
    }
}

/// Panics on every tile, as `Device::poll` does on a lost device, once the
/// test lets it: the worker holds its first tile until then, so the test
/// decides what is queued behind the panic.
struct Panics(std::sync::mpsc::Receiver<()>);

impl TileProcessor for Panics {
    fn process(
        &mut self,
        _image: RgbaImage,
        _format: DdsFormat,
        _levels: usize,
        _deadline: Instant,
        _timing: &mut GpuTileTiming,
        _payload: &mut [u8],
    ) -> Result<(), DdsError> {
        // Released, or the test gone: panic either way.
        let _ = self.0.recv();
        panic!("Device::poll: device lost")
    }
}

/// A panic, the queue behind it, a device-lost callback after it and tiles
/// after that: one WARN, naming the panic, however many tiles fall back.
#[tokio::test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_gpu_failure_logs_one_warning_however_many_tiles_fall_back() {
    use tracing_subscriber::layer::SubscriberExt;
    let warnings = Warnings::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(warnings.clone()))
        .expect("the only subscriber in this process");

    // The unit as the service starts one, on a clock that never moves; the
    // scheduler sends it every tile while it is healthy, as
    // `texture.compressor = gpu` does.
    let clock: SharedClock = Arc::new(Frozen(Instant::now()));
    let health = SharedGpuHealth::new();
    let adapter = GpuAdapter {
        name: "Test GPU".to_string(),
        kind: GpuKind::Integrated,
        backend: "vulkan".to_string(),
        pci_bus: String::new(),
    };
    let (release, held) = std::sync::mpsc::channel();
    let (unit, mut worker) = start_gpu_unit(
        Panics(held),
        UnitSpec::new(adapter).with_clock(clock),
        CancellationToken::new(),
        health.clone(),
    )
    .expect("a worker thread");
    let units = Arc::new(ComputeUnits::new(RouteMode::Forced, vec![unit]));
    let encoder = Arc::new(
        DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(IspcCompressor))
            .with_scheduler(Arc::clone(&units), GpuLane::Demand),
    );
    // One tile from a blocking thread, as a job's encode.
    let encode = |encoder: &Arc<DdsEncoder>| {
        let encoder = Arc::clone(encoder);
        tokio::task::spawn_blocking(move || {
            pollster::block_on(encode_scheduled(&encoder, RgbaImage::new(64, 64)))
        })
    };

    // A burst: one tile meets the panic and the other five are behind it,
    // every one routed to the GPU and in its channel's depth before it
    // fails; every one but the first is encoded on the CPU.
    let burst: Vec<_> = (0..6).map(|_| encode(&encoder)).collect();
    let channel = units.gpus()[0].channel(GpuLane::Demand);
    let give_up = Instant::now() + std::time::Duration::from_secs(10);
    while channel.stats().depth() < 6 {
        assert!(Instant::now() < give_up, "the burst reaches the GPU");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    release.send(()).expect("the worker holds the first tile");
    let mut failed = 0;
    for tile in burst {
        failed += usize::from(tile.await.unwrap().is_err());
    }
    worker
        .wait(std::time::Duration::from_secs(5))
        .await
        .expect("the loop ends within the guard")
        .expect("the loop never panics");
    // A device-lost callback after the panic, and more tiles.
    device_lost(&health, wgpu::DeviceLostReason::Unknown, "driver reset");
    for _ in 0..3 {
        encode(&encoder)
            .await
            .unwrap()
            .expect("a later tile is encoded on the CPU");
    }

    // The tile in progress went into the panicking processor: the encode
    // port would build it again from its chunks (#531), which this suite's
    // helper, holding none, reports as an error.
    assert_eq!(failed, 1, "only the tile in progress is lost");
    let warnings = warnings.0.lock().unwrap().clone();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(
        warnings[0].get("reason").map(String::as_str),
        Some("GPU worker panicked: Device::poll: device lost")
    );
    assert!(warnings[0]
        .get("message")
        .is_some_and(|m| m.contains("encoding on CPU (ISPC)")));
    // The GPU encoded nothing. Its channel counts as `fallback` the tile it
    // lost, which is built again on the CPU (#531), and the tiles it handed
    // back, the burst's other five, each once; the three later tiles never
    // reached it: once the GPU has failed the scheduler sends it no tile.
    let sample = channel.stats().take_sample().expect("a busy sample");
    assert_eq!((sample.tiles(), sample.failed), (0, 0));
    assert_eq!(sample.fallback, 6, "the lost tile and the five behind it");
}
