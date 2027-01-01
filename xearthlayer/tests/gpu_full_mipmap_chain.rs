//! GPU full mipmap chain integration test (issue #212).
//!
//! The GPU backend is the one path whose sub-block behaviour cannot be
//! covered by unit tests: the BC1 kernel needs whole 4 x 4 blocks, so
//! every level is padded to them (the first kernel used here asserted it,
//! and its panic handler shut the encoder worker down for the rest of the
//! process lifetime). The 2x2 and 1x1 tail of a full chain therefore has to
//! be exercised against real hardware.
//!
//! Each test starts a GPU unit as the service starts one
//! (`support/gpu_unit.rs`: the production processor, its upload slots, the
//! worker, its channels) and sends its tiles through the one operation a
//! tile goes through there, `GpuEncoderChannel::send_tile`: its caller
//! claims an upload slot, writes level 0 into it and sends it. A unit's
//! slots take tiles of one size, so a test of another size starts a unit
//! of that size.
//!
//! Requires a GPU. Run with:
//!   cargo test -p xearthlayer --features external-tests --test gpu_full_mipmap_chain -- --nocapture
//!
//! `XEL_TEST_GPU_DEVICE` picks the adapter as an entry of `gpu.devices` does
//! (`integrated`, the default, `discrete`, a `pci:` address, or part of the
//! adapter's name), by a session's rules (`support/gpu_adapter.rs`).

#[path = "support/gpu_adapter.rs"]
mod gpu_adapter;
#[path = "support/gpu_unit.rs"]
mod gpu_unit;
#[path = "support/scheduled_encode.rs"]
mod scheduled_encode;

use gpu_adapter::SuiteGpu;
use gpu_unit::start_unit;
use image::RgbaImage;
use scheduled_encode::{encode_scheduled, OnThisThread};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use xearthlayer::dds::gpu_channel::{
    GpuEncoderChannel, GpuLane, GpuWorkerHandle, TileEnd, TileForGpu,
};
use xearthlayer::dds::gpu_health::SharedGpuHealth;
use xearthlayer::dds::units::ComputeUnits;
use xearthlayer::dds::{layout, Bc1Kernel, DdsEncoder, DdsError, DdsFormat, IspcCompressor};

/// The adapter these tests run on; read by the test, never the library.
fn gpu_device() -> String {
    std::env::var("XEL_TEST_GPU_DEVICE").unwrap_or_else(|_| "integrated".to_string())
}

/// A GPU unit for `tile` x `tile` tiles on the suite's adapter, started as
/// the service starts one: with `kernel`, or with the start trial's choice
/// of kernel when `None`. `None`, with the reason on stderr, only when the
/// host has no adapter for the suite (`SuiteGpu::select`): the test skips.
/// An adapter that cannot be opened, a start trial that fails and a unit
/// not ready in time panic: a test built on the unit must not pass without
/// it.
fn unit_for(tile: u32, kernel: Option<Bc1Kernel>) -> Option<(Arc<ComputeUnits>, GpuWorkerHandle)> {
    let gpu = SuiteGpu::select(&gpu_device())
        .map_err(|e| eprintln!("Skipping: no usable GPU ({e})"))
        .ok()?;
    let health = SharedGpuHealth::new();
    let (device, queue) = gpu.open(&health).expect("the GPU opens");
    Some(start_unit(&gpu, device, queue, health, tile, kernel).expect("the GPU unit starts"))
}

/// The channel of `lane` on the one unit of `units`.
fn channel_of(units: &ComputeUnits, lane: GpuLane) -> &GpuEncoderChannel {
    units.gpus()[0].channel(lane)
}

/// The DDS file of a `width` x `height` BC1 encode of `levels` levels, its
/// header written: what the encoder hands the GPU to fill (#423).
fn file(width: u32, height: u32, levels: usize) -> Vec<u8> {
    use xearthlayer::dds::DdsHeader;
    let levels = levels as u32;
    let mut file = vec![0; layout::file_len(width, height, levels, DdsFormat::BC1)];
    file[..layout::HEADER_LEN]
        .copy_from_slice(&DdsHeader::new(width, height, levels, DdsFormat::BC1).to_bytes());
    file
}

