//! XEarthLayer's own preflight checks and their registry.
//!
//! The framework lives in the library crate; the concrete checks live here,
//! because what counts as a prerequisite is a property of the CLI rather than
//! of the engine.

use crate::error::CliError;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use xearthlayer::config::{config_file_path, ConfigFileError};
use xearthlayer::preflight::{BootstrapContext, PreflightError, RunOutcome, Runner};

/// Check names.
///
/// Constants rather than literals at the call site because [`to_cli_error`]
/// dispatches on them: a typo would silently fall through to the generic arm
/// and change what the user sees.
pub mod config;
pub mod governor;
pub mod gpu;
pub mod migrate;
pub mod paths;
pub mod proposal;
pub mod system;
pub mod xworld;

pub mod names {
    pub const LAYOUT_MIGRATION: &str = "layout-migration";
    pub const FIRST_RUN: &str = "first-run";
    pub const LOAD_CONFIG: &str = "load-config";
    pub const LOG_STARTUP: &str = "log-startup";
    pub const FD_LIMIT: &str = "fd-limit";
    pub const CONFIG_UPGRADE: &str = "config-upgrade";
    pub const PACKAGES_INSTALLED: &str = "packages-installed";
    pub const RESOLVE_CUSTOM_SCENERY: &str = "resolve-custom-scenery";
    pub const CUSTOM_SCENERY_EXISTS: &str = "custom-scenery-exists";
    pub const XWORLD_PRO_DETECT: &str = "xworld-pro-detect";
    pub const XWORLD_PRO_ORDER: &str = "xworld-pro-order";
    pub const XWORLD_PRO_SETUP: &str = "xworld-pro-setup";
    pub const AIRPORT_ICAO: &str = "airport-icao";
    pub const MACFUSE_AVAILABLE: &str = "macfuse-available";
    pub const MOUNT_VOLUME_OWNERSHIP: &str = "mount-volume-ownership";
    pub const NO_RUNNING_INSTANCE: &str = "no-running-instance";
    pub const GPU_DETECT: &str = "gpu-detect";
    pub const GPU_SELECTION: &str = "gpu-selection";
    pub const PREFETCH_GOVERNOR: &str = "prefetch-governor";
}

/// The pre-0.5.0 installation directory.
///
/// Distinct from [`legacy_default_packages_dir`]: this is the directory the
/// migration reads from, that one is how `first-run` recognises an installation
/// that predates the new layout.
pub fn legacy_install_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".xearthlayer")
}

/// The legacy default package directory: how `first-run` recognises packages
/// installed before 0.5.0.
///
/// One definition, because a path rule that exists twice is a path rule that
/// drifts.
pub fn legacy_default_packages_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".xearthlayer")
        .join("packages")
}

/// Build the bootstrap registry.
///
/// **Registration order is execution order**, and this order reproduces what
/// `commands/run.rs` did inline. It is asserted by test, because it is
/// load-bearing and was previously implicit in the shape of one function.
/// Every environment source the registry's checks read.
///
/// A struct rather than a parameter list because the checks are injected
/// wholesale: no check consults the real environment directly, so this grows by
/// one field for each new check that touches the filesystem. Assembling it in
/// one place also means a test fabricating an environment is told, by the
/// compiler, everything it has to fabricate.
pub struct RegistryEnv {
    /// The pre-0.5.0 directory, for detecting and migrating an old install.
    pub legacy_dir: PathBuf,
    pub config_path: PathBuf,
    pub legacy_packages_dir: PathBuf,
    /// Where packages go when no configuration names a directory:
    /// `paths::packages_dir()` for real.
    pub packages_dir: PathBuf,
    pub lock_path: PathBuf,
    pub macfuse_probe: PathBuf,
    pub detect_custom_scenery: Box<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    /// The GPU enumeration (#475): `gpu::detect_with_spinner` for real.
    pub detect_gpus: gpu::DetectGpus,
}

