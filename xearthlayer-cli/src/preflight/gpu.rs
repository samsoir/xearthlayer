//! The GPU checks (#475, #487). `gpu-detect` enumerates the adapters once
//! and contributes them; `gpu-selection` chooses, from the configuration
//! and those adapters, the GPU X-Plane renders with and the GPUs
//! XEarthLayer encodes on, and contributes that plan. Nothing else
//! enumerates or selects: the service opens the planned GPUs, and the setup
//! wizard, `xearthlayer config gpu` and `xearthlayer diagnostics` read the
//! adapters, all from the context. The rules are the library's (`xearthlayer::system`:
//! `GpuInventory`, `plan_gpus`).

use std::borrow::Cow;
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};
use xearthlayer::config::ConfigFile;
use xearthlayer::preflight::{BootstrapContext, Preflight, PreflightError, Remedy, Status};
use xearthlayer::system::{plan_gpus, CompressorKind, GpuInventory, HardwareProfile, UnitPlan};

use super::names;

/// How the adapters are found. Injected, like every environment source of
/// the registry, so no test enumerates.
pub type DetectGpus = Box<dyn Fn() -> GpuInventory + Send + Sync>;

/// The reason given when the adapters are needed and were not detected: a
/// registry without `gpu-detect`, or with it after one of its readers.
pub const NOT_DETECTED: &str = "the GPUs have not been detected (preflight check gpu-detect)";

/// What to do when the GPU settings cannot run.
const SELECTION_HINT: &str = "Run 'xearthlayer config gpu' to choose the GPUs again, or set \
texture.compressor = ispc to encode on the CPU";

/// The adapters, enumerated once (#475), with a spinner while it runs:
/// wgpu's enumeration can take 30 seconds or more on a host with several
/// GPUs while it opens each driver, and without feedback the command looks
/// frozen. The spinner draws on stderr, only when it is a terminal.
pub fn detect_with_spinner() -> GpuInventory {
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner()),
    );
    spinner.set_message("Detecting GPUs (this may take a moment)…");
    spinner.enable_steady_tick(Duration::from_millis(120));
    let inventory = GpuInventory::detect();
    spinner.finish_and_clear();
    inventory
}

/// X-Plane's GPU and the GPUs to encode on, as `plan_gpus` takes them: the
/// `[gpu]` section (#487). A Mac does not read it, so there these are the
/// defaults, which `plan_units` does not consult on a Mac.
fn gpu_settings(config: &ConfigFile) -> (&str, &str) {
    (
        config.gpu.xplane_device.as_str(),
        config.gpu.devices.as_str(),
    )
}

/// The plan for a session encoding with `kind` on `hw`, from the
/// configuration: what `gpu-selection` contributes, and what `xearthlayer
/// diagnostics` measures.
///
/// # Errors
///
/// What the settings cannot run, in the user's terms.
pub fn session_plan(
    config: &ConfigFile,
    kind: CompressorKind,
    hw: &HardwareProfile,
    apple: bool,
) -> Result<UnitPlan, String> {
    let (xplane_device, devices) = gpu_settings(config);
    plan_gpus(hw, kind, xplane_device, devices, apple)
}

/// Enumerates the adapters once and contributes them (#475): for a `run`
/// whose compressor needs them (`gpu`, and `auto` except on a Mac), for the
/// GPU questions of `setup` and `config gpu` (not on a Mac, which has none
/// to ask), and for `diagnostics`.
pub struct GpuDetect {
    detect: DetectGpus,
    /// A Mac: its one GPU renders X-Plane.
    apple: bool,
}

impl GpuDetect {
    /// With `detect` as the enumeration, as on a Mac (`apple`) or another
    /// platform: the registry passes `cfg!(target_os = "macos")`.
    pub fn new(detect: DetectGpus, apple: bool) -> Self {
        Self { detect, apple }
    }
}

