//! GPU pipeline stress test with idle gaps, and the per-stage measurements
//! of the GPU encode path (#419).
//!
//! Simulates long-running GPU usage patterns: bursts of compression
//! requests separated by idle periods, mimicking flight sim behavior
//! (active tile generation at DSF boundaries, idle during cruise). Before
//! the bursts it encodes tiles one at a time, so the stages of a lone tile
//! and of a tile under a burst can be told apart. The defaults are the
//! production chain: a 4096 x 4096 tile with all 13 levels.
//!
//! The GPU unit is started as the service starts one
//! (`support/gpu_unit.rs`: the production processor, its upload slots, the
//! worker, its channels), and every tile is sent as a session sends it: its
//! caller claims an upload slot, writes level 0 into it and sends it
//! (`GpuEncoderChannel::send_tile`).
//!
//! Run with (release, as the measurements are about speed):
//!   cargo test --release -p xearthlayer --features external-tests
//!           --test gpu_pipeline_stress -- --nocapture --test-threads=1
//!
//! Environment variables (read by these tests, never by the library):
//!   XEL_TEST_GPU_DEVICE         adapter, as an entry of `gpu.devices`: `integrated`
//!                               (default), `discrete`, a `pci:` address or part of
//!                               its name, by a session's rules
//!                               (`support/gpu_adapter.rs`)
//!   GPU_STRESS_DURATION_SECS    total burst phase duration (default: 120)
//!   GPU_STRESS_BURST_SIZE       requests per burst (default: 15)
//!   GPU_STRESS_IDLE_MS          idle gap between bursts in ms (default: 3000)
//!   GPU_STRESS_IMAGE_SIZE       image width/height (default: 4096)
//!   GPU_STRESS_LEVELS           mip levels (default: the full chain, 13 at 4096)
//!   GPU_STRESS_SINGLES          lone tiles timed before the bursts (default: 10)

#[path = "support/gpu_adapter.rs"]
mod gpu_adapter;
#[path = "support/gpu_unit.rs"]
mod gpu_unit;
#[path = "support/scheduled_encode.rs"]
mod scheduled_encode;

mod gpu_stress {
    use super::gpu_adapter::SuiteGpu;
    use super::gpu_unit::start_unit;
    use super::scheduled_encode::{encode_scheduled, encode_scheduled_on, OnThisThread};
    use futures::future::BoxFuture;
    use image::RgbaImage;
    use std::sync::{Arc, PoisonError, RwLock};
    use std::time::{Duration, Instant};
    use xearthlayer::dds::compute::{Decision, Outcome};
    use xearthlayer::dds::gpu_channel::{
        BlockingWork, GpuLane, TileEnd, TileForGpu, MISSES_BEFORE_FAILED, TILE_DEADLINE,
    };
    use xearthlayer::dds::gpu_health::{device_lost, SharedGpuHealth};
    use xearthlayer::dds::gpu_stats::GpuSample;
    use xearthlayer::dds::units::ComputeUnits;
    use xearthlayer::dds::{layout, Bc1Kernel, DdsEncoder, DdsError, DdsFormat, IspcCompressor};
    use xearthlayer::metrics::LatencySummary;