impl RegistryEnv {
    /// The real environment.
    pub fn production() -> Self {
        Self {
            legacy_dir: legacy_install_dir(),
            config_path: config_file_path(),
            legacy_packages_dir: legacy_default_packages_dir(),
            packages_dir: xearthlayer::paths::packages_dir(),
            lock_path: default_lock_path(),
            macfuse_probe: PathBuf::from(system::MACFUSE_MFMOUNT),
            detect_custom_scenery: Box::new(|| xearthlayer::config::detect_custom_scenery().ok()),
            detect_gpus: Box::new(gpu::detect_with_spinner),
        }
    }
}

/// Build the bootstrap registry against the real environment.
pub fn build_registry() -> Runner<BootstrapContext> {
    build_registry_with(RegistryEnv::production())
}

/// Build the registry against an explicit environment.
///
/// **Registration order is execution order**, and this order reproduces what
/// `commands/run.rs` did inline. It is asserted by test, because it is
/// load-bearing and was previously implicit in the shape of one function.
pub fn build_registry_with(env: RegistryEnv) -> Runner<BootstrapContext> {
    let RegistryEnv {
        legacy_dir,
        config_path,
        legacy_packages_dir,
        packages_dir,
        lock_path,
        macfuse_probe,
        detect_custom_scenery,
        detect_gpus,
    } = env;

    let mut runner = Runner::new();

    // First. FirstRun tests the configuration file at the resolver's path, so
    // an unmigrated installation would read as a fresh one.
    runner.register(Box::new(migrate::LayoutMigration::automatic(
        legacy_dir,
        Box::new(xearthlayer::paths::layout_snapshot()),
    )));
    // Packages in either default mean an installation: the pre-0.5.0 one, or
    // the one the package commands use when no configuration names a directory.
    runner.register(Box::new(config::FirstRun::with_paths(
        config_path.clone(),
        vec![legacy_packages_dir, packages_dir],
    )));
    runner.register(Box::new(config::LoadConfig::with_path(config_path.clone())));
    runner.register(Box::<system::LogStartup>::default());
    runner.register(Box::<system::FdLimit>::default());
    runner.register(Box::new(config::ConfigUpgradeWarning::with_path(
        config_path,
    )));
    runner.register(Box::new(paths::PackagesInstalled));
    runner.register(Box::new(paths::ResolveCustomScenery::with_detector(
        detect_custom_scenery,
    )));
    runner.register(Box::new(paths::CustomSceneryExists));
    // X-World Pro (#213): detection contributes what X-Plane will load, then the
    // order (which may stop startup) and the setup advice read it.
    runner.register(Box::new(xworld::XWorldProDetect));
    runner.register(Box::new(xworld::XWorldProOrder::new(
        Box::new(xworld::AskUserOrder),
        xearthlayer::paths::xworld_order_accepted_file(),
    )));
    runner.register(Box::new(xworld::XWorldProSetup));
    runner.register(Box::new(system::AirportIcao));
    runner.register(Box::new(system::MacFuseAvailable::with_probe(
        macfuse_probe,
    )));
    runner.register(Box::new(system::MountVolumeOwnership::default()));

    // After every check of the installation: the lock is claimed only for a
    // run whose installation is ready.
    runner.register(Box::new(system::NoRunningInstance::new(lock_path)));
    // Last, the GPU checks (#475): after the lock, so a second instance is
    // refused before it waits for an enumeration. A run they stop leaves its
    // lock, as every run does, and the next start clears it as stale.
    // Detection, then the selection that reads it.
    runner.register(Box::new(gpu::GpuDetect::new(
        detect_gpus,
        cfg!(target_os = "macos"),
    )));
    runner.register(Box::new(gpu::GpuSelect::new(cfg!(target_os = "macos"))));
    // Last, the prefetch governor (#475): a choice, made once the run is
    // sure to go ahead; it waits for nothing.
    runner.register(Box::new(governor::PrefetchGovernorCheck));
    runner
}

/// Where the instance lock lives.
pub fn default_lock_path() -> PathBuf {
    xearthlayer::paths::lock_file()
}

