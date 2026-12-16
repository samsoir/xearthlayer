//! Diagnostics command - outputs system information for bug reports.

use crate::error::CliError;
use crate::preflight::gpu::NOT_DETECTED;
use xearthlayer::diagnostics::SystemReport;
use xearthlayer::preflight::BootstrapContext;

/// Run the diagnostics command, on the GPUs the `gpu-detect` preflight
/// check detected (#475): nothing here enumerates.
pub fn run(ctx: &BootstrapContext) -> Result<(), CliError> {
    let gpus = ctx
        .gpu_inventory()
        .ok_or_else(|| CliError::Config(NOT_DETECTED.to_string()))?;
    let report = SystemReport::collect(gpus.adapters().to_vec());
    println!("{}", report);
    Ok(())
}