impl Preflight<BootstrapContext> for GpuDetect {
    fn name(&self) -> Cow<'static, str> {
        names::GPU_DETECT.into()
    }

    /// For `run` when the session's compressor needs the adapters (`gpu`,
    /// and `auto` except on a Mac), and also while it is unknown, so
    /// `inspect` names the missing configuration rather than the check
    /// silently not running; for `setup` and `diagnostics`; and for `config
    /// gpu`, except on a Mac, which has nothing to choose.
    fn applies(&self, ctx: &BootstrapContext) -> bool {
        match ctx.command() {
            "run" => ctx
                .compressor()
                .is_none_or(|kind| kind.needs_adapters(self.apple)),
            "setup" | "config gpu" => !self.apple,
            "diagnostics" => true,
            _ => false,
        }
    }

    /// Pure: reads the context and never enumerates.
    fn inspect(&self, ctx: &BootstrapContext) -> Status {
        if ctx.command() == "run" && ctx.compressor().is_none() {
            return Status::unsatisfied("configuration has not been loaded");
        }
        if ctx.gpu_inventory().is_some() {
            Status::Satisfied
        } else {
            Status::unsatisfied("the GPUs have not been detected yet").remediable()
        }
    }

    fn remediate(
        &self,
        ctx: &mut BootstrapContext,
    ) -> Result<Remedy<BootstrapContext>, PreflightError> {
        let inventory = (self.detect)();
        for adapter in inventory.adapters() {
            tracing::debug!(%adapter, "GPU detected");
        }
        ctx.set_gpu_inventory(inventory);
        Ok(Remedy::default())
    }
}

/// Chooses X-Plane's GPU and the GPUs XEarthLayer encodes on (#475, #487)
/// for a `run` on compute units, from the configuration and the detected
/// adapters (none for `auto` on a Mac, which encodes on the CPU);
/// contributes the plan and logs the startup line naming both.
/// Stops the run on what cannot run (under `gpu`, an entry that matches no
/// GPU, or no GPU at all; two entries of one adapter) and warns, the run
/// going on, with everything else the plan says.
pub struct GpuSelect {
    /// A Mac: its one GPU renders X-Plane, and the `[gpu]` settings are not
    /// read.
    apple: bool,
}

impl GpuSelect {
    /// As on a Mac (`apple`) or another platform: the registry passes
    /// `cfg!(target_os = "macos")`.
    pub fn new(apple: bool) -> Self {
        Self { apple }
    }

    /// The configuration, the session's compressor and the adapters a plan
    /// is made from, or the missing one named.
    fn inputs<'a>(
        &self,
        ctx: &'a BootstrapContext,
    ) -> Result<(&'a ConfigFile, CompressorKind, HardwareProfile), String> {
        let (Some(config), Some(kind)) = (ctx.config(), ctx.compressor()) else {
            return Err("configuration has not been loaded".to_string());
        };
        let hw = match ctx.gpu_inventory() {
            Some(inventory) => inventory.profile().clone(),
            // `auto` on a Mac encodes on the CPU: nothing was enumerated.
            None if !kind.needs_adapters(self.apple) => HardwareProfile::default(),
            None => return Err(NOT_DETECTED.to_string()),
        };
        Ok((config, kind, hw))
    }
}

/// A contributed plan's verdict: every line it warns about, as one warning,
/// or nothing to say.
fn plan_status(plan: &UnitPlan) -> Status {
    let warnings = plan.all_warnings();
    if warnings.is_empty() {
        Status::Satisfied
    } else {
        Status::Warning(warnings.join("\n"))
    }
}