/// Run every applicable prerequisite for this command.
///
/// Executes before dispatch, so `run` and `setup` get the same answer to
/// "does this installation exist". Placing it inside `run` alone would leave
/// the setup wizard treating an existing user as new.
pub fn enforce(ctx: &mut BootstrapContext) -> Result<(), CliError> {
    let mut registry = build_registry();
    let warnings = Arc::new(Mutex::new(Vec::new()));
    registry.set_reporter(reporter(Arc::clone(&warnings)));
    let outcome = registry.enforce(ctx);
    ctx.set_startup_warnings(std::mem::take(&mut *lock(&warnings)));
    finish(outcome, ctx)
}

fn lock(warnings: &Mutex<Vec<String>>) -> std::sync::MutexGuard<'_, Vec<String>> {
    warnings
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Each warning goes to stderr, where it is read before anything else draws,
/// and to the log, and is kept for the front end: `run`'s dashboard replaces
/// the screen a moment later, so stderr alone lost it (#326).
fn reporter(warnings: Arc<Mutex<Vec<String>>>) -> xearthlayer::preflight::Reporter {
    Box::new(move |check, message| {
        eprintln!("{}", message);
        tracing::warn!(check, "{}", message.trim());
        lock(&warnings).push(message.trim().to_string());
    })
}

fn finish(
    outcome: Result<RunOutcome, PreflightError>,
    ctx: &BootstrapContext,
) -> Result<(), CliError> {
    match outcome {
        Ok(RunOutcome::AllSatisfied) => Ok(()),
        Ok(RunOutcome::Failed {
            check,
            reason,
            hint,
        }) => Err(to_cli_error(&check, reason, hint, ctx)),
        Err(e) => Err(remediation_to_cli_error(e)),
    }
}

/// Map a remediation failure onto the error the CLI already produces.
///
/// A corrupt configuration file has always rendered as
/// [`CliError::ConfigFile`], with its own help text pointing at the file. The
/// check attaches the underlying error precisely so that survives.
pub fn remediation_to_cli_error(e: PreflightError) -> CliError {
    let message = e.message.clone();
    match e.into_source() {
        Some(source) => match source.downcast::<ConfigFileError>() {
            Ok(cause) => CliError::ConfigFile(*cause),
            Err(_) => CliError::Config(message),
        },
        None => CliError::Config(message),
    }
}