    /// Read current process RSS from /proc/self/status (Linux only).
    fn rss_mb() -> f64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmRSS:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse::<f64>().ok())
            })
            .map(|kb| kb / 1024.0)
            .unwrap_or(0.0)
    }

    fn env_or<T: std::str::FromStr>(key: &str, default: T) -> T {
        std::env::var(key)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    fn gpu_device() -> String {
        std::env::var("XEL_TEST_GPU_DEVICE").unwrap_or_else(|_| "integrated".to_string())
    }

    fn image_size() -> u32 {
        env_or("GPU_STRESS_IMAGE_SIZE", 4096)
    }

    fn levels(size: u32) -> usize {
        env_or(
            "GPU_STRESS_LEVELS",
            layout::full_chain_levels(size, size) as usize,
        )
    }

    /// A deterministic image with texture: smooth gradients under per-pixel
    /// noise, so neither encoder sees the flat blocks of an empty image.
    fn test_image(size: u32) -> RgbaImage {
        RgbaImage::from_fn(size, size, |x, y| {
            let mut h = (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                ^ (y as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
            h ^= h >> 29;
            h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            h ^= h >> 32;
            let noise = (h & 0x3F) as u32;
            let r = ((x * 255 / size) + noise).min(255) as u8;
            let g = ((y * 255 / size) + noise / 2).min(255) as u8;
            let b = (((x + y) * 127 / size) + (noise >> 1)).min(255) as u8;
            image::Rgba([r, g, b, 255])
        })
    }

    /// The DDS file of a `size` x `size` BC1 encode of `levels` levels, its
    /// header written: what the encoder hands the GPU to fill (#423).
    fn file(size: u32, levels: usize) -> Vec<u8> {
        use xearthlayer::dds::{layout, DdsHeader};
        let levels = levels as u32;
        let mut file = vec![0; layout::file_len(size, size, levels, DdsFormat::BC1)];
        file[..layout::HEADER_LEN]
            .copy_from_slice(&DdsHeader::new(size, size, levels, DdsFormat::BC1).to_bytes());
        file
    }

    /// One tile of `levels` levels sent on `lane`'s channel of the one unit
    /// of `units`, from the calling thread, which writes its level 0:
    /// the channel's one operation, blocking until the tile ends.
    fn send_on(
        units: &ComputeUnits,
        lane: GpuLane,
        image: RgbaImage,
        levels: usize,
    ) -> Result<TileEnd, DdsError> {
        let tile = TileForGpu {
            output: file(image.width(), levels),
            image,
            format: DdsFormat::BC1,
            mipmap_count: levels,
            reservation: None,
            in_depth: None,
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        let sent = pollster::block_on(units.gpus()[0].channel(lane).send_tile(
            tile,
            &cancel,
            &OnThisThread,
        ));
        match sent {
            Ok(end) => end,
            Err(never) => match never {},
        }
    }

    /// A tile the GPU encoded; one left to the CPU fails the test.
    fn encoded_on_the_gpu(end: Result<TileEnd, DdsError>, what: &str) {
        match end {
            Ok(TileEnd::Encoded(_)) => {}
            other => panic!("{what}: the GPU did not encode the tile: {other:?}"),
        }
    }

    fn ms(us: u64) -> f64 {
        us as f64 / 1000.0
    }

    fn stage_line(name: &str, s: Option<LatencySummary>) -> String {
        match s {
            Some(s) => format!(
                "  {name:<11} p50={:>8.2}ms p95={:>8.2}ms max={:>8.2}ms (n={})",
                ms(s.median_us),
                ms(s.p95_us),
                ms(s.max_us),
                s.count
            ),
            None => format!("  {name:<11} -"),
        }
    }

    fn print_sample(title: &str, s: &GpuSample) {
        eprintln!(
            "{title}: tiles={} (unsampled {}) failed={} fallback={} depth_now={} depth_max={} \
             kernel timing: {}",
            s.tiles(),
            s.unsampled,
            s.failed,
            s.fallback,
            s.depth_now,
            s.depth_max,
            s.kernel_timing()
        );
        for (name, stage) in [
            ("queue_wait", s.queue_wait),
            ("upload", s.upload),
            ("gpu", s.gpu),
            ("gpu_mips", s.gpu_mips),
            ("gpu_kernel", s.gpu_kernel),
            ("readback", s.readback),
            ("process", s.process),
            ("total", s.total),
        ] {
            eprintln!("{}", stage_line(name, stage));
        }
    }

    fn summary_of(us: Vec<u64>) -> Option<LatencySummary> {
        let mut w = xearthlayer::metrics::LatencyWindow::default();
        for u in us {
            w.record(u);
        }
        w.take()
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn stress_test_gpu_pipeline_with_idle_gaps() {
        let duration = Duration::from_secs(env_or("GPU_STRESS_DURATION_SECS", 120));
        let burst_size: usize = env_or("GPU_STRESS_BURST_SIZE", 15);
        let idle_ms: u64 = env_or("GPU_STRESS_IDLE_MS", 3000);
        let singles: usize = env_or("GPU_STRESS_SINGLES", 10);
        let image_size = image_size();
        let levels = levels(image_size);
        let device = gpu_device();

        // The start trial keeps the faster kernel, as in a session. Only a
        // host with no adapter for the suite skips: an adapter that cannot
        // be opened, a failed start trial and a unit not ready in time fail
        // the test.
        let health = SharedGpuHealth::new();
        let gpu = match SuiteGpu::select(&device) {
            Ok(gpu) => gpu,
            Err(e) => {
                eprintln!("Skipping stress test: {e}");
                return;
            }
        };
        let (device, queue) = gpu.open(&health).expect("the GPU opens");
        let (units, mut worker) = start_unit(&gpu, device, queue, health.clone(), image_size, None)
            .expect("the GPU unit starts");
        let unit = &units.gpus()[0];

        // Each burst goes on the prefetch lane, whose tiles wait for an
        // upload slot however long, so every one is the GPU's. The worker
        // never has two prefetch tiles in flight, so the burst's last tile
        // goes on the demand lane: the worker normally begins it beside a
        // prefetch tile, so the bursts keep using both resource sets
        // (#425); the sends are not ordered, so a single burst may miss the
        // overlap. The stages reported are the prefetch lane's.
        let demand = unit.channel(GpuLane::Demand);
        let channel = unit.channel(GpuLane::Prefetch);
        let stats = Arc::clone(channel.stats());
        let source = Arc::new(test_image(image_size));
        let initial_rss = rss_mb();

        eprintln!(
            "GPU stress test: adapter={}, duration={duration:?}, burst_size={burst_size}, \
             idle_ms={idle_ms}, image_size={image_size}x{image_size}, levels={levels}, \
             initial_rss={initial_rss:.1}MB",
            unit.adapter
        );

        // One tile sent from a blocking thread, which writes its level 0.
        let lone = |what: &'static str| {
            let units = Arc::clone(&units);
            let img = (*source).clone();
            async move {
                let end = tokio::task::spawn_blocking(move || {
                    send_on(&units, GpuLane::Prefetch, img, levels)
                })
                .await
                .unwrap();
                encoded_on_the_gpu(end, what);
            }
        };

        // One tile to warm the pipeline (shader compilation, first
        // allocations), not counted.
        lone("warm-up tile").await;
        let _ = stats.take_sample();

        // Lone tiles: nothing else in the channel.
        for _ in 0..singles {
            lone("lone tile").await;
        }
        if let Some(s) = stats.take_sample() {
            print_sample("Lone tiles", &s);
        }

        let start = Instant::now();
        let mut total_requests = 0u64;
        let mut total_successes = 0u64;
        let mut total_failures = 0u64;
        // Tiles left to the CPU. The queue-age valve judges the demand
        // lane only, so at most the burst's one demand tile comes back,
        // when it waited past the deadline for its slot or in the queue.
        // Reported, never a failure.
        let mut total_handed_back = 0u64;
        let mut burst_count = 0u64;
        let mut all_latencies_ms: Vec<f64> = Vec::new();
        let mut burst_tiles = 0usize;
        let mut burst_wall = Duration::ZERO;
        let mut depth_left_after_bursts = 0u64;

        while start.elapsed() < duration {
            burst_count += 1;
            eprintln!(
                "Burst {burst_count}: submitting {burst_size} requests \
                 (elapsed: {:.1}s, ok={total_successes}, err={total_failures}, \
                 rss={:.1}MB)",
                start.elapsed().as_secs_f64(),
                rss_mb()
            );

            // The images are cloned before the burst starts, so the clone
            // is not part of any request's time.
            let images: Vec<RgbaImage> = (0..burst_size).map(|_| (*source).clone()).collect();
            let burst_start = Instant::now();

            // Submit burst of concurrent requests
            let mut handles = Vec::with_capacity(burst_size);
            for (i, img) in images.into_iter().enumerate() {
                let lane = if i + 1 == burst_size {
                    GpuLane::Demand
                } else {
                    GpuLane::Prefetch
                };
                let units = Arc::clone(&units);
                handles.push(tokio::task::spawn_blocking(move || {
                    let t = Instant::now();
                    let result = send_on(&units, lane, img, levels);
                    (result, t.elapsed())
                }));
            }

            // Collect results; the 60 s timeout only guards a deadlock.
            let mut burst_latencies = Vec::new();
            let mut answered = 0usize;
            for handle in handles {
                total_requests += 1;
                match tokio::time::timeout(Duration::from_secs(60), handle).await {
                    Ok(Ok((Ok(TileEnd::Encoded(_data)), elapsed))) => {
                        total_successes += 1;
                        answered += 1;
                        burst_latencies.push(elapsed.as_secs_f64() * 1000.0);
                    }
                    Ok(Ok((Ok(TileEnd::Cpu { why, .. }), _))) => {
                        total_handed_back += 1;
                        answered += 1;
                        eprintln!("  Left to the CPU: {why:?}");
                    }
                    Ok(Ok((Ok(TileEnd::Cancelled | TileEnd::CancelledAfterStart { .. }), _))) => {
                        total_failures += 1;
                        eprintln!("  Cancelled, though nothing cancels these tiles");
                    }
                    Ok(Ok((Ok(TileEnd::Rebuild { why }), _))) => {
                        total_failures += 1;
                        eprintln!("  The GPU failed the tile: {why}");
                    }
                    Ok(Ok((Err(e), _))) => {
                        total_failures += 1;
                        eprintln!("  Compression error: {e}");
                    }
                    Ok(Err(e)) => {
                        total_failures += 1;
                        eprintln!("  Task panic: {e}");
                    }
                    Err(_) => {
                        total_failures += 1;
                        eprintln!("  TIMEOUT: request hung for 60s — possible deadlock");
                    }
                }
            }
            let wall = burst_start.elapsed();
            burst_wall += wall;
            burst_tiles += burst_latencies.len();

            // Report burst latency stats
            if !burst_latencies.is_empty() {
                burst_latencies.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let min = burst_latencies[0];
                let max = burst_latencies[burst_latencies.len() - 1];
                let avg: f64 = burst_latencies.iter().sum::<f64>() / burst_latencies.len() as f64;
                let p99_idx = ((burst_latencies.len() as f64) * 0.99) as usize;
                let p99 = burst_latencies[p99_idx.min(burst_latencies.len() - 1)];
                eprintln!(
                    "  Latency: min={min:.1}ms avg={avg:.1}ms p99={p99:.1}ms \
                     max={max:.1}ms | burst_wall={:.1}ms | {:.2} tiles/s",
                    wall.as_secs_f64() * 1000.0,
                    burst_latencies.len() as f64 / wall.as_secs_f64()
                );
                all_latencies_ms.extend_from_slice(&burst_latencies);
            }
            // A burst whose callers all returned leaves the channel empty.
            // Checked at the end, after the failure summary: a caller that
            // timed out is still counted in the depth.
            let depth = stats.depth() + demand.stats().depth();
            if answered == burst_size && depth != 0 {
                eprintln!("  Depth {depth} after a complete burst");
                depth_left_after_bursts += 1;
            }

            // Check worker is still alive
            if worker.is_finished() {
                eprintln!("FATAL: GPU worker died after burst {burst_count}");
                break;
            }

            // Idle gap (simulates cruise period)
            if start.elapsed() + Duration::from_millis(idle_ms) < duration {
                eprintln!("  Idle for {idle_ms}ms...");
                tokio::time::sleep(Duration::from_millis(idle_ms)).await;
            }
        }

        let final_rss = rss_mb();
        eprintln!("\n=== GPU Stress Test Results ===");
        eprintln!("Adapter:      {}", unit.adapter);
        eprintln!("Duration:     {:.1}s", start.elapsed().as_secs_f64());
        eprintln!("Bursts:       {burst_count}");
        eprintln!("Requests:     {total_requests}");
        eprintln!("Successes:    {total_successes}");
        eprintln!("Failures:     {total_failures}");
        eprintln!("Handed back:  {total_handed_back}");
        eprintln!("Worker alive: {}", !worker.is_finished());
        eprintln!(
            "RSS:          {initial_rss:.1}MB → {final_rss:.1}MB (delta: {:.1}MB)",
            final_rss - initial_rss
        );
        if !burst_wall.is_zero() {
            eprintln!(
                "Throughput:   {:.2} tiles/s under bursts",
                burst_tiles as f64 / burst_wall.as_secs_f64()
            );
        }

        if !all_latencies_ms.is_empty() {
            all_latencies_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let avg: f64 = all_latencies_ms.iter().sum::<f64>() / all_latencies_ms.len() as f64;
            let p50 = all_latencies_ms[all_latencies_ms.len() / 2];
            let p99_idx = ((all_latencies_ms.len() as f64) * 0.99) as usize;
            let p99 = all_latencies_ms[p99_idx.min(all_latencies_ms.len() - 1)];
            eprintln!("Latency:      avg={avg:.1}ms p50={p50:.1}ms p99={p99:.1}ms");
        }
        if let Some(s) = stats.take_sample() {
            print_sample("Burst tiles", &s);
        }

        assert_eq!(
            total_failures, 0,
            "Expected zero failures, got {total_failures} out of {total_requests}"
        );
        assert!(
            !worker.is_finished(),
            "GPU worker should still be alive after stress test (health: {:?}; it fails \
             only on a panic, a lost device, or {MISSES_BEFORE_FAILED} tiles in a row past \
             the {TILE_DEADLINE:?} deadline)",
            channel.health().health()
        );
        assert_eq!(
            depth_left_after_bursts, 0,
            "every complete burst must leave the queue depth at zero"
        );
        // The worker's thread is not the runtime's: end it before the
        // process does, so the driver is not torn down under it.
        worker.stop(std::time::Duration::from_secs(10)).await;
    }

    /// The same tile through ISPC on this machine, for comparison: the full
    /// `DdsEncoder` (CPU mip chain and BC1), one tile at a time on one
    /// thread, then a burst of `GPU_STRESS_BURST_SIZE` tiles at once on the
    /// blocking pool.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn ispc_reference_on_the_same_tile() {
        let burst_size: usize = env_or("GPU_STRESS_BURST_SIZE", 15);
        let singles: usize = env_or("GPU_STRESS_SINGLES", 10);
        let image_size = image_size();
        let levels = levels(image_size);
        let encoder = Arc::new(
            DdsEncoder::new(DdsFormat::BC1)
                .with_compressor(Arc::new(IspcCompressor))
                .with_mipmap_count(levels),
        );
        let source = Arc::new(test_image(image_size));

        let encode = |encoder: &DdsEncoder, img: RgbaImage| {
            let t = Instant::now();
            encoder.encode(img).expect("ISPC encode");
            t.elapsed().as_micros() as u64
        };

        // Warm-up, then lone tiles.
        encode(&encoder, (*source).clone());
        let mut lone = Vec::new();
        for _ in 0..singles {
            lone.push(encode(&encoder, (*source).clone()));
        }
        eprintln!("ISPC {image_size}x{image_size}, {levels} levels");
        eprintln!("{}", stage_line("lone tile", summary_of(lone)));

        let images: Vec<RgbaImage> = (0..burst_size).map(|_| (*source).clone()).collect();
        let start = Instant::now();
        let handles: Vec<_> = images
            .into_iter()
            .map(|img| {
                let enc = Arc::clone(&encoder);
                tokio::task::spawn_blocking(move || encode(&enc, img))
            })
            .collect();
        let mut burst = Vec::new();
        for h in handles {
            burst.push(h.await.unwrap());
        }
        let wall = start.elapsed();
        eprintln!("{}", stage_line("burst tile", summary_of(burst)));
        eprintln!(
            "  burst of {burst_size}: wall={:.1}ms, {:.2} tiles/s on {} threads",
            wall.as_secs_f64() * 1000.0,
            burst_size as f64 / wall.as_secs_f64(),
            std::thread::available_parallelism().map_or(0, |n| n.get())
        );
    }

    /// The calling thread as a GPU channel's port for its caller's CPU work,
    /// as [`OnThisThread`], each write of level 0 under the gate's read
    /// lock: whoever holds its write lock knows that no caller is writing
    /// an upload slot, and that none starts.
    struct WritesGated(Arc<RwLock<()>>);

    impl BlockingWork for WritesGated {
        type Error = std::convert::Infallible;

        fn run<R>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> BoxFuture<'static, Result<R, Self::Error>>
        where
            R: Send + 'static,
        {
            let _writing = self.0.read().unwrap_or_else(PoisonError::into_inner);
            Box::pin(std::future::ready(Ok(work())))
        }
    }

    /// How long the device-loss test waits for the worker to free the
    /// destroyed device's buffers, or to end, before it polls the device
    /// itself: past [`TILE_DEADLINE`], by when the worker has polled for
    /// every tile it submitted before the destroy, or given it up.
    const RELEASE_WAIT: Duration = TILE_DEADLINE.saturating_add(Duration::from_secs(1));

    /// Device loss in the middle of a burst (#420): the device is destroyed
    /// with `Device::destroy` once two tiles have come back. Reports how
    /// every tile of the burst ended (GPU, fallback, failed), the health,
    /// and how the tiles after the burst are encoded, and asserts the run
    /// ends in CPU encodes byte for byte the ISPC encode rather than failed
    /// tiles.
    ///
    /// The destroy is not what a session sees of a lost device, in one
    /// respect this test has to allow for. wgpu frees every buffer of a
    /// destroyed or lost device, mapped or not, in the first poll that finds
    /// the device idle (wgpu-core 30, `Device::maintain`), under a caller
    /// still copying its level 0 into an upload slot: a fault in that
    /// caller, seen two runs in six on an RTX 5090 and never on a slower
    /// integrated GPU. In a session a device is lost only inside one of the
    /// worker's own calls, which fails the GPU before it returns, and the
    /// worker then polls again only with both slots in its own hands
    /// (`WgpuUploadTarget`); a destroy from another thread says nothing to
    /// the worker, which goes on polling. So the callers here write under a
    /// gate ([`WritesGated`]) that the destroy holds until no poll can free
    /// a buffer under a writer any more:
    ///
    /// - the worker's poll for a tile in flight has freed them (the
    ///   device-lost callback, reason `Destroyed`, follows it), and a
    ///   caller that writes after that is refused; or
    /// - the worker has ended, failed by what the destroyed device did to
    ///   its tiles: it was the device's only poller, so the buffers stay
    ///   mapped, and a caller that writes after that finds its request
    ///   handed back; or
    /// - neither within [`RELEASE_WAIT`], when the worker has no tile left
    ///   to read back, and a poll of this test's own frees them.
    ///
    /// `Destroyed` is the one device-lost reason that does not fail the
    /// health (it follows only an explicit `destroy`, which XEarthLayer never
    /// calls), so what turns the encoder over here is what the destroyed
    /// device does to the unit: a tile that fails on it in time is a miss,
    /// and `MISSES_BEFORE_FAILED` in a row fail the GPU (measured on Vulkan,
    /// wgpu 30, with the worker writing level 0: every submission is
    /// refused and `poll` fails at once with `WrongSubmissionIndex`, no
    /// panic and no hang); with upload slots (#486) the GPU also fails as
    /// soon as a slot cannot be written, or cannot be made again after a
    /// failed tile. A tile that fails on the device is lost; a tile whose
    /// slot could not be written is encoded on the CPU; and once the GPU is
    /// failed the scheduler sends it no tile.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn device_destroyed_mid_burst_ends_in_fallback_encodes() {
        use xearthlayer::dds::gpu_health::SharedGpuHealth;

        // The device is destroyed once two tiles are back; the tile in
        // progress then may still succeed, and MISSES_BEFORE_FAILED more
        // must fail on the destroyed device to fail the GPU.
        let min_burst = 3 + MISSES_BEFORE_FAILED as usize;
        let requested: usize = env_or("GPU_STRESS_BURST_SIZE", 15);
        let burst_size = if requested < min_burst {
            eprintln!(
                "GPU_STRESS_BURST_SIZE={requested} is below the {min_burst} tiles this test \
                 needs (2 before the destroy, 1 in progress, {MISSES_BEFORE_FAILED} to fail \
                 the GPU); using {min_burst}"
            );
            min_burst
        } else {
            requested
        };
        let image_size = image_size();
        let levels = levels(image_size);
        let health = SharedGpuHealth::new();
        // The default kernel, named: no start trial, so the burst is the
        // unit's first work. Only a host with no adapter for the suite
        // skips: an adapter that cannot be opened and a unit that does not
        // start fail the test.
        let gpu = match SuiteGpu::select(&gpu_device()) {
            Ok(gpu) => gpu,
            Err(e) => {
                eprintln!("Skipping: no usable GPU ({e})");
                return;
            }
        };
        let (device, queue) = gpu.open(&health).expect("the GPU opens");
        let killer = device.clone();
        // The device-lost callback `create_gpu_device` registered, and a
        // signal: wgpu calls it for the destroy once the poll that found
        // the device idle has freed its buffers.
        let (freed_tx, freed_rx) = std::sync::mpsc::channel::<()>();
        let lost = health.clone();
        killer.set_device_lost_callback(move |reason, message| {
            device_lost(&lost, reason, &message);
            let _ = freed_tx.send(());
        });
        let (units, worker) = start_unit(
            &gpu,
            device,
            queue,
            health.clone(),
            image_size,
            Some(Bc1Kernel::default()),
        )
        .expect("the GPU unit starts");
        // Shared with the thread that destroys the device, which asks
        // whether the worker has ended.
        let worker = Arc::new(std::sync::Mutex::new(worker));
        let channel = units.gpus()[0].channel(GpuLane::Demand);
        let encoder = Arc::new(
            DdsEncoder::new(DdsFormat::BC1)
                .with_compressor(Arc::new(IspcCompressor))
                .with_scheduler(Arc::clone(&units), GpuLane::Demand)
                .with_mipmap_count(levels),
        );
        // One tile through the encoder, from a blocking thread, which
        // writes its level 0: for the tiles after the destroy, when no poll
        // frees a buffer any more.
        let encode = |encoder: &Arc<DdsEncoder>, image: RgbaImage| {
            let encoder = Arc::clone(encoder);
            tokio::task::spawn_blocking(move || {
                pollster::block_on(encode_scheduled(&encoder, image))
            })
        };
        let source = Arc::new(test_image(image_size));
        let expected = DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(IspcCompressor))
            .with_mipmap_count(levels)
            .encode((*source).clone())
            .unwrap();
        eprintln!(
            "Device loss: adapter={}, burst={burst_size}, {image_size}x{image_size}, {levels} levels",
            units.gpus()[0].adapter
        );

        let gate = Arc::new(RwLock::new(()));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let start = Instant::now();
        let handles: Vec<_> = (0..burst_size)
            .map(|_| {
                let enc = Arc::clone(&encoder);
                let img = (*source).clone();
                let done = done_tx.clone();
                let writes = WritesGated(Arc::clone(&gate));
                tokio::task::spawn_blocking(move || {
                    let r = pollster::block_on(encode_scheduled_on(&enc, img, &writes));
                    let _ = done.send(());
                    r
                })
            })
            .collect();
        let asked = Arc::clone(&worker);
        let (destroyed_at, freed) = tokio::task::spawn_blocking(move || {
            for _ in 0..2 {
                let _ = done_rx.recv();
            }
            // No caller is writing an upload slot from here until no poll
            // can free the destroyed device's buffers under one.
            let _no_writer = gate.write().unwrap_or_else(PoisonError::into_inner);
            killer.destroy();
            let destroyed_at = Instant::now();
            let worker_ended = || {
                asked
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_finished()
            };
            let freed = loop {
                if freed_rx.recv_timeout(Duration::from_millis(10)).is_ok() {
                    break "its buffers were freed by the worker's poll";
                }
                if worker_ended() {
                    break "the worker ended before a poll freed its buffers";
                }
                if destroyed_at.elapsed() < RELEASE_WAIT {
                    continue;
                }
                // The worker has no tile left to read back: this poll
                // frees the buffers, unless the worker ended meanwhile and
                // took the device's queue with it.
                killer
                    .poll(wgpu::PollType::Wait {
                        submission_index: None,
                        timeout: Some(Duration::from_secs(30)),
                    })
                    .expect("the destroyed device goes idle");
                if freed_rx.try_recv().is_ok() {
                    break "its buffers were freed by this test's poll";
                }
                assert!(
                    worker_ended(),
                    "a poll of the destroyed, idle device freed no buffer, and its worker runs"
                );
                break "the worker ended before a poll freed its buffers";
            };
            (destroyed_at, freed)
        })
        .await
        .unwrap();
        let mut worker = Arc::try_unwrap(worker)
            .unwrap_or_else(|_| panic!("the destroying thread has ended"))
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        eprintln!(
            "  destroyed the device at {:.1} ms; {freed}",
            (destroyed_at - start).as_secs_f64() * 1000.0
        );

        let (mut ok, mut same, mut failed) = (0, 0, 0);
        for h in handles {
            match tokio::time::timeout(Duration::from_secs(60), h).await {
                Ok(Ok(Ok(dds))) => {
                    ok += 1;
                    same += usize::from(dds == expected);
                }
                Ok(Ok(Err(e))) => {
                    failed += 1;
                    eprintln!("  failed: {e}");
                }
                other => panic!("a caller hung or panicked: {other:?}"),
            }
        }
        let burst = channel.stats().take_sample().unwrap_or_default();
        eprintln!(
            "  burst: ok={ok} (ISPC-identical {same}) failed={failed}; GPU tiles={} \
             fallback={} failed={}; health={:?}; worker ended={}",
            burst.tiles(),
            burst.fallback,
            burst.failed,
            health.health(),
            worker.is_finished()
        );

        // How many of the burst's tiles reached the destroyed device
        // depends on the GPU's speed: on a slow one the queue-age valve
        // hands the last ones back before the destroy. Tiles one at a time
        // reach it until it fails the GPU. One that fails on the device is
        // lost, as the burst's would have been; one whose slot could not be
        // written fails the GPU and is encoded on the CPU.
        let mut extra_failed = 0;
        while !health.is_failed() && extra_failed < MISSES_BEFORE_FAILED {
            match encode(&encoder, (*source).clone()).await.unwrap() {
                Ok(dds) => assert!(
                    health.is_failed() && dds == expected,
                    "a tile after the destroy was encoded (ISPC-identical: {}) while the \
                     GPU is not failed",
                    dds == expected
                ),
                Err(e) => {
                    extra_failed += 1;
                    eprintln!("  one at a time, failed on the destroyed device: {e}");
                }
            }
        }
        assert!(
            health.is_failed(),
            "the destroyed device did not fail the GPU (burst ok={ok}, failed={failed}; \
             {extra_failed} more failed one at a time)"
        );
        let _ = channel.stats().take_sample();

        // After the burst: every tile must be encoded, on the CPU, and none
        // goes to the failed GPU: the scheduler decides on the CPU.
        let mut after_failed = 0;
        for i in 0..5 {
            match encode(&encoder, (*source).clone()).await.unwrap() {
                Ok(dds) => assert!(dds == expected, "tile {i} after the burst: bytes"),
                Err(e) => {
                    after_failed += 1;
                    eprintln!("  after the burst, tile {i} failed: {e}");
                }
            }
        }
        let after = channel.stats().take_sample().unwrap_or_default();
        eprintln!(
            "  after: GPU tiles={} fallback={} failed={}; health={:?}",
            after.tiles(),
            after.fallback,
            after.failed,
            health.health()
        );
        assert!(health.is_failed(), "the GPU is failed for the session");
        assert_eq!(after_failed, 0, "the run ends in CPU encodes");
        assert_eq!(
            (after.tiles(), after.failed),
            (0, 0),
            "no later tile reaches the failed GPU"
        );
        assert!(
            matches!(
                units.scheduler().decide(GpuLane::Demand),
                Decision::Cpu(Outcome::CpuFallback)
            ),
            "every later tile is the CPU's, after the GPU's failure"
        );
        worker.stop(std::time::Duration::from_secs(10)).await;
    }
}