/// Sends `image` on `channel` as a tile of `levels` levels to be written
/// into `file`: the channel's one operation, the write of level 0 on the
/// calling thread.
async fn send(
    channel: &GpuEncoderChannel,
    image: RgbaImage,
    levels: usize,
    file: Vec<u8>,
) -> Result<TileEnd, DdsError> {
    let tile = TileForGpu {
        image,
        format: DdsFormat::BC1,
        mipmap_count: levels,
        output: file,
        reservation: None,
        in_depth: None,
    };
    match channel
        .send_tile(tile, &CancellationToken::new(), &OnThisThread)
        .await
    {
        Ok(end) => end,
        Err(never) => match never {},
    }
}

/// The GPU's chain, after the file's header; a tile the GPU handed back to
/// the CPU fails the test.
fn gpu_bytes(end: TileEnd) -> Vec<u8> {
    match end {
        TileEnd::Encoded(mut file) => file.split_off(layout::HEADER_LEN),
        TileEnd::Cpu { why, .. } => panic!("the tile was left to the CPU: {why:?}"),
        TileEnd::Cancelled | TileEnd::CancelledAfterStart { .. } => {
            panic!("nothing cancels these tiles")
        }
        TileEnd::Rebuild { why } => panic!("the GPU failed the tile: {why}"),
    }
}

/// Expected payload bytes for a BC1 chain, walking levels the way the
/// encoder does. Levels below 4x4 still occupy one whole 8-byte block.
fn expected_bc1_payload(width: u32, height: u32, levels: usize) -> usize {
    let (mut w, mut h) = (width, height);
    let mut total = 0;
    for _ in 0..levels {
        total += (w.div_ceil(4) as usize) * (h.div_ceil(4) as usize) * 8;
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
    total
}

#[tokio::test]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs a GPU: make test-external"
)]
async fn gpu_emits_full_mipmap_chain_for_4096_tile() {
    full_chain_for_4096_tile(Bc1Kernel::default()).await;
}

/// The native fit and refine kernel (#484) fills the same chain.
#[tokio::test]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs a GPU: make test-external"
)]
async fn the_fit_refine_kernel_fills_the_full_chain() {
    full_chain_for_4096_tile(Bc1Kernel::FitRefine).await;
}

async fn full_chain_for_4096_tile(kernel: Bc1Kernel) {
    let Some((units, mut worker)) = unit_for(4096, Some(kernel)) else {
        return;
    };
    let channel = channel_of(&units, GpuLane::Demand);

    let levels = layout::full_chain_levels(4096, 4096) as usize;
    assert_eq!(levels, 13, "4096x4096 must yield 13 levels");

    // Through the encoder the service builds, which gives the tile its
    // level count and its file: the whole DDS comes back.
    let encoder = DdsEncoder::new(DdsFormat::BC1)
        .with_compressor(Arc::new(IspcCompressor))
        .with_scheduler(Arc::clone(&units), GpuLane::Demand);
    let dds = encode_scheduled(&encoder, RgbaImage::new(4096, 4096))
        .await
        .expect("GPU compression of the full chain must not fail");
    let data = &dds[layout::HEADER_LEN..];

    assert_eq!(
        data.len(),
        expected_bc1_payload(4096, 4096, levels),
        "GPU payload must hold exactly 13 levels worth of blocks"
    );
    assert_eq!(
        dds.len(),
        11_184_952,
        "header + payload must match the Ortho4XP reference size"
    );

    // Every stage of the full chain is timed (#419).
    let sample = channel
        .stats()
        .take_sample()
        .expect("the tile is in the sample");
    eprintln!("{sample:#?}");
    assert_eq!(
        (sample.tiles(), sample.failed, sample.fallback),
        (1, 0, 0),
        "the GPU encoded the tile"
    );
    // The worker's `upload` is reported and may be too short to measure:
    // its caller wrote level 0 into the upload slot, so the worker only
    // unmaps the buffer (#486).
    assert!(sample.upload.is_some(), "upload is reported");
    for (stage, summary) in [
        ("gpu", sample.gpu),
        ("readback", sample.readback),
        ("process", sample.process),
        ("total", sample.total),
    ] {
        let summary = summary.unwrap_or_else(|| panic!("{stage} is reported"));
        assert!(summary.max_us > 0, "{stage} took measurable time");
    }
    assert_eq!(channel.stats().depth(), 0, "nothing is left in the channel");
    // The worker's thread is not the runtime's: end it before the process.
    worker.stop(std::time::Duration::from_secs(10)).await;
}