/// Map a failed check onto the [`CliError`] the CLI already produces for it.
///
/// # Why this dispatches on the check name
///
/// Two of these errors are not plain messages. [`CliError::NeedsSetup`] prints
/// a welcome and **exits 0**, because a fresh install is not a failure.
/// [`CliError::NoPackages`] renders installation guidance built from the
/// resolved install location. Neither survives a generic
/// "reason plus optional hint" rendering, and both must be preserved byte for
/// byte while the framework is introduced.
///
/// This is a deliberate temporary seam. It disappears once we are free to
/// change those two messages, at which point every check maps uniformly.
pub fn to_cli_error(
    check: &str,
    reason: String,
    hint: Option<String>,
    ctx: &BootstrapContext,
) -> CliError {
    match check {
        names::FIRST_RUN => CliError::NeedsSetup,
        names::PACKAGES_INSTALLED => CliError::NoPackages {
            install_location: ctx.install_location().cloned().unwrap_or_default(),
        },
        _ => CliError::Config(match hint {
            Some(hint) => format!("{}\n{}", reason, hint),
            None => reason,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use xearthlayer::system::{GpuAdapter, GpuInventory, GpuKind, HardwareProfile};

    #[test]
    fn the_reporter_keeps_every_warning_for_the_front_end() {
        // #326: the dashboard replaces the screen these were printed on.
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let report = reporter(Arc::clone(&warnings));
        report("config-upgrade", "\nWarning: missing 3 setting(s)\n");
        report("xworld-pro-setup", "entry points to a missing folder");
        assert_eq!(
            *lock(&warnings),
            vec![
                "Warning: missing 3 setting(s)".to_string(),
                "entry points to a missing folder".to_string()
            ]
        );
    }

    #[test]
    fn first_run_maps_to_needs_setup_preserving_the_welcome_and_exit_zero() {
        let ctx = BootstrapContext::new("run", None);
        let e = to_cli_error(names::FIRST_RUN, "no config".to_string(), None, &ctx);
        assert!(matches!(e, CliError::NeedsSetup));
    }

    #[test]
    fn packages_maps_to_no_packages_carrying_the_install_location() {
        let mut ctx = BootstrapContext::new("run", None);
        ctx.set_install_location(PathBuf::from("/opt/packages"));
        let e = to_cli_error(names::PACKAGES_INSTALLED, "missing".to_string(), None, &ctx);
        match e {
            CliError::NoPackages { install_location } => {
                assert_eq!(install_location, PathBuf::from("/opt/packages"))
            }
            other => panic!("expected NoPackages, got {:?}", other),
        }
    }

    #[test]
    fn everything_else_becomes_a_config_error_with_the_hint_appended() {
        let ctx = BootstrapContext::new("run", None);
        let e = to_cli_error(
            "some.check",
            "it is broken".to_string(),
            Some("fix it".to_string()),
            &ctx,
        );
        assert_eq!(e.to_string(), "Configuration error: it is broken\nfix it");
    }

    #[test]
    fn a_reason_without_a_hint_is_not_padded() {
        let ctx = BootstrapContext::new("run", None);
        let e = to_cli_error("some.check", "it is broken".to_string(), None, &ctx);
        assert_eq!(e.to_string(), "Configuration error: it is broken");
    }

    /// An environment in which every prerequisite is satisfiable.
    ///
    /// Includes macFUSE's MFMount library. On macOS that check applies and a CI runner
    /// has no macFUSE installed, so omitting it made this fabrication complete
    /// on Linux and incomplete on macOS.
    fn fabricate_complete_environment() -> (tempfile::TempDir, RegistryEnv) {
        let dir = tempfile::tempdir().unwrap();
        let packages = dir.path().join("packages");
        let scenery = dir.path().join("Custom Scenery");
        let macfuse = dir.path().join("MFMount");
        std::fs::create_dir(&packages).unwrap();
        std::fs::create_dir(&scenery).unwrap();
        std::fs::write(&macfuse, b"").unwrap();
        let config_path = dir.path().join("config.ini");
        std::fs::write(
            &config_path,
            format!(
                "[packages]\ninstall_location = {}\ncustom_scenery_path = {}\n",
                packages.display(),
                scenery.display()
            ),
        )
        .unwrap();
        let env = RegistryEnv {
            // Absent: there is nothing to migrate, which is the state a
            // complete environment is in.
            legacy_dir: dir.path().join("no-legacy-install"),
            config_path,
            legacy_packages_dir: dir.path().join("no-legacy-packages"),
            packages_dir: dir.path().join("no-default-packages"),
            lock_path: dir.path().join("xearthlayer.lock"),
            macfuse_probe: macfuse,
            detect_custom_scenery: Box::new(|| None),
            detect_gpus: Box::new(GpuInventory::default),
        };
        (dir, env)
    }

    /// An environment in which nothing exists.
    fn fabricate_empty_environment(dir: &tempfile::TempDir) -> RegistryEnv {
        RegistryEnv {
            legacy_dir: dir.path().join("no-legacy-install"),
            config_path: dir.path().join("absent.ini"),
            legacy_packages_dir: dir.path().join("absent-packages"),
            packages_dir: dir.path().join("absent-default-packages"),
            lock_path: dir.path().join("xearthlayer.lock"),
            macfuse_probe: dir.path().join("absent-MFMount"),
            detect_custom_scenery: Box::new(|| None),
            detect_gpus: Box::new(GpuInventory::default),
        }
    }

    #[test]
    fn the_bootstrap_pipeline_fills_every_context_field() {
        // The property the whole design rests on: preflight leaves behind the
        // inputs XEarthLayer launches from. Adding a context field with no
        // check to fill it fails here.
        let (_dir, env) = fabricate_complete_environment();
        let mut registry = build_registry_with(env);
        let mut ctx = BootstrapContext::new("run", None);

        let outcome = registry.enforce(&mut ctx).expect("no remediation failure");
        assert!(
            matches!(outcome, RunOutcome::AllSatisfied),
            "expected every prerequisite satisfied, got {outcome:?}"
        );

        assert!(ctx.config().is_some(), "no check contributed the config");
        assert!(
            ctx.install_location().is_some(),
            "no check contributed the install location"
        );
        assert!(
            ctx.custom_scenery_path().is_some(),
            "no check contributed the Custom Scenery path"
        );
        // With packages.xworld_pro off (the fixture's default) no detection is
        // contributed; the X-World Pro checks only report.
        assert!(ctx.xworld_pro().is_none());
        // With `ispc`, the default, nothing is enumerated or planned.
        assert!(ctx.gpu_inventory().is_none());
        assert!(ctx.gpu_plan().is_none());
        // Prefetch is on by default: the frame-rate governor is chosen (#475).
        assert_eq!(
            ctx.governor(),
            Some(xearthlayer::prefetch::governor::GovernorChoice::FrameRate)
        );
    }

    /// With prefetch off for the session no governor is chosen (#475).
    #[test]
    fn with_no_prefetch_no_governor_is_chosen() {
        let (_dir, env) = fabricate_complete_environment();
        let mut registry = build_registry_with(env);
        let mut ctx = BootstrapContext::new("run", None).with_prefetch_flags(true, false);
        let outcome = registry.enforce(&mut ctx).expect("no remediation failure");
        assert!(matches!(outcome, RunOutcome::AllSatisfied), "{outcome:?}");
        assert!(ctx.governor().is_none());
    }

    #[test]
    fn with_xworld_pro_on_the_pipeline_contributes_the_detection() {
        let (_dir, env) = fabricate_complete_environment();
        let text = std::fs::read_to_string(&env.config_path).unwrap();
        assert!(text.contains("[packages]\n"));
        std::fs::write(
            &env.config_path,
            text.replacen("[packages]\n", "[packages]\nxworld_pro = true\n", 1),
        )
        .unwrap();
        let mut registry = build_registry_with(env);
        let mut ctx = BootstrapContext::new("run", None);
        let outcome = registry.enforce(&mut ctx).expect("no remediation failure");
        assert!(matches!(outcome, RunOutcome::AllSatisfied), "{outcome:?}");
        assert!(ctx.xworld_pro().is_some(), "detection contributed");
    }

    #[test]
    fn the_fabricated_environment_satisfies_the_macos_only_check_too() {
        // The registry never runs macfuse-available on Linux, because applies()
        // is false there, so the completeness test above cannot cover it here.
        // Asserting it directly means an incomplete fabrication fails on both
        // platforms rather than only on the one that runs the check. Omitting
        // this is what let a macOS-only CI failure through.
        let (_dir, env) = fabricate_complete_environment();
        use xearthlayer::preflight::{Preflight, Status};
        let check = system::MacFuseAvailable::with_probe(env.macfuse_probe.clone());
        assert_eq!(
            check.inspect(&BootstrapContext::new("run", None)),
            Status::Satisfied
        );
    }

    #[test]
    fn registration_order_reproduces_what_run_did_inline() {
        // Load-bearing and, until now, implicit in the shape of one function.
        let dir = tempfile::tempdir().unwrap();
        let registry = build_registry_with(fabricate_empty_environment(&dir));
        let order: Vec<String> = registry
            .check_names()
            .iter()
            .map(|n| n.to_string())
            .collect();
        assert_eq!(
            order,
            vec![
                names::LAYOUT_MIGRATION,
                names::FIRST_RUN,
                names::LOAD_CONFIG,
                names::LOG_STARTUP,
                names::FD_LIMIT,
                names::CONFIG_UPGRADE,
                names::PACKAGES_INSTALLED,
                names::RESOLVE_CUSTOM_SCENERY,
                names::CUSTOM_SCENERY_EXISTS,
                names::XWORLD_PRO_DETECT,
                names::XWORLD_PRO_ORDER,
                names::XWORLD_PRO_SETUP,
                names::AIRPORT_ICAO,
                names::MACFUSE_AVAILABLE,
                names::MOUNT_VOLUME_OWNERSHIP,
                names::NO_RUNNING_INSTANCE,
                names::GPU_DETECT,
                names::GPU_SELECTION,
                names::PREFETCH_GOVERNOR,
            ]
        );
    }

    #[test]
    fn setup_does_not_inherit_runs_prerequisites() {
        // setup exists to create the state these checks require. If any applied,
        // a new user could never reach the wizard.
        let dir = tempfile::tempdir().unwrap();
        let registry = build_registry_with(fabricate_empty_environment(&dir));
        let ctx = BootstrapContext::new("setup", None);
        let applying: Vec<String> = registry
            .report(&ctx)
            .into_iter()
            .map(|(name, _)| name.to_string())
            .collect();
        let mut expected = vec![names::LAYOUT_MIGRATION];
        // The wizard's GPU questions read the detected GPUs; a Mac has none
        // to ask about (#475).
        if !cfg!(target_os = "macos") {
            expected.push(names::GPU_DETECT);
        }
        assert_eq!(
            applying, expected,
            "setup must inherit the layout migration and, off macOS, the GPU \
             detection its GPU questions read, and nothing else: the wizard \
             exists to create the state every other prerequisite requires"
        );
    }

    /// A detector of a PC with an integrated and a discrete GPU, described
    /// only, counting its calls in `calls`.
    fn counting_detector(calls: Arc<AtomicUsize>) -> gpu::DetectGpus {
        Box::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let gpu = |name: &str, kind| GpuAdapter {
                name: name.to_string(),
                kind,
                backend: "vulkan".to_string(),
                pci_bus: String::new(),
            };
            GpuInventory::described(HardwareProfile::new(vec![
                gpu("AMD Radeon 780M", GpuKind::Integrated),
                gpu("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
            ]))
        })
    }

    /// The complete environment, its configuration encoding with `gpu`.
    fn fabricate_gpu_environment() -> (tempfile::TempDir, RegistryEnv) {
        let (dir, env) = fabricate_complete_environment();
        let text = std::fs::read_to_string(&env.config_path).unwrap();
        std::fs::write(
            &env.config_path,
            format!("{text}\n[texture]\ncompressor = gpu\n"),
        )
        .unwrap();
        (dir, env)
    }

    /// With `texture.compressor = gpu` the pipeline detects the GPUs once
    /// and plans them, both left in the context for `run` (#475).
    #[test]
    fn with_gpu_the_pipeline_detects_once_and_plans() {
        let (_dir, mut env) = fabricate_gpu_environment();
        let calls = Arc::new(AtomicUsize::new(0));
        env.detect_gpus = counting_detector(Arc::clone(&calls));
        let mut registry = build_registry_with(env);
        let mut ctx = BootstrapContext::new("run", None);
        let outcome = registry.enforce(&mut ctx).expect("no remediation failure");
        assert!(matches!(outcome, RunOutcome::AllSatisfied), "{outcome:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "enumerated once");
        assert_eq!(ctx.gpu_inventory().expect("detected").adapters().len(), 2);
        assert!(!ctx.gpu_plan().expect("planned").gpus.is_empty());
    }

    /// A second instance is refused before it waits for an enumeration:
    /// the GPU checks come after `no-running-instance` (#475).
    #[cfg(unix)]
    #[test]
    fn a_refused_second_instance_never_detects_the_gpus() {
        let (_dir, mut env) = fabricate_gpu_environment();
        // The lock of a process that is alive: this test's parent.
        std::fs::write(
            &env.lock_path,
            std::os::unix::process::parent_id().to_string(),
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        env.detect_gpus = counting_detector(Arc::clone(&calls));
        let mut registry = build_registry_with(env);
        let mut ctx = BootstrapContext::new("run", None);
        match registry.enforce(&mut ctx).expect("no remediation failure") {
            RunOutcome::Failed { check, .. } => assert_eq!(check, names::NO_RUNNING_INSTANCE),
            other => panic!("{other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no enumeration");
    }

    /// `diagnostics` lists the detected GPUs and runs nothing of `run`'s.
    #[test]
    fn diagnostics_inherits_the_gpu_detection() {
        let dir = tempfile::tempdir().unwrap();
        let registry = build_registry_with(fabricate_empty_environment(&dir));
        let applying: Vec<String> = registry
            .report(&BootstrapContext::new("diagnostics", None))
            .into_iter()
            .map(|(name, _)| name.to_string())
            .collect();
        assert_eq!(applying, vec![names::LAYOUT_MIGRATION, names::GPU_DETECT]);
    }

    /// `config gpu` asks about the detected GPUs and runs nothing of `run`'s
    /// (#487).
    #[test]
    fn config_gpu_inherits_the_gpu_detection() {
        let dir = tempfile::tempdir().unwrap();
        let registry = build_registry_with(fabricate_empty_environment(&dir));
        let applying: Vec<String> = registry
            .report(&BootstrapContext::new("config gpu", None))
            .into_iter()
            .map(|(name, _)| name.to_string())
            .collect();
        let mut expected = vec![names::LAYOUT_MIGRATION];
        if !cfg!(target_os = "macos") {
            expected.push(names::GPU_DETECT);
        }
        assert_eq!(applying, expected);
    }

    #[test]
    fn a_first_run_environment_still_reports_needs_setup() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = build_registry_with(fabricate_empty_environment(&dir));
        let mut ctx = BootstrapContext::new("run", None);
        let err = finish(registry.enforce(&mut ctx), &ctx).expect_err("first run blocks");
        assert!(
            matches!(err, CliError::NeedsSetup),
            "a fresh install must still print the welcome and exit 0, got {err:?}"
        );
    }

    #[test]
    fn packages_in_the_default_directory_are_not_a_first_run() {
        // `packages install` with no configuration file installs into
        // `paths::packages_dir()`. That user is not new: `run` must not greet
        // them and send them to `setup`.
        let dir = tempfile::tempdir().unwrap();
        let env = fabricate_empty_environment(&dir);
        std::fs::create_dir(&env.packages_dir).unwrap();
        let registry = build_registry_with(env);
        let first_run = registry
            .report(&BootstrapContext::new("run", None))
            .into_iter()
            .find(|(name, _)| name == names::FIRST_RUN)
            .map(|(_, status)| status);
        assert_eq!(first_run, Some(xearthlayer::preflight::Status::Satisfied));
    }

    #[test]
    fn a_corrupt_config_still_renders_as_a_config_file_error() {
        // CliError::ConfigFile carries its own help text pointing at the file.
        // Degrading it to a generic message would be a behaviour change.
        let cause = ConfigFileError::WriteError("bad ini".to_string());
        let e = PreflightError::new(names::LOAD_CONFIG, cause.to_string()).with_source(cause);
        assert!(matches!(
            remediation_to_cli_error(e),
            CliError::ConfigFile(_)
        ));
    }

    #[test]
    fn a_remediation_failure_without_a_source_is_a_plain_config_error() {
        let e = PreflightError::new(names::RESOLVE_CUSTOM_SCENERY, "nothing configured");
        match remediation_to_cli_error(e) {
            CliError::Config(msg) => assert_eq!(msg, "nothing configured"),
            other => panic!("expected Config, got {other:?}"),
        }
    }

    #[test]
    fn check_names_are_unique() {
        let all = [
            names::LAYOUT_MIGRATION,
            names::FIRST_RUN,
            names::LOAD_CONFIG,
            names::LOG_STARTUP,
            names::FD_LIMIT,
            names::CONFIG_UPGRADE,
            names::PACKAGES_INSTALLED,
            names::RESOLVE_CUSTOM_SCENERY,
            names::CUSTOM_SCENERY_EXISTS,
            names::XWORLD_PRO_DETECT,
            names::XWORLD_PRO_ORDER,
            names::XWORLD_PRO_SETUP,
            names::AIRPORT_ICAO,
            names::MACFUSE_AVAILABLE,
            names::MOUNT_VOLUME_OWNERSHIP,
            names::NO_RUNNING_INSTANCE,
            names::GPU_DETECT,
            names::GPU_SELECTION,
            names::PREFETCH_GOVERNOR,
        ];
        let mut seen: Vec<&str> = all.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(
            seen.len(),
            all.len(),
            "to_cli_error dispatches on these, so a duplicate would silently \
             reroute one check's error to another's"
        );
    }
}
