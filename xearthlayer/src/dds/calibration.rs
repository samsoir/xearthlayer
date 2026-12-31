//! The compute library (#477): what the start trial (#475) and the
//! measurement tests share. A synthetic 4096 tile that a block encoder
//! treats as imagery, the median of timed runs, the start trial's plan and
//! report, and one ISPC thread's time for a tile, the CPU's `C`.
//!
//! The GPU half of the trial runs on the GPU worker's own processor
//! (`gpu_channel::run_start_trial`), before its first tile: its figures are
//! the unit's first `L` and `P`, and it keeps the faster BC1 kernel (#484).
//! `tests/gpu_calibration.rs` and the `xearthlayer benchmark` command to come
//! build on the same parts. Nothing here is stored between sessions.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use image::RgbaImage;

use super::{Bc1Kernel, DdsEncoder, DdsFormat, IspcCompressor};

/// Timed tiles per kernel in a start trial, after one that is not counted:
/// the first makes the GPU's resources.
pub const TRIAL_RUNS: usize = 5;

/// The median of `samples` (sorted in place): the upper middle one of an
/// even count, `ZERO` for none.
pub fn median(samples: &mut [Duration]) -> Duration {
    if samples.is_empty() {
        return Duration::ZERO;
    }
    samples.sort();
    samples[samples.len() / 2]
}

/// The trial's tile: made on first use, once, and shared by every trial of
/// a session (each GPU unit's and the CPU's). Its 64 MiB are freed with
/// the last clone.
#[derive(Clone)]
pub struct TrialTile {
    size: u32,
    image: Arc<OnceLock<RgbaImage>>,
}

impl TrialTile {
    /// A `size` x `size` [`synthetic_ortho`] tile, not made yet.
    pub fn new(size: u32) -> Self {
        Self {
            size,
            image: Arc::default(),
        }
    }

    /// The tile, made by the first caller; later callers wait for it.
    pub fn image(&self) -> &RgbaImage {
        self.image.get_or_init(|| synthetic_ortho(self.size))
    }
}

#[cfg(test)]
impl TrialTile {
    /// How many trials hold the tile: the test of its release.
    pub(crate) fn holders(&self) -> usize {
        Arc::strong_count(&self.image)
    }
}

impl std::fmt::Debug for TrialTile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrialTile")
            .field("size", &self.size)
            .finish()
    }
}

/// A start trial (#475): `runs` timed tiles of `tile` with each kernel.
#[derive(Clone, Debug)]
pub struct StartTrial {
    pub tile: TrialTile,
    pub runs: usize,
}

impl StartTrial {
    /// [`TRIAL_RUNS`] runs of `tile`.
    pub fn new(tile: TrialTile) -> Self {
        Self {
            tile,
            runs: TRIAL_RUNS,
        }
    }
}

/// One kernel's figure in a trial: `None` for a processor with one kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelRun {
    pub kernel: Option<Bc1Kernel>,
    pub median: Duration,
}

/// What a start trial measured, and the run it chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrialReport {
    pub runs: Vec<KernelRun>,
    /// Index into `runs`: the fastest.
    pub chosen: usize,
}

impl TrialReport {
    /// The report of `runs`, the fastest chosen ([`fastest`]); `None`
    /// without a run.
    pub fn from_runs(runs: Vec<KernelRun>) -> Option<Self> {
        let chosen = fastest(&runs)?;
        Some(Self { runs, chosen })
    }

    /// The kernel kept (#484).
    pub fn kernel(&self) -> Option<Bc1Kernel> {
        self.runs[self.chosen].kernel
    }

    /// The kept kernel's median: the unit's first `L`, and its first `P`.
    pub fn latency(&self) -> Duration {
        self.runs[self.chosen].median
    }
}

/// The run with the lowest median, the first of equals (#484).
pub fn fastest(runs: &[KernelRun]) -> Option<usize> {
    runs.iter()
        .enumerate()
        .min_by_key(|(_, run)| run.median)
        .map(|(index, _)| index)
}

/// A kernel's name in the log and the diagnostics report.
pub fn kernel_name(kernel: Option<Bc1Kernel>) -> &'static str {
    kernel.map_or("the only kernel", Bc1Kernel::name)
}

/// One ISPC thread's time for `tile`'s whole chain (#475): the median of
/// `runs` encodes after one not counted, on the calling thread. The CPU's
/// `C` until its own tiles are measured. Each run's image is cloned before
/// it is timed.
pub fn cpu_trial(tile: &RgbaImage, runs: usize) -> Duration {
    let encoder = DdsEncoder::new(DdsFormat::BC1).with_compressor(Arc::new(IspcCompressor));
    let timed = (0..=runs).map(|_| {
        let image = tile.clone();
        let started = Instant::now();
        let encoded = encoder.encode(image);
        (encoded.is_ok(), started.elapsed())
    });
    median(&mut trial_samples(timed))
}