/// The worker must survive the sub-block tail and keep serving afterwards.
///
/// A panic inside the worker is caught, but the handler drains the queue and
/// breaks the loop — so a second request after the tail is what actually
/// proves the worker is still alive.
#[tokio::test]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs a GPU: make test-external"
)]
async fn gpu_worker_survives_sub_block_levels() {
    let Some((units, mut worker)) = unit_for(64, None) else {
        return;
    };
    let channel = channel_of(&units, GpuLane::Demand);

    // 64x64 -> 7 levels, reaching 4x4, 2x2 and 1x1.
    let levels = layout::full_chain_levels(64, 64) as usize;
    let first = gpu_bytes(
        send(
            channel,
            RgbaImage::new(64, 64),
            levels,
            file(64, 64, levels),
        )
        .await
        .expect("sub-block levels must not kill the GPU worker"),
    );

    assert_eq!(first.len(), expected_bc1_payload(64, 64, levels));

    // Second request proves the worker did not break out of its loop: a
    // chain that stops at 4x4, on the resources the first tile used.
    let second = gpu_bytes(
        send(channel, RgbaImage::new(64, 64), 5, file(64, 64, 5))
            .await
            .expect("worker must still serve requests after the sub-block tail"),
    );

    assert_eq!(second.len(), expected_bc1_payload(64, 64, 5));
    worker.stop(std::time::Duration::from_secs(10)).await;
}

/// A deterministic 4096 tile with texture, `seed` telling two apart.
fn textured(seed: u64) -> RgbaImage {
    RgbaImage::from_fn(4096, 4096, |x, y| {
        let mut h = (u64::from(x) << 32 | u64::from(y)) ^ seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h ^= h >> 31;
        let noise = (h & 0x3F) as u32;
        image::Rgba([
            ((x * 255 / 4096) + noise).min(255) as u8,
            ((y * 255 / 4096) + noise / 2).min(255) as u8,
            (h >> 40) as u8,
            255,
        ])
    })
}

/// Encodes `images` back to back, full chain, on one new GPU unit.
async fn on_one_worker(images: Vec<RgbaImage>) -> Option<Vec<Vec<u8>>> {
    let (units, mut worker) = unit_for(4096, Some(Bc1Kernel::default()))?;
    let channel = channel_of(&units, GpuLane::Demand);
    let levels = layout::full_chain_levels(4096, 4096) as usize;
    let mut out = Vec::new();
    for image in images {
        out.push(gpu_bytes(
            send(channel, image, levels, file(4096, 4096, levels))
                .await
                .expect("the GPU encodes the tile"),
        ));
    }
    worker.stop(std::time::Duration::from_secs(10)).await;
    Some(out)
}

