//! Shared helpers of the GPU measurement tests (#476): `gpu_calibration`,
//! `gpu_bc1_kernels` and `gpu_mip_prototype`. Every test using them is
//! `#[ignore]`d: they need a GPU, take seconds to minutes, and report
//! figures rather than assert speeds.
//!
//! Environment variables, read by these tests only, never by the library:
//!
//! - `XEL_BENCH_GPUS`: the adapters to measure, comma-separated, each as
//!   an entry of `gpu.devices` takes it (`integrated`, `discrete`, or the
//!   name or part of it). Default `integrated,discrete`; an adapter the host
//!   lacks is skipped with a note.
//! - `XEL_BENCH_CHUNKS` and `XEL_BENCH_TILE`: a real ortho tile to measure
//!   on besides the synthetic one, from a chunk cache directory (a region
//!   directory such as `.../Apple Maps/chunks/+37-123`) and the tile's
//!   name in it (`12_1583_655`). The 256 chunk files are only read.
//!
//! Some helpers are used by one test binary only, hence the `dead_code`
//! allowance on the module where it is included.

use std::time::{Duration, Instant};

use image::RgbaImage;
use xearthlayer::dds::gpu_timestamps::KernelTimer;

/// The synthetic tile and the median live in the library now (#477), where
/// the start trial uses them; re-exported so the measurement tests read as
/// before.
pub use xearthlayer::dds::calibration::{median, synthetic_ortho};

/// The adapters to measure (`XEL_BENCH_GPUS`).
pub fn gpu_selectors() -> Vec<String> {
    std::env::var("XEL_BENCH_GPUS")
        .unwrap_or_else(|_| "integrated,discrete".to_string())
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// An integer from the environment, or `default`.
pub fn env_or<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

// =============================================================================
// Labels: every figure is printed with the machine, adapter, driver and build
// =============================================================================

/// The CPU model, its threads, the operating system and its version, and
/// the build profile.
pub fn machine_label() -> String {
    let threads = std::thread::available_parallelism().map_or(0, |n| n.get());
    let profile = if cfg!(debug_assertions) {
        "DEBUG build (figures meaningless)"
    } else {
        "release build"
    };
    let commit = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "?".to_string());
    format!(
        "{}, {threads} threads, {}, xearthlayer {} at {commit}, {profile}",
        cpu_model().unwrap_or_else(|| std::env::consts::ARCH.to_string()),
        os_label(),
        env!("CARGO_PKG_VERSION")
    )
}