/// The times a trial counts of its `runs`, each whether its encode
/// succeeded and how long it took, in the order they ran: every run after
/// the first, a warm-up, whose encode succeeded.
fn trial_samples(runs: impl IntoIterator<Item = (bool, Duration)>) -> Vec<Duration> {
    runs.into_iter()
        .skip(1)
        .filter_map(|(ok, took)| ok.then_some(took))
        .collect()
}

fn splitmix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn hash2(x: i64, y: i64, seed: u64) -> u64 {
    splitmix(seed ^ splitmix((x as u64).wrapping_mul(0x1F1F_1F1F) ^ (y as u64) << 32))
}

fn unit(h: u64) -> f32 {
    (h >> 40) as f32 / (1u64 << 24) as f32
}

/// Smooth value noise in `0..1` at `scale` pixels per cell.
fn value_noise(x: f32, y: f32, scale: f32, seed: u64) -> f32 {
    let (fx, fy) = (x / scale, y / scale);
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - x0, fy - y0);
    let (sx, sy) = (tx * tx * (3.0 - 2.0 * tx), ty * ty * (3.0 - 2.0 * ty));
    let (ix, iy) = (x0 as i64, y0 as i64);
    let v = |dx, dy| unit(hash2(ix + dx, iy + dy, seed));
    let top = v(0, 0) + (v(1, 0) - v(0, 0)) * sx;
    let bottom = v(0, 1) + (v(1, 1) - v(0, 1)) * sx;
    top + (bottom - top) * sy
}