/// The acceptance test of #423 for the worker's persistent resources:
/// two different 4096 tiles encoded back to back on one worker, the
/// second through the upload slot and the resource set the first used,
/// each match the same tile encoded on a fresh worker, byte for byte.
#[tokio::test]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs a GPU: make test-external"
)]
async fn kept_resources_do_not_change_a_tile() {
    let (first, second) = (textured(1), textured(2));
    let Some(back_to_back) = on_one_worker(vec![first.clone(), second.clone()]).await else {
        return;
    };
    let fresh_first = on_one_worker(vec![first]).await.expect("the GPU again");
    let fresh_second = on_one_worker(vec![second]).await.expect("the GPU again");
    assert!(back_to_back[0] != back_to_back[1], "the tiles differ");
    assert!(back_to_back[0] == fresh_first[0], "the first tile, bytes");
    assert!(back_to_back[1] == fresh_second[0], "the second tile, bytes");
}

/// Sends `images` on `units`' one GPU, all at once, full chain each: the
/// replies in the order of `images`, and how many of the tiles the worker
/// began while another was in flight (#425).
///
/// The last tile goes on the demand lane and the others on the prefetch
/// lane, each from a thread of its own, which writes its level 0, as a
/// session's callers do. Whether the worker has two tiles in flight then
/// depends on the order the threads reach the upload slots, which nothing
/// here decides (`Table::allows`, `next_begin`):
///
/// - A prefetch tile claims a slot first and the demand tile claims the
///   other before that prefetch write ends: the worker begins no prefetch
///   tile while a demand tile is coming, so it takes the demand tile once
///   it is sent, finds the prefetch tile queued and begins it beside it.
///   The tiles overlap.
/// - The demand tile claims first: prefetch claims no slot while the unit
///   has a demand tile, being written or in flight, so the prefetch tiles
///   are written only after it finishes. No overlap.
/// - A prefetch tile claims first but the demand tile's write ends first:
///   the worker begins the demand tile, finds the prefetch channel empty
///   and finishes the demand tile before it looks again; a prefetch tile
///   arriving meanwhile waits for that. No overlap.
///
/// The other prefetch tiles wait for a slot, and the worker never has two
/// prefetch tiles in flight, so they follow one at a time.
async fn burst(units: &Arc<ComputeUnits>, images: &[RgbaImage]) -> (Vec<Vec<u8>>, u64) {
    // The samples so far are another burst's: closed and dropped.
    for lane in GpuLane::ALL {
        channel_of(units, lane).stats().take_sample();
    }
    // Images and files are made before any is sent, so nothing but the
    // writes of level 0 stands between the sends.
    let prepared: Vec<_> = images
        .iter()
        .cloned()
        .map(|image| {
            let (w, h) = image.dimensions();
            let levels = layout::full_chain_levels(w, h) as usize;
            (image, file(w, h, levels), levels)
        })
        .collect();
    let last = prepared.len().saturating_sub(1);
    let sent: Vec<_> = prepared
        .into_iter()
        .enumerate()
        .map(|(i, (image, file, levels))| {
            let lane = if i == last {
                GpuLane::Demand
            } else {
                GpuLane::Prefetch
            };
            let units = Arc::clone(units);
            tokio::task::spawn_blocking(move || {
                pollster::block_on(send(channel_of(&units, lane), image, levels, file))
            })
        })
        .collect();
    let mut together = Vec::new();
    for tile in sent {
        together.push(gpu_bytes(
            tile.await.expect("join").expect("the GPU encodes the tile"),
        ));
    }
    let samples: Vec<_> = GpuLane::ALL
        .iter()
        .filter_map(|lane| channel_of(units, *lane).stats().take_sample())
        .collect();
    let overlapped: u64 = samples.iter().map(|s| s.overlapped).sum();
    eprintln!(
        "{} tiles, {overlapped} begun behind another",
        samples.iter().map(|s| s.tiles()).sum::<u64>()
    );
    (together, overlapped)
}