/// A command's trimmed standard output, when it ran and succeeded.
fn command_output(program: &str, args: &[&str]) -> Option<String> {
    std::process::Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The CPU's model name: `/proc/cpuinfo` on Linux, `sysctl` on macOS.
fn cpu_model() -> Option<String> {
    if cfg!(target_os = "macos") {
        return command_output("sysctl", &["-n", "machdep.cpu.brand_string"]);
    }
    std::fs::read_to_string("/proc/cpuinfo").ok().and_then(|s| {
        s.lines()
            .find(|l| l.starts_with("model name"))
            .and_then(|l| l.split(':').nth(1))
            .map(|s| s.trim().to_string())
    })
}

/// The operating system and, where cheaply known, its version: the kernel
/// release on Linux, the product version on macOS.
fn os_label() -> String {
    let (name, version) = match std::env::consts::OS {
        "linux" => (
            "Linux",
            std::fs::read_to_string("/proc/sys/kernel/osrelease")
                .ok()
                .map(|s| s.trim().to_string()),
        ),
        "macos" => ("macOS", command_output("sw_vers", &["-productVersion"])),
        other => (other, None),
    };
    match version {
        Some(v) => format!("{name} {v}"),
        None => name.to_string(),
    }
}

/// The adapter's name, kind, backend and driver.
pub fn adapter_label(info: &wgpu::AdapterInfo) -> String {
    format!(
        "{} ({:?}, {:?}, driver {} {})",
        info.name, info.device_type, info.backend, info.driver, info.driver_info
    )
}

/// The adapter `selector` names, as an entry of `gpu.devices` would pick it.
pub fn adapter_info(selector: &str) -> Option<wgpu::AdapterInfo> {
    let adapters = xearthlayer::system::enumerate_gpus_raw();
    xearthlayer::system::find_gpu(&adapters, selector)
        .ok()
        .map(wgpu::Adapter::get_info)
}

/// The NVIDIA GPU's performance state, memory clock, temperature and
/// power, when `nvidia-smi` is installed: the laptop's driver drops the
/// discrete GPU to low power states between bursts (#419), which changes
/// every figure, so the harnesses print it around each phase.
pub fn nvidia_state() -> Option<String> {
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=pstate,clocks.mem,clocks.sm,temperature.gpu,power.draw",
            "--format=csv,noheader",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// =============================================================================
// Test images
// =============================================================================

/// The real tile `XEL_BENCH_TILE` from the chunk directory
/// `XEL_BENCH_CHUNKS`, assembled from its 256 JPEG chunks, which are only
/// read; `None` when either is unset or a chunk is missing or not 256 x 256.
pub fn real_tile() -> Option<(String, RgbaImage)> {
    let dir = std::path::PathBuf::from(std::env::var("XEL_BENCH_CHUNKS").ok()?);
    let tile = std::env::var("XEL_BENCH_TILE").ok()?;
    let mut img = RgbaImage::new(4096, 4096);
    for row in 0..16u32 {
        for col in 0..16u32 {
            let path = dir.join(format!("chunk_{tile}_{row}_{col}.cache"));
            let bytes = std::fs::read(&path)
                .map_err(|e| eprintln!("real tile: {}: {e}", path.display()))
                .ok()?;
            let chunk = image::load_from_memory(&bytes)
                .map_err(|e| eprintln!("real tile: {} does not decode: {e}", path.display()))
                .ok()?
                .to_rgba8();
            if chunk.dimensions() != (256, 256) {
                eprintln!("real tile: {} is not 256x256", path.display());
                return None;
            }
            image::imageops::replace(&mut img, &chunk, i64::from(col * 256), i64::from(row * 256));
        }
    }
    Some((format!("real tile {tile}"), img))
}

/// The images to measure on: the synthetic ortho tile, and the real tile
/// when one is named.
pub fn test_images() -> Vec<(String, RgbaImage)> {
    let mut images = vec![("synthetic ortho".to_string(), synthetic_ortho(4096))];
    images.extend(real_tile());
    images
}

/// `image` padded to whole 4 x 4 blocks by repeating its last column and
/// row, as the production GPU path pads the 2 x 2 and 1 x 1 levels.
pub fn pad_to_blocks(image: &RgbaImage) -> RgbaImage {
    let (w, h) = image.dimensions();
    let (pw, ph) = (w.div_ceil(4) * 4, h.div_ceil(4) * 4);
    if (pw, ph) == (w, h) {
        return image.clone();
    }
    RgbaImage::from_fn(pw, ph, |x, y| *image.get_pixel(x.min(w - 1), y.min(h - 1)))
}

// =============================================================================
// BC1: decode, quality, ISPC
// =============================================================================

/// The BC1 blocks of a `width` x `height` image (whole blocks), decoded.
pub fn decode_bc1(blocks: &[u8], width: u32, height: u32) -> RgbaImage {
    let bw = width.div_ceil(4) as usize;
    let mut out = RgbaImage::new(width, height);
    let mut rgba = [0u8; 64];
    for (i, block) in blocks.chunks_exact(8).enumerate() {
        bcdec_rs::bc1(block, &mut rgba, 16);
        let (bx, by) = ((i % bw) as u32 * 4, (i / bw) as u32 * 4);
        for py in 0..4 {
            for px in 0..4 {
                let (x, y) = (bx + px, by + py);
                if x < width && y < height {
                    let at = (py * 16 + px * 4) as usize;
                    out.put_pixel(x, y, image::Rgba(rgba[at..at + 4].try_into().unwrap()));
                }
            }
        }
    }
    out
}

/// Root-mean-square error and PSNR (dB) of `decoded` against `source`, over
/// R, G and B.
pub fn rgb_error(source: &RgbaImage, decoded: &RgbaImage) -> (f64, f64) {
    assert_eq!(source.dimensions(), decoded.dimensions());
    let mut sum = 0u64;
    for (a, b) in source
        .as_raw()
        .chunks_exact(4)
        .zip(decoded.as_raw().chunks_exact(4))
    {
        for c in 0..3 {
            let d = i64::from(a[c]) - i64::from(b[c]);
            sum += (d * d) as u64;
        }
    }
    let mse = sum as f64 / (f64::from(source.width()) * f64::from(source.height()) * 3.0);
    let psnr = if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    };
    (mse.sqrt(), psnr)
}

/// ISPC's BC1 of `image` (whole blocks) on the calling thread.
pub fn ispc_bc1(image: &RgbaImage) -> Vec<u8> {
    intel_tex_2::bc1::compress_blocks(&intel_tex_2::RgbaSurface {
        data: image.as_raw(),
        width: image.width(),
        height: image.height(),
        stride: image.width() * 4,
    })
}

/// ISPC's BC1 of `image` on `pool`, in strips of 64 rows: the same bytes as
/// [`ispc_bc1`], since BC1 blocks are independent.
pub fn ispc_bc1_parallel(image: &RgbaImage, pool: &rayon::ThreadPool) -> Vec<u8> {
    use rayon::prelude::*;
    const STRIP: u32 = 64;
    let (w, h) = image.dimensions();
    let mut out = vec![0u8; (w / 4 * (h / 4) * 8) as usize];
    let strip_out = (w / 4 * (STRIP / 4) * 8) as usize;
    let strip_in = (w * 4 * STRIP) as usize;
    pool.install(|| {
        out.par_chunks_mut(strip_out)
            .zip(image.as_raw().par_chunks(strip_in))
            .for_each(|(o, src)| {
                intel_tex_2::bc1::compress_blocks_into(
                    &intel_tex_2::RgbaSurface {
                        data: src,
                        width: w,
                        height: (src.len() / (w as usize * 4)) as u32,
                        stride: w * 4,
                    },
                    o,
                );
            });
    });
    out
}

/// The CPU the one-thread ISPC measurements run on (`XEL_BENCH_PIN_CPU`,
/// default 1; `none` leaves them to the scheduler). Pinning keeps a
/// comparison on one core type: on a hybrid CPU (this laptop's Zen 5 and
/// Zen 5c cores, 5.2 and 3.3 GHz) the scheduler otherwise moves a thread
/// to a slow core when the fast ones are busy, which alone costs half again.
///
/// `None`, with a note, wherever a pin cannot hold: on an operating system
/// other than Linux (macOS has no CPU affinity), on a host or process with
/// one CPU, or when the CPU asked for is not in the process's affinity set.
pub fn pin_cpu() -> Option<usize> {
    let cpu = match std::env::var("XEL_BENCH_PIN_CPU") {
        Ok(v) if v == "none" => return None,
        Ok(v) => match v.parse() {
            Ok(cpu) => cpu,
            Err(_) => {
                eprintln!("Note: XEL_BENCH_PIN_CPU={v} is not a CPU number; not pinning");
                return None;
            }
        },
        Err(_) => 1,
    };
    let usable = pinnable(cpu);
    if let Err(why) = &usable {
        eprintln!(
            "Note: not pinning to CPU {cpu}: {why}; one-thread figures are left to the scheduler"
        );
    }
    usable.ok().map(|()| cpu)
}

/// Whether the calling thread could be pinned to `cpu`.
#[cfg(target_os = "linux")]
fn pinnable(cpu: usize) -> Result<(), String> {
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        return Err("the process has one CPU".to_string());
    }
    if cpu >= libc::CPU_SETSIZE as usize {
        return Err(format!("past the {} CPUs a set holds", libc::CPU_SETSIZE));
    }
    // SAFETY: a zeroed cpu_set_t is a valid empty set; sched_getaffinity
    // fills it for the calling thread (pid 0), and CPU_ISSET reads it with
    // `cpu` checked against CPU_SETSIZE above.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of_val(&set), &mut set) != 0 {
            return Err(format!(
                "reading the affinity set: {}",
                std::io::Error::last_os_error()
            ));
        }
        if !libc::CPU_ISSET(cpu, &set) {
            return Err("it is not in the process's affinity set".to_string());
        }
    }
    Ok(())
}