impl Preflight<BootstrapContext> for GpuSelect {
    fn name(&self) -> Cow<'static, str> {
        names::GPU_SELECTION.into()
    }

    fn applies(&self, ctx: &BootstrapContext) -> bool {
        ctx.command() == "run" && ctx.compressor().is_none_or(CompressorKind::is_scheduled)
    }

    /// Pure: plans to judge the settings, and contributes nothing.
    fn inspect(&self, ctx: &BootstrapContext) -> Status {
        let (config, kind, hw) = match self.inputs(ctx) {
            Ok(inputs) => inputs,
            Err(reason) => return Status::unsatisfied(reason),
        };
        if let Some(plan) = ctx.gpu_plan() {
            return plan_status(plan);
        }
        match session_plan(config, kind, &hw, self.apple) {
            Ok(_) => {
                Status::unsatisfied("X-Plane's GPU and XEarthLayer's have not been chosen yet")
                    .remediable()
            }
            Err(reason) => Status::unsatisfied(reason).with_hint(SELECTION_HINT),
        }
    }

    fn remediate(
        &self,
        ctx: &mut BootstrapContext,
    ) -> Result<Remedy<BootstrapContext>, PreflightError> {
        let refused = |reason: String| PreflightError::new(names::GPU_SELECTION, reason);
        let (plan, startup_line) = {
            let (config, kind, hw) = self.inputs(ctx).map_err(refused)?;
            let plan = session_plan(config, kind, &hw, self.apple).map_err(refused)?;
            let line = plan.startup_line(&hw);
            (plan, line)
        };
        tracing::info!("{startup_line}");
        ctx.set_gpu_plan(plan);
        Ok(Remedy::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use xearthlayer::system::{GpuAdapter, GpuKind};

    fn adapter(name: &str, kind: GpuKind) -> GpuAdapter {
        GpuAdapter {
            name: name.to_string(),
            kind,
            backend: "vulkan".to_string(),
            pci_bus: String::new(),
        }
    }

    /// A PC with an integrated and a discrete GPU, described only.
    fn igpu_and_dgpu() -> GpuInventory {
        GpuInventory::described(HardwareProfile::new(vec![
            adapter("AMD Radeon 780M", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ]))
    }

    /// A detector handing out `inventory`, and its count of calls.
    fn counting(inventory: GpuInventory) -> (DetectGpus, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let detect: DetectGpus = Box::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            inventory.clone()
        });
        (detect, calls)
    }

    /// A `command` context whose configuration encodes with `compressor`
    /// on the GPUs `devices` selects.
    fn ctx(command: &'static str, compressor: &str, devices: &str) -> BootstrapContext {
        let mut config = ConfigFile::default();
        config.texture.compressor = compressor.parse().unwrap();
        config.gpu.devices = devices.to_string();
        let mut ctx = BootstrapContext::new(command, None);
        ctx.set_config(config);
        ctx
    }

    /// `c` with the described PC's GPUs detected.
    fn detected(mut c: BootstrapContext) -> BootstrapContext {
        c.set_gpu_inventory(igpu_and_dgpu());
        c
    }

    #[test]
    fn detect_applies_where_the_gpus_are_asked_about() {
        let (detect, _) = counting(igpu_and_dgpu());
        let pc = GpuDetect::new(detect, false);
        assert!(pc.applies(&ctx("run", "gpu", "integrated")));
        assert!(!pc.applies(&ctx("run", "ispc", "integrated")));
        assert!(!pc.applies(&ctx("run", "software", "integrated")));
        assert!(pc.applies(&BootstrapContext::new("setup", None)));
        assert!(pc.applies(&BootstrapContext::new("diagnostics", None)));
        assert!(!pc.applies(&BootstrapContext::new("config", None)));
        assert!(pc.applies(&BootstrapContext::new("config gpu", None)));
        let (detect, _) = counting(igpu_and_dgpu());
        let mac = GpuDetect::new(detect, true);
        assert!(
            mac.applies(&ctx("run", "gpu", "integrated")),
            "gpu uses the Mac's one GPU"
        );
        assert!(
            !mac.applies(&BootstrapContext::new("setup", None)),
            "no GPU question on a Mac"
        );
        assert!(mac.applies(&BootstrapContext::new("diagnostics", None)));
        assert!(
            !mac.applies(&BootstrapContext::new("config gpu", None)),
            "nothing to choose on a Mac"
        );
    }

    /// The enumeration runs once, in `remediate`; `inspect` only reads.
    #[test]
    fn detect_enumerates_once_and_contributes() {
        let (detect, calls) = counting(igpu_and_dgpu());
        let check = GpuDetect::new(detect, false);
        let mut c = ctx("run", "gpu", "integrated");
        assert!(matches!(
            check.inspect(&c),
            Status::Unsatisfied {
                remediable: true,
                ..
            }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "inspect never enumerates");
        check.remediate(&mut c).unwrap();
        assert_eq!(check.inspect(&c), Status::Satisfied);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(c.gpu_inventory().unwrap().adapters().len(), 2);
    }

    /// A `run` whose compressor is unknown names the missing configuration.
    #[test]
    fn detect_for_a_run_names_a_missing_configuration() {
        let (detect, _) = counting(igpu_and_dgpu());
        let check = GpuDetect::new(detect, false);
        let c = BootstrapContext::new("run", None);
        assert!(
            check.applies(&c),
            "an unknown compressor is no reason to skip"
        );
        match check.inspect(&c) {
            Status::Unsatisfied {
                reason,
                remediable: false,
                ..
            } => assert!(reason.contains("configuration"), "{reason}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn selection_applies_to_a_run_on_compute_units_only() {
        let check = GpuSelect::new(false);
        assert!(check.applies(&ctx("run", "gpu", "integrated")));
        assert!(!check.applies(&ctx("run", "ispc", "integrated")));
        assert!(!check.applies(&BootstrapContext::new("setup", None)));
        assert!(!check.applies(&BootstrapContext::new("diagnostics", None)));
    }

    /// The defaults on a PC with both: X-Plane assumed on the discrete GPU,
    /// XEarthLayer on the integrated one, nothing to warn about.
    #[test]
    fn selection_plans_and_contributes() {
        let check = GpuSelect::new(false);
        let mut c = detected(ctx("run", "gpu", "integrated"));
        assert!(matches!(
            check.inspect(&c),
            Status::Unsatisfied {
                remediable: true,
                ..
            }
        ));
        check.remediate(&mut c).unwrap();
        assert_eq!(check.inspect(&c), Status::Satisfied);
        let plan = c.gpu_plan().expect("contributed");
        assert_eq!(
            plan.gpus.iter().map(|g| g.index).collect::<Vec<_>>(),
            vec![0]
        );
    }

    /// `gpu` with an entry that matches no GPU stops the run, listing the
    /// adapters there are and saying what to do.
    #[test]
    fn selection_refuses_a_gpu_entry_that_matches_nothing() {
        let c = detected(ctx("run", "gpu", "Tesla"));
        match GpuSelect::new(false).inspect(&c) {
            Status::Unsatisfied {
                reason,
                remediable: false,
                hint,
            } => {
                assert!(
                    reason.contains("Tesla") && reason.contains("AMD Radeon 780M"),
                    "{reason}"
                );
                assert!(hint.is_some_and(|h| h.contains("xearthlayer config gpu")));
            }
            other => panic!("{other:?}"),
        }
    }

    /// Two entries for one GPU, one by name and one by kind: the plan's
    /// refusal reaches the check, which stops the run with the hint (#487).
    #[test]
    fn selection_refuses_two_entries_for_one_gpu() {
        let c = detected(ctx("run", "gpu", "Radeon, integrated"));
        match GpuSelect::new(false).inspect(&c) {
            Status::Unsatisfied {
                reason,
                remediable: false,
                hint,
            } => {
                assert!(
                    reason.contains("'Radeon'")
                        && reason.contains("'integrated'")
                        && reason.contains("AMD Radeon 780M"),
                    "{reason}"
                );
                assert!(hint.is_some_and(|h| h.contains("xearthlayer config gpu")));
            }
            other => panic!("{other:?}"),
        }
    }

    /// No GPU at all: `gpu` cannot run.
    #[test]
    fn selection_refuses_gpu_without_a_gpu() {
        let mut c = ctx("run", "gpu", "integrated");
        c.set_gpu_inventory(GpuInventory::default());
        assert!(matches!(
            GpuSelect::new(false).inspect(&c),
            Status::Unsatisfied {
                remediable: false,
                ..
            }
        ));
    }

    /// What the plan warns about is one warning, a line each: here the
    /// `discrete` entry finds only X-Plane's GPU, so `gpu` encodes on it,
    /// with #203's warning.
    #[test]
    fn selection_warns_with_every_line_of_the_plan() {
        let check = GpuSelect::new(false);
        let mut c = detected(ctx("run", "gpu", "discrete"));
        check.remediate(&mut c).unwrap();
        match check.inspect(&c) {
            Status::Warning(message) => {
                assert_eq!(message.lines().count(), 2, "{message}");
                assert!(message.contains("'discrete'"), "{message}");
                assert!(message.contains("NVIDIA GeForce RTX 4070"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// A misordered registry is a named error, not a silent default.
    #[test]
    fn selection_names_the_missing_detection() {
        match GpuSelect::new(false).inspect(&ctx("run", "gpu", "integrated")) {
            Status::Unsatisfied {
                reason,
                remediable: false,
                ..
            } => assert!(reason.contains("gpu-detect"), "{reason}"),
            other => panic!("{other:?}"),
        }
    }

    /// On a Mac `gpu` uses its one GPU, X-Plane's, warned (#203), whatever
    /// the GPU settings say.
    #[test]
    fn selection_on_a_mac_takes_its_one_gpu_with_a_warning() {
        let check = GpuSelect::new(true);
        let mut c = ctx("run", "gpu", "Tesla");
        c.set_gpu_inventory(GpuInventory::described(HardwareProfile::new(vec![
            GpuAdapter {
                name: "Apple M2 Max".to_string(),
                kind: GpuKind::Integrated,
                backend: "metal".to_string(),
                pci_bus: String::new(),
            },
        ])));
        check.remediate(&mut c).unwrap();
        match check.inspect(&c) {
            Status::Warning(message) => assert!(message.contains("Apple M2 Max"), "{message}"),
            other => panic!("{other:?}"),
        }
    }

    /// `auto` needs the GPUs except on a Mac, where it encodes on the CPU
    /// and nothing is enumerated; `gpu-selection` plans it there all the
    /// same (#475).
    #[test]
    fn auto_needs_the_gpus_except_on_a_mac() {
        let (detect, _) = counting(igpu_and_dgpu());
        assert!(GpuDetect::new(detect, false).applies(&ctx("run", "auto", "auto")));
        let (detect, _) = counting(igpu_and_dgpu());
        assert!(!GpuDetect::new(detect, true).applies(&ctx("run", "auto", "auto")));
        assert!(GpuSelect::new(false).applies(&ctx("run", "auto", "auto")));
        assert!(GpuSelect::new(true).applies(&ctx("run", "auto", "auto")));
    }

    /// On a Mac `auto` is planned with no adapters: the CPU alone, and the
    /// warning says why.
    #[test]
    fn auto_on_a_mac_is_planned_on_the_cpu_without_the_gpus() {
        let check = GpuSelect::new(true);
        let mut c = ctx("run", "auto", "auto");
        check.remediate(&mut c).unwrap();
        assert!(c.gpu_plan().expect("planned").gpus.is_empty());
        match check.inspect(&c) {
            Status::Warning(message) => assert!(message.contains("macOS"), "{message}"),
            other => panic!("{other:?}"),
        }
    }

    /// Off a Mac, `auto` still needs the detected GPUs: a misordered
    /// registry is named, never planned as the CPU alone.
    #[test]
    fn auto_off_a_mac_names_the_missing_detection() {
        match GpuSelect::new(false).inspect(&ctx("run", "auto", "auto")) {
            Status::Unsatisfied {
                reason,
                remediable: false,
                ..
            } => assert!(reason.contains("gpu-detect"), "{reason}"),
            other => panic!("{other:?}"),
        }
    }

    /// `auto` with no GPU but X-Plane's warns and the run goes on, on the
    /// CPU.
    #[test]
    fn auto_with_no_gpu_left_warns_and_carries_on() {
        let check = GpuSelect::new(false);
        let mut c = ctx("run", "auto", "auto");
        c.set_gpu_inventory(GpuInventory::described(HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ])));
        assert!(matches!(
            check.inspect(&c),
            Status::Unsatisfied {
                remediable: true,
                ..
            }
        ));
        check.remediate(&mut c).unwrap();
        assert!(c.gpu_plan().unwrap().gpus.is_empty());
        match check.inspect(&c) {
            Status::Warning(message) => assert!(message.contains("CPU"), "{message}"),
            other => panic!("{other:?}"),
        }
    }

    /// The selection reads both `[gpu]` settings (#487): X-Plane named on
    /// the integrated GPU leaves XEarthLayer the discrete one.
    #[test]
    fn the_selection_reads_the_gpu_section() {
        let mut c = detected(ctx("run", "gpu", "auto"));
        let mut config = c.config().unwrap().clone();
        config.gpu.xplane_device = "AMD Radeon 780M".to_string();
        c.set_config(config);
        GpuSelect::new(false).remediate(&mut c).unwrap();
        let plan = c.gpu_plan().expect("planned");
        assert_eq!(
            plan.gpus.iter().map(|g| g.index).collect::<Vec<_>>(),
            vec![1]
        );
    }

    /// Two entries that select one GPU stop the run, naming both (#487):
    /// the adapters are known only once they are detected.
    #[test]
    fn two_entries_of_one_gpu_stop_the_run() {
        let c = detected(ctx("run", "gpu", "integrated, Radeon"));
        match GpuSelect::new(false).inspect(&c) {
            Status::Unsatisfied {
                reason,
                remediable: false,
                ..
            } => assert!(reason.contains("'integrated' and 'Radeon'"), "{reason}"),
            other => panic!("{other:?}"),
        }
    }

    /// The GPU checks follow the session's compressor, flag first (#487):
    /// `--compressor auto` on an `ispc` configuration needs the GPUs,
    /// `--compressor ispc` on a `gpu` configuration does not.
    #[test]
    fn the_flag_decides_whether_the_gpu_checks_apply() {
        let mut flagged_auto = BootstrapContext::new("run", None)
            .with_requested_compressor(Some(CompressorKind::Auto));
        flagged_auto.set_config(ConfigFile::default());
        let (detect, _) = counting(igpu_and_dgpu());
        assert!(GpuDetect::new(detect, false).applies(&flagged_auto));
        assert!(GpuSelect::new(false).applies(&flagged_auto));
        let mut config = ConfigFile::default();
        config.texture.compressor = CompressorKind::Gpu;
        let mut flagged_ispc = BootstrapContext::new("run", None)
            .with_requested_compressor(Some(CompressorKind::Ispc));
        flagged_ispc.set_config(config);
        let (detect, _) = counting(igpu_and_dgpu());
        assert!(!GpuDetect::new(detect, false).applies(&flagged_ispc));
        assert!(!GpuSelect::new(false).applies(&flagged_ispc));
    }
}