/// Each of `images` encoded alone, full chain, on a fresh GPU unit; `None`
/// when the host has no adapter for the suite (`unit_for`): the test
/// skips.
async fn each_alone(images: &[RgbaImage]) -> Option<Vec<Vec<u8>>> {
    let mut alone = Vec::new();
    for image in images {
        let started = unit_for(4096, Some(Bc1Kernel::default()));
        // Only the first unit may find no adapter: the host does not lose
        // its GPU between two.
        let (units, mut worker) = if alone.is_empty() {
            started?
        } else {
            started.expect("the GPU again")
        };
        let (mut bytes, overlapped) = burst(&units, std::slice::from_ref(image)).await;
        worker.stop(std::time::Duration::from_secs(10)).await;
        assert_eq!(overlapped, 0, "a lone tile has nothing beside it");
        alone.push(bytes.remove(0));
    }
    Some(alone)
}

/// How many bursts `tiles_in_flight_together_do_not_change_a_tile` sends
/// at most, looking for one in which the worker had two tiles in flight:
/// whether a burst overlaps depends on the order its callers' threads
/// reach the upload slots (`burst`), which the test does not decide.
const MAX_BURSTS: usize = 20;

/// The acceptance test of #425's byte identity through the worker: four
/// different 4096 tiles sent at once (`burst`: the last on the demand
/// lane, the others on the prefetch lane) each match the same tile encoded
/// alone on a fresh worker, byte for byte, in every burst sent. Bursts are
/// sent on one unit until one shows, in the worker's stats, a tile begun
/// while another was in flight, at most `MAX_BURSTS`. A burst with no
/// overlap is a legal order of the callers (`burst`), not a failure; none
/// in `MAX_BURSTS` fails the test, since the overlap it is for was then
/// never tested.
#[tokio::test]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs a GPU: make test-external"
)]
async fn tiles_in_flight_together_do_not_change_a_tile() {
    let images: Vec<RgbaImage> = (10..14).map(textured).collect();
    let Some(alone) = each_alone(&images).await else {
        return;
    };
    let (units, mut worker) = unit_for(4096, Some(Bc1Kernel::default())).expect("the GPU again");
    let mut bursts = 0;
    let mut overlapped = 0;
    while overlapped == 0 && bursts < MAX_BURSTS {
        bursts += 1;
        let (together, begun_behind) = burst(&units, &images).await;
        for (i, (together, alone)) in together.iter().zip(&alone).enumerate() {
            assert!(together == alone, "burst {bursts}, tile {i}, bytes");
        }
        overlapped = begun_behind;
    }
    worker.stop(std::time::Duration::from_secs(10)).await;
    assert!(
        overlapped >= 1,
        "no burst of {MAX_BURSTS} had two tiles in flight: every tile matched \
         its encode alone, but the overlap this test is for never happened"
    );
    eprintln!("overlap in burst {bursts} of at most {MAX_BURSTS}");
}

/// Whether the suite's adapter gives a device that can time its kernels
/// (#476), opened as a unit's is. `None`, with the reason on stderr, only
/// when the host has no adapter for the suite: the test skips. An adapter
/// that cannot be opened panics: the test must not pass without it.
fn kernel_timing_available() -> Option<bool> {
    use xearthlayer::dds::gpu_timestamps::KernelTimer;
    let gpu = SuiteGpu::select(&gpu_device())
        .map_err(|e| eprintln!("no usable GPU: {e}"))
        .ok()?;
    let (device, queue) = gpu.open(&SharedGpuHealth::new()).expect("the GPU opens");
    Some(KernelTimer::available(&device, &queue))
}

/// One tile's sample on `channel`: its kernel time and its mip time are
/// there and within its `gpu` stage.
fn kernel_within_gpu(channel: &GpuEncoderChannel, case: &str) {
    let sample = channel
        .stats()
        .take_sample()
        .unwrap_or_else(|| panic!("{case}: the tile is in the sample"));
    assert_eq!((sample.tiles(), sample.failed), (1, 0), "{case}");
    let kernel = sample
        .gpu_kernel
        .unwrap_or_else(|| panic!("{case}: the tile carries a kernel time"));
    let gpu = sample.gpu.expect("the gpu stage");
    // Every case has levels below level 0, which the GPU builds (#424).
    let mips = sample
        .gpu_mips
        .unwrap_or_else(|| panic!("{case}: the tile carries a mip time"));
    eprintln!(
        "{case}: kernel {} us and mips {} us within gpu {} us",
        kernel.max_us, mips.max_us, gpu.max_us
    );
    assert_eq!((kernel.count, mips.count), (1, 1), "{case}");
    assert!(
        kernel.max_us + mips.max_us <= gpu.max_us,
        "{case}: kernel and mips within gpu"
    );
    assert_eq!(sample.kernel_timing(), "timestamps", "{case}");
}