/// Whether the calling thread could be pinned to `cpu`: never, off Linux.
#[cfg(not(target_os = "linux"))]
fn pinnable(_cpu: usize) -> Result<(), String> {
    Err(format!(
        "CPU pinning is Linux only, not {}",
        std::env::consts::OS
    ))
}

/// Pins the calling thread to `cpu`.
#[cfg(target_os = "linux")]
fn pin_this_thread(cpu: usize) -> Result<(), String> {
    if cpu >= libc::CPU_SETSIZE as usize {
        return Err(format!("past the {} CPUs a set holds", libc::CPU_SETSIZE));
    }
    // SAFETY: a zeroed cpu_set_t is a valid empty set, `cpu` is checked
    // against CPU_SETSIZE above, and CPU_SET and sched_setaffinity only
    // touch the set and the calling thread (pid 0).
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
    }
    Ok(())
}

/// Pins the calling thread to `cpu`: never, off Linux.
#[cfg(not(target_os = "linux"))]
fn pin_this_thread(_cpu: usize) -> Result<(), String> {
    Err(format!(
        "CPU pinning is Linux only, not {}",
        std::env::consts::OS
    ))
}

/// Runs `f` on a thread of its own, pinned to `cpu` when given and the pin
/// holds (a note otherwise, and `f` runs unpinned), so that threads the
/// caller spawns later do not inherit the pin.
pub fn on_cpu<T: Send>(cpu: Option<usize>, f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                if let Some(cpu) = cpu {
                    if let Err(why) = pin_this_thread(cpu) {
                        eprintln!("Note: not pinned to CPU {cpu}: {why}; running unpinned");
                    }
                }
                f()
            })
            .join()
            .expect("the pinned thread")
    })
}

