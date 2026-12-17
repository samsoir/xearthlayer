//! Diagnostics command - outputs system information for bug reports.

use std::time::Duration;

use crate::error::CliError;
use crate::preflight::gpu::{session_plan, NOT_DETECTED};
use xearthlayer::dds::calibration::{cpu_trial, kernel_name, StartTrial, TrialReport, TrialTile};
use xearthlayer::dds::gpu_channel::trial_gpu;
use xearthlayer::dds::TILE_PIXELS;
use xearthlayer::diagnostics::SystemReport;
use xearthlayer::preflight::BootstrapContext;
use xearthlayer::system::{CompressorKind, GpuInventory};

use super::common::load_config;

/// The start trial section's heading.
const TRIAL_HEADING: &str = "## Compute Start Trial";

/// Run the diagnostics command, on the GPUs the `gpu-detect` preflight
/// check detected (#475): nothing here enumerates.
pub fn run(ctx: &BootstrapContext) -> Result<(), CliError> {
    let gpus = ctx
        .gpu_inventory()
        .ok_or_else(|| CliError::Config(NOT_DETECTED.to_string()))?;
    let report = SystemReport::collect(gpus.adapters().to_vec());
    println!("{}", report);
    println!("{}", start_trials(gpus));
    Ok(())
}

/// The start trial's figures (#475): the GPUs planned from the `[gpu]`
/// settings on the detected adapters, one ISPC thread's time for the trial
/// tile, and each planned GPU's kernels' medians and the kernel it keeps.
/// Only with `gpu` or `auto`: it opens each GPU. Measured by adapter, so two
/// GPUs of one model are each measured.
fn start_trials(gpus: &GpuInventory) -> String {
    let config = match load_config() {
        Ok(config) => config,
        Err(e) => return format!("{TRIAL_HEADING}\n  Not run: {e}\n"),
    };
    let kind = match CompressorKind::parse(&config.texture.compressor) {
        Some(kind) if kind.is_scheduled() => kind,
        _ => {
            return format!(
                "{TRIAL_HEADING}\n  Not run: texture.compressor = {}; it runs with gpu or auto\n",
                config.texture.compressor
            )
        }
    };
    let plan = match session_plan(&config, kind, gpus.profile(), cfg!(target_os = "macos")) {
        Ok(plan) => plan,
        Err(e) => return format!("{TRIAL_HEADING}\n  Not run: {e}\n"),
    };
    let trial = StartTrial::new(TrialTile::new(TILE_PIXELS));
    // `cpu_trial` gives zero when every run failed: nothing was timed.
    let cpu = Some(cpu_trial(trial.tile.image(), trial.runs)).filter(|d| !d.is_zero());
    let measured: Vec<_> = plan
        .gpus
        .iter()
        .map(|gpu| {
            let result = match gpus.handle(gpu.index) {
                Some(adapter) => trial_gpu(adapter, &trial).map_err(|e| e.to_string()),
                None => Err("no wgpu adapter to open".to_string()),
            };
            (
                gpus.adapters()[gpu.index].distinct_name(gpus.adapters()),
                result,
            )
        })
        .collect();
    format_trials(&plan.startup_line(gpus.profile()), cpu, &measured)
}

/// The section's text: the GPUs line, a line for the CPU, then one per GPU.
fn format_trials(
    gpus_line: &str,
    cpu: Option<Duration>,
    gpus: &[(String, Result<TrialReport, String>)],
) -> String {
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let mut out = format!("{TRIAL_HEADING}\n  {gpus_line}\n");
    match cpu {
        Some(cpu) => out.push_str(&format!("  CPU, one ISPC thread: {:.1} ms\n", ms(cpu))),
        None => out.push_str("  CPU, one ISPC thread: the trial timed nothing\n"),
    }
    for (i, (name, result)) in gpus.iter().enumerate() {
        match result {
            Ok(report) => {
                let runs: Vec<String> = report
                    .runs
                    .iter()
                    .map(|run| format!("{} {:.1} ms", kernel_name(run.kernel), ms(run.median)))
                    .collect();
                out.push_str(&format!(
                    "  GPU {} {name}: {}; kept {}\n",
                    i + 1,
                    runs.join(", "),
                    kernel_name(report.kernel())
                ));
            }
            Err(e) => out.push_str(&format!("  GPU {} {name}: not measured: {e}\n", i + 1)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use xearthlayer::dds::calibration::{KernelRun, TrialReport};
    use xearthlayer::dds::Bc1Kernel;

    #[test]
    fn the_trial_section_lists_the_cpu_and_each_gpus_kernels() {
        let ms = Duration::from_millis;
        let report = TrialReport::from_runs(vec![
            KernelRun {
                kernel: Some(Bc1Kernel::BlockCompression),
                median: ms(16),
            },
            KernelRun {
                kernel: Some(Bc1Kernel::FitRefine),
                median: ms(22),
            },
        ])
        .unwrap();
        let text = format_trials(
            "X-Plane renders with NVIDIA GeForce RTX 5090 (assumed); XEarthLayer encodes on AMD Radeon 890M, RTX 4090",
            Some(ms(31)),
            &[
                ("AMD Radeon 890M".to_string(), Ok(report)),
                ("RTX 4090".to_string(), Err("Failed to create wgpu device".to_string())),
            ],
        );
        assert_eq!(
            text,
            "## Compute Start Trial\n\
             \x20 X-Plane renders with NVIDIA GeForce RTX 5090 (assumed); XEarthLayer encodes on AMD Radeon 890M, RTX 4090\n\
             \x20 CPU, one ISPC thread: 31.0 ms\n\
             \x20 GPU 1 AMD Radeon 890M: block_compression 16.0 ms, fit_refine 22.0 ms; kept block_compression\n\
             \x20 GPU 2 RTX 4090: not measured: Failed to create wgpu device\n"
        );
    }

    #[test]
    fn a_cpu_trial_that_timed_nothing_says_so() {
        let text = format_trials("line", None, &[]);
        assert_eq!(
            text,
            "## Compute Start Trial\n  line\n  CPU, one ISPC thread: the trial timed nothing\n"
        );
    }
}