/// One flat tile of `size` x `size`, `levels` levels, into `file`, on
/// `channel`.
async fn encode_on(
    channel: &GpuEncoderChannel,
    size: u32,
    levels: usize,
    file: Vec<u8>,
) -> Result<TileEnd, DdsError> {
    let image = RgbaImage::from_pixel(size, size, image::Rgba([96, 120, 64, 255]));
    send(channel, image, levels, file).await
}

/// The production wiring of the kernel time (#476): on a device that can
/// time its kernels, every tile the worker encodes carries a kernel time
/// and a mip time (#424), within its `gpu` stage, whatever its level count
/// and, on a unit of that size, its size, and so does the tile after a
/// failed one, for which the worker made its resources, kernel timer
/// included, again (#423's `AfterTile`) and published the upload slot
/// again (#486).
#[tokio::test]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs a GPU: make test-external"
)]
async fn every_tile_carries_its_kernel_time_on_a_device_with_timestamps() {
    match kernel_timing_available() {
        None => {
            eprintln!("Skipping: no usable GPU");
            return;
        }
        Some(false) => {
            eprintln!("Skipping: the device cannot time its kernels (no timestamp queries)");
            return;
        }
        Some(true) => {}
    }
    let full = |size: u32| layout::full_chain_levels(size, size) as usize;

    // A full chain, and the same size truncated, through the same slots.
    {
        let (units, mut worker) = unit_for(4096, None).expect("the GPU that was just opened");
        let channel = channel_of(&units, GpuLane::Demand);
        for (case, levels) in [("4096, full chain", full(4096)), ("4096, 5 levels", 5)] {
            gpu_bytes(
                encode_on(channel, 4096, levels, file(4096, 4096, levels))
                    .await
                    .unwrap_or_else(|e| panic!("{case}: {e}")),
            );
            kernel_within_gpu(channel, case);
        }
        worker.stop(std::time::Duration::from_secs(10)).await;
    }

    // A smaller tile, on a unit whose slots are made for it.
    let (units, mut worker) = unit_for(1024, None).expect("the GPU again");
    let channel = channel_of(&units, GpuLane::Demand);
    gpu_bytes(
        encode_on(channel, 1024, full(1024), file(1024, 1024, full(1024)))
            .await
            .expect("1024, full chain"),
    );
    kernel_within_gpu(channel, "1024, full chain");

    // A tile of the same size that fails: its file is one block longer
    // than its chain, which the worker refuses before any GPU work. The
    // tile is the CPU's to build again from its chunks (#531), a fallback.
    // The worker drops the resources of the tile's slot after it, makes
    // them again and publishes the slot again, and the next tile goes
    // through.
    let mut long = file(1024, 1024, full(1024));
    long.extend_from_slice(&[0; 8]);
    assert!(
        matches!(
            encode_on(channel, 1024, full(1024), long).await,
            Ok(TileEnd::Rebuild { .. })
        ),
        "a file longer than its chain fails the tile on the GPU"
    );
    let sample = channel.stats().take_sample().expect("the failure");
    assert_eq!((sample.tiles(), sample.failed, sample.fallback), (0, 0, 1));

    gpu_bytes(
        encode_on(channel, 1024, full(1024), file(1024, 1024, full(1024)))
            .await
            .expect("the tile after the failed one"),
    );
    kernel_within_gpu(channel, "1024, after a failed tile");

    worker.stop(std::time::Duration::from_secs(10)).await;
}