/// Milliseconds, for printing.
pub fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// The median wall time of `runs` calls of `f`, after one call not counted.
pub fn time_median(runs: usize, mut f: impl FnMut()) -> Duration {
    f();
    let mut samples: Vec<Duration> = (0..runs)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed()
        })
        .collect();
    median(&mut samples)
}

// =============================================================================
// GPU
// =============================================================================

/// A device on one adapter, with timestamp queries where it has them.
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub info: wgpu::AdapterInfo,
}

impl Gpu {
    /// The adapter `selector` names (as an entry of `gpu.devices`), its device
    /// requested with the features production requests: timestamp queries
    /// when the adapter has them. `None` when the host has no such adapter.
    pub fn open(selector: &str) -> Option<Self> {
        let adapters = xearthlayer::system::enumerate_gpus_raw();
        let adapter = xearthlayer::system::find_gpu(&adapters, selector).ok()?;
        let info = adapter.get_info();
        let required_features =
            xearthlayer::dds::gpu_timestamps::requested_features(adapter.features());
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("xel-bench"),
            required_features,
            ..Default::default()
        }))
        .ok()?;
        Some(Self {
            device,
            queue,
            info,
        })
    }

    /// Whether kernel time can be measured on the device: it has timestamp
    /// queries and a usable timestamp period, as production decides.
    pub fn has_timestamps(&self) -> bool {
        KernelTimer::available(&self.device, &self.queue)
    }

    /// `image` as a sampled RGBA8 texture, as the production path uploads
    /// a level.
    pub fn texture(&self, image: &RgbaImage) -> (wgpu::Texture, wgpu::TextureView) {
        let (w, h) = image.dimensions();
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bench-input"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.write_texture(&texture, image);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        (texture, view)
    }

    /// Queues `image` into `texture` (`queue.write_texture`).
    pub fn write_texture(&self, texture: &wgpu::Texture, image: &RgbaImage) {
        let (w, h) = image.dimensions();
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            image.as_raw(),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }

    /// A storage buffer of `size` bytes that can be copied from.
    pub fn storage(&self, label: &str, size: u64) -> wgpu::Buffer {
        self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    /// A uniform buffer holding `words`.
    pub fn uniform(&self, words: &[u32]) -> wgpu::Buffer {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bench-params"),
            size: bytes.len().max(16) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&buffer, 0, &bytes);
        buffer
    }

    /// Submits the queued work and waits for it: the wall time from the
    /// submit to the end of the wait.
    pub fn submit_wait(&self, encoder: wgpu::CommandEncoder) -> Duration {
        let t = Instant::now();
        let index = self.queue.submit(std::iter::once(encoder.finish()));
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: Some(Duration::from_secs(30)),
            })
            .expect("the GPU finishes within 30 s");
        t.elapsed()
    }

    /// The first `size` bytes of `buffer`, read back.
    pub fn read(&self, buffer: &wgpu::Buffer, size: u64) -> Vec<u8> {
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bench-readback"),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_buffer_to_buffer(buffer, 0, &staging, 0, size);
        let (tx, rx) = std::sync::mpsc::channel();
        let index = self.queue.submit(std::iter::once(encoder.finish()));
        staging
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |r| tx.send(r).unwrap());
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: Some(Duration::from_secs(30)),
            })
            .expect("the readback finishes");
        rx.recv().unwrap().expect("the readback maps");
        let data = staging.slice(..).get_mapped_range().unwrap().to_vec();
        staging.unmap();
        data
    }

    /// Records `passes` compute passes, each timed by timestamps, with
    /// `record` filling pass `i`; submits and waits. Returns each pass's
    /// kernel time and the wall time from submit to the end of the wait.
    ///
    /// The passes always run, so what they write is there to read back;
    /// the figures are `None`, with a note, when no timer can be built on
    /// the device (check [`has_timestamps`](Self::has_timestamps) first) or
    /// the timestamps came back unusable.
    pub fn timed_passes(
        &self,
        passes: u32,
        mut record: impl FnMut(&mut wgpu::ComputePass<'_>, u32),
    ) -> Option<(Vec<Duration>, Duration)> {
        let timer = KernelTimer::new(&self.device, &self.queue, passes);
        if timer.is_none() {
            eprintln!("  Note: no kernel timer for {passes} passes on this device; untimed");
        }
        let mut encoder = self.device.create_command_encoder(&Default::default());
        for i in 0..passes {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("bench-pass"),
                timestamp_writes: timer.as_ref().map(|t| t.pass_writes(i)),
            });
            record(&mut pass, i);
        }
        if let Some(timer) = &timer {
            timer.resolve(&mut encoder, passes);
        }
        let t = Instant::now();
        let index = self.queue.submit(std::iter::once(encoder.finish()));
        let mapped = timer.as_ref().map(|timer| timer.map(passes));
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: Some(Duration::from_secs(60)),
            })
            .expect("the GPU finishes within 60 s");
        let wall = t.elapsed();
        let (timer, mapped) = (timer?, mapped?);
        match timer.read(&mapped, passes) {
            Ok(kernels) => Some((kernels, wall)),
            Err(e) => {
                eprintln!("  Note: unusable timestamps ({e:?}); this run is not timed");
                None
            }
        }
    }
}

/// A compute pipeline for `entry` of `module`, its layout derived from the
/// shader.
pub fn pipeline(gpu: &Gpu, module: &wgpu::ShaderModule, entry: &str) -> wgpu::ComputePipeline {
    gpu.device
        .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(entry),
            layout: None,
            module,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache: None,
        })
}