fn fbm(x: f32, y: f32, scale: f32, octaves: u32, seed: u64) -> f32 {
    let (mut sum, mut amp, mut norm, mut s) = (0.0, 1.0, 0.0, scale);
    for o in 0..octaves {
        sum += amp * value_noise(x, y, s, seed.wrapping_add(u64::from(o) * 7919));
        norm += amp;
        amp *= 0.5;
        s *= 0.5;
    }
    sum / norm
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

/// A synthetic ortho tile that looks like imagery to a block encoder:
/// water with a sandy shore, fields of flat colour with furrows, forest
/// canopy, and a town of streets and roofs with shadows, under sensor
/// noise. Deterministic. Unlike a gradient under noise it has the flat
/// blocks, hard edges and fine texture that decide BC1's cost and error.
pub fn synthetic_ortho(size: u32) -> RgbaImage {
    const SEED: u64 = 476;
    let crops: [[f32; 3]; 6] = [
        [112.0, 128.0, 62.0],
        [146.0, 140.0, 82.0],
        [92.0, 112.0, 58.0],
        [170.0, 152.0, 104.0],
        [128.0, 118.0, 84.0],
        [78.0, 98.0, 52.0],
    ];
    let roofs: [[f32; 3]; 5] = [
        [150.0, 150.0, 155.0],
        [178.0, 96.0, 72.0],
        [208.0, 204.0, 198.0],
        [96.0, 96.0, 104.0],
        [132.0, 118.0, 104.0],
    ];
    let mut img = RgbaImage::new(size, size);
    let rows: Vec<(u32, Vec<u8>)> = {
        use rayon::prelude::*;
        (0..size)
            .into_par_iter()
            .map(|y| {
                let mut row = Vec::with_capacity(size as usize * 4);
                for x in 0..size {
                    let (fx, fy) = (x as f32, y as f32);
                    let land = fbm(fx, fy, 900.0, 5, SEED);
                    let urban = fbm(fx, fy, 700.0, 3, SEED + 1);
                    let wood = fbm(fx, fy, 400.0, 4, SEED + 2);
                    let fine = value_noise(fx, fy, 3.0, SEED + 3);
                    let mut c = if land < 0.36 {
                        // Water, darker offshore.
                        let depth = ((0.36 - land) / 0.36).clamp(0.0, 1.0);
                        mix([70.0, 104.0, 112.0], [28.0, 52.0, 72.0], depth)
                            .map(|v| v + (fine - 0.5) * 4.0)
                    } else if land < 0.385 {
                        // Shore.
                        [196.0, 184.0, 150.0].map(|v| v + (fine - 0.5) * 12.0)
                    } else if urban > 0.6 {
                        // Town: 96 px blocks, 12 px streets, roofs in 24 px lots.
                        let (bx, by) = (x % 96, y % 96);
                        if bx < 12 || by < 12 {
                            [88.0, 88.0, 90.0].map(|v| v + (fine - 0.5) * 10.0)
                        } else {
                            let (lx, ly) = (x / 24, y / 24);
                            let h = hash2(i64::from(lx), i64::from(ly), SEED + 4);
                            let roof = roofs[(h % roofs.len() as u64) as usize];
                            let (ix, iy) = (x % 24, y % 24);
                            let edge = ix < 2 || iy < 2;
                            // A shadow on the lot's south-east side.
                            let shadow = ix > 19 || iy > 19;
                            let k = if edge {
                                0.8
                            } else if shadow {
                                0.45
                            } else {
                                1.0
                            };
                            roof.map(|v| v * k + (fine - 0.5) * 14.0)
                        }
                    } else if wood > 0.58 {
                        // Canopy: blobs of light and shade.
                        let crown = value_noise(fx, fy, 6.0, SEED + 5);
                        mix([34.0, 52.0, 30.0], [72.0, 96.0, 52.0], crown)
                            .map(|v| v + (fine - 0.5) * 16.0)
                    } else {
                        // Fields: 160 px squares of one crop each, furrowed.
                        let (cx, cy) = ((fx / 160.0) as i64, (fy / 160.0) as i64);
                        let h = hash2(cx, cy, SEED + 6);
                        let crop = crops[(h % crops.len() as u64) as usize];
                        let angle = unit(h) * std::f32::consts::PI;
                        let furrow = ((fx * angle.cos() + fy * angle.sin()) * 0.9).sin();
                        crop.map(|v| v + furrow * 5.0 + (fine - 0.5) * 10.0)
                    };
                    // Two straight roads across the land.
                    let on_road = |a: f32, b: f32, w: f32| (a * fx + b * fy).rem_euclid(1500.0) < w;
                    if land >= 0.385 && (on_road(0.8, 0.6, 7.0) || on_road(-0.3, 0.95, 5.0)) {
                        c = [118.0, 116.0, 112.0];
                    }
                    // Sensor noise.
                    let n = (unit(hash2(i64::from(x), i64::from(y), SEED + 7)) - 0.5) * 6.0;
                    for v in c {
                        row.push((v + n).round().clamp(0.0, 255.0) as u8);
                    }
                    row.push(255);
                }
                (y, row)
            })
            .collect()
    };
    for (y, row) in rows {
        let start = y as usize * size as usize * 4;
        img.as_mut()[start..start + row.len()].copy_from_slice(&row);
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn the_synthetic_tile_is_deterministic_and_opaque() {
        let a = synthetic_ortho(16);
        assert_eq!(a, synthetic_ortho(16));
        assert_eq!(a.dimensions(), (16, 16));
        assert!(a.pixels().all(|p| p.0[3] == 255));
    }

    #[test]
    fn the_median_is_the_middle_sample() {
        assert_eq!(median(&mut [ms(30), ms(10), ms(20)]), ms(20));
        assert_eq!(median(&mut [ms(40), ms(10), ms(30), ms(20)]), ms(30));
        assert_eq!(median(&mut []), Duration::ZERO);
    }

    #[test]
    fn the_fastest_run_is_chosen_the_first_of_equals() {
        let run = |kernel, median| KernelRun {
            kernel: Some(kernel),
            median: ms(median),
        };
        let runs = vec![
            run(Bc1Kernel::BlockCompression, 22),
            run(Bc1Kernel::FitRefine, 11),
        ];
        assert_eq!(fastest(&runs), Some(1));
        let report = TrialReport::from_runs(runs).unwrap();
        assert_eq!(report.kernel(), Some(Bc1Kernel::FitRefine));
        assert_eq!(report.latency(), ms(11));
        let tie = vec![
            run(Bc1Kernel::BlockCompression, 9),
            run(Bc1Kernel::FitRefine, 9),
        ];
        assert_eq!(fastest(&tie), Some(0));
        assert_eq!(fastest(&[]), None);
        assert!(TrialReport::from_runs(Vec::new()).is_none());
    }

    #[test]
    fn a_trial_tile_is_made_once_for_every_clone() {
        let tile = TrialTile::new(8);
        let clone = tile.clone();
        assert!(std::ptr::eq(tile.image(), clone.image()));
        assert_eq!(tile.image().dimensions(), (8, 8));
    }

    /// The trial leaves out its first run, a warm-up, and every failed
    /// run, and keeps the others' times in order. Catches: the warm-up
    /// counted, a failed encode's time counted, or a run left out.
    #[test]
    fn the_trial_leaves_out_its_first_run_and_failed_runs() {
        let s = trial_samples([
            (true, ms(50)),
            (true, ms(10)),
            (false, ms(99)),
            (true, ms(30)),
        ]);
        assert_eq!(s, [ms(10), ms(30)]);
        assert!(trial_samples([(true, ms(50))]).is_empty());
        assert_eq!(trial_samples([(false, ms(50)), (true, ms(20))]), [ms(20)]);
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn the_cpu_trial_times_an_ispc_encode() {
        assert!(cpu_trial(&synthetic_ortho(64), 2) > Duration::ZERO);
    }

    #[test]
    fn kernels_are_named_for_the_log() {
        assert_eq!(
            kernel_name(Some(Bc1Kernel::BlockCompression)),
            "block_compression"
        );
        assert_eq!(kernel_name(Some(Bc1Kernel::FitRefine)), "fit_refine");
        assert_eq!(kernel_name(None), "the only kernel");
        assert_eq!(
            Bc1Kernel::ALL,
            [Bc1Kernel::BlockCompression, Bc1Kernel::FitRefine]
        );
    }
}
