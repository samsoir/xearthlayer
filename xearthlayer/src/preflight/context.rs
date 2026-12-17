//! The context threaded through the bootstrap preflight pipeline.

use crate::config::ConfigFile;
use std::borrow::Cow;
use std::path::PathBuf;

/// Values accumulated by the bootstrap preflight pipeline.
///
/// Checks read what they need and contribute what they own. They never call one
/// another, so every field a check contributes is `Option` until that check has
/// run. A check that reads an absent field returns
/// [`Status::Unsatisfied`](super::Status) naming it, which turns a misordered
/// registry into a legible error rather than a silent `None`.
///
/// A concrete struct rather than a type-keyed store: this states the pipeline's
/// whole contract in one definition, the compiler enumerates every reader, and
/// absence is greppable. A dynamic bag hides all three.
///
/// # Inputs, not services
///
/// This carries **validated inputs**: resolved paths, the loaded configuration,
/// detected hardware. It does not carry constructed services.
/// [`service::builder`](crate::service), `service::runtime_builder` and the
/// service orchestrator already own construction and consume these values.
/// Preflight establishes preconditions; it does not start XEarthLayer.
///
/// # Library types only
///
/// Deliberately free of CLI argument types. A `clap` dependency here would make
/// the context unusable from anywhere but the binary, which is exactly the
/// coupling the generic [`Preflight`](super::Preflight) trait exists to avoid.
pub struct BootstrapContext {
    command: Cow<'static, str>,
    airport: Option<String>,
    requested_compressor: Option<crate::system::CompressorKind>,
    config: Option<ConfigFile>,
    install_location: Option<PathBuf>,
    custom_scenery_path: Option<PathBuf>,
    xworld_pro: Option<crate::xworld_pro::Detection>,
    xworld_order_accepted: bool,
    gpu_inventory: Option<crate::system::GpuInventory>,
    gpu_plan: Option<crate::system::UnitPlan>,
    /// `run --no-prefetch` and `--no-cache` (#475).
    prefetch_flags: (bool, bool),
    governor: Option<crate::prefetch::governor::GovernorChoice>,
    startup_warnings: Vec<String>,
}

impl BootstrapContext {
    /// Create a context for `command`, carrying the requested airport if any.
    pub fn new(command: impl Into<Cow<'static, str>>, airport: Option<String>) -> Self {
        Self {
            command: command.into(),
            airport,
            requested_compressor: None,
            config: None,
            install_location: None,
            custom_scenery_path: None,
            xworld_pro: None,
            xworld_order_accepted: false,
            gpu_inventory: None,
            gpu_plan: None,
            prefetch_flags: (false, false),
            governor: None,
            startup_warnings: Vec::new(),
        }
    }

    /// With the compressor the command line asked for, if any (`run
    /// --compressor`, #487): it wins over `texture.compressor` for this
    /// session.
    pub fn with_requested_compressor(
        mut self,
        compressor: Option<crate::system::CompressorKind>,
    ) -> Self {
        self.requested_compressor = compressor;
        self
    }

    /// With `run`'s prefetch flags, `--no-prefetch` and `--no-cache`
    /// (#475): either keeps prefetch off this session.
    pub fn with_prefetch_flags(mut self, no_prefetch: bool, no_cache: bool) -> Self {
        self.prefetch_flags = (no_prefetch, no_cache);
        self
    }

    /// The command being run. Checks use this to decide whether they apply.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The airport requested on the command line, if any.
    pub fn airport(&self) -> Option<&str> {
        self.airport.as_deref()
    }

    /// The loaded configuration, once a check has contributed it.
    pub fn config(&self) -> Option<&ConfigFile> {
        self.config.as_ref()
    }

    /// Where installed packages live, once a check has resolved it.
    pub fn install_location(&self) -> Option<&PathBuf> {
        self.install_location.as_ref()
    }

    /// X-Plane's Custom Scenery directory, once a check has resolved it.
    pub fn custom_scenery_path(&self) -> Option<&PathBuf> {
        self.custom_scenery_path.as_ref()
    }

    /// Contribute the loaded configuration.
    pub fn set_config(&mut self, config: ConfigFile) {
        self.config = Some(config);
    }

    /// Contribute the resolved package install location.
    pub fn set_install_location(&mut self, path: PathBuf) {
        self.install_location = Some(path);
    }

    /// Contribute the resolved Custom Scenery path.
    pub fn set_custom_scenery_path(&mut self, path: PathBuf) {
        self.custom_scenery_path = Some(path);
    }

    /// SimHeaven X-World Pro detection, contributed when `packages.xworld_pro`
    /// is on.
    pub fn xworld_pro(&self) -> Option<&crate::xworld_pro::Detection> {
        self.xworld_pro.as_ref()
    }

    /// Contribute the X-World Pro detection.
    pub fn set_xworld_pro(&mut self, detection: crate::xworld_pro::Detection) {
        self.xworld_pro = Some(detection);
    }

    /// The user chose to continue despite an X-World Pro order problem.
    pub fn xworld_order_accepted(&self) -> bool {
        self.xworld_order_accepted
    }

    /// Record that the user chose to continue despite the order problem.
    pub fn accept_xworld_order(&mut self) {
        self.xworld_order_accepted = true;
    }

    /// The session's compressor (#475, #487): the one the command line asked
    /// for, else `texture.compressor` once the configuration is
    /// contributed; `None` before that. The GPU checks and `run` read it, so
    /// the session's compressor is decided here alone.
    pub fn compressor(&self) -> Option<crate::system::CompressorKind> {
        self.requested_compressor.or_else(|| {
            self.config
                .as_ref()
                .and_then(|config| crate::system::CompressorKind::parse(&config.texture.compressor))
        })
    }

    /// The GPUs the `gpu-detect` check found (#475), once it has run.
    pub fn gpu_inventory(&self) -> Option<&crate::system::GpuInventory> {
        self.gpu_inventory.as_ref()
    }

    /// Contribute the detected GPUs.
    pub fn set_gpu_inventory(&mut self, inventory: crate::system::GpuInventory) {
        self.gpu_inventory = Some(inventory);
    }

    /// X-Plane's GPU and the GPUs XEarthLayer encodes on, as the
    /// `gpu-selection` check planned them (#475, #487), once it has run.
    pub fn gpu_plan(&self) -> Option<&crate::system::UnitPlan> {
        self.gpu_plan.as_ref()
    }

    /// Contribute the GPU plan.
    pub fn set_gpu_plan(&mut self, plan: crate::system::UnitPlan) {
        self.gpu_plan = Some(plan);
    }

    /// Why prefetch does not run this session, or `None` when it does
    /// (#475, #400): `--no-prefetch`; `--no-cache`, because prefetch fills
    /// the disk cache and with the disk tiers off its tiles would reach only
    /// the memory tier, to be evicted long before they are flown over; then
    /// `prefetch.enabled = false` once the configuration is contributed.
    /// The one statement of it: `run` and the `prefetch-governor` check read
    /// it.
    pub fn prefetch_off(&self) -> Option<&'static str> {
        match self.prefetch_flags {
            (true, _) => Some("--no-prefetch"),
            (_, true) => Some("--no-cache: prefetched tiles would reach only the memory cache"),
            _ => self
                .config
                .as_ref()
                .is_some_and(|config| !config.prefetch.enabled)
                .then_some("prefetch.enabled = false"),
        }
    }

    /// The prefetch governor the `prefetch-governor` check chose (#475), a
    /// choice the session builds; `None` before it runs, or with prefetch
    /// off.
    pub fn governor(&self) -> Option<crate::prefetch::governor::GovernorChoice> {
        self.governor
    }

    /// Contribute the governor chosen.
    pub fn set_governor(&mut self, choice: crate::prefetch::governor::GovernorChoice) {
        self.governor = Some(choice);
    }

    /// The warnings the checks reported, in order, for a front end that
    /// replaces the screen they were printed on (#326).
    pub fn startup_warnings(&self) -> &[String] {
        &self.startup_warnings
    }

    /// Record the warnings the checks reported.
    pub fn set_startup_warnings(&mut self, warnings: Vec<String>) {
        self.startup_warnings = warnings;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_are_empty_before_any_check_contributes() {
        let ctx = BootstrapContext::new("run", None);
        assert_eq!(ctx.command(), "run");
        assert!(ctx.startup_warnings().is_empty());
        assert!(ctx.airport().is_none());
        assert!(ctx.config().is_none());
        assert!(ctx.install_location().is_none());
        assert!(ctx.custom_scenery_path().is_none());
        assert!(ctx.xworld_pro().is_none());
        assert!(!ctx.xworld_order_accepted());
        assert!(ctx.gpu_inventory().is_none());
        assert!(ctx.gpu_plan().is_none());
        assert!(ctx.compressor().is_none());
        assert!(ctx.governor().is_none());
        assert_eq!(ctx.prefetch_off(), None);
    }

    fn with_prefetch(enabled: bool, no_prefetch: bool, no_cache: bool) -> BootstrapContext {
        let mut ctx = BootstrapContext::new("run", None).with_prefetch_flags(no_prefetch, no_cache);
        let mut config = ConfigFile::default();
        config.prefetch.enabled = enabled;
        ctx.set_config(config);
        ctx
    }

    /// Prefetch runs only when the configuration enables it and no flag
    /// stops it; the flags are known before the configuration (#475, the
    /// rule `run` and the `prefetch-governor` check share).
    #[test]
    fn prefetch_runs_only_when_the_config_enables_it_and_no_flag_stops_it() {
        assert_eq!(with_prefetch(true, false, false).prefetch_off(), None);
        assert_eq!(
            with_prefetch(false, false, false).prefetch_off(),
            Some("prefetch.enabled = false")
        );
        // --no-prefetch once reached only the banner, so prefetch kept running.
        assert_eq!(
            with_prefetch(true, true, false).prefetch_off(),
            Some("--no-prefetch")
        );
        assert_eq!(
            BootstrapContext::new("run", None)
                .with_prefetch_flags(true, false)
                .prefetch_off(),
            Some("--no-prefetch"),
            "known before the configuration is loaded"
        );
    }

    /// Prefetch fills the disk cache ahead of the aircraft. With the disk
    /// tiers off (#400) its tiles reach only the memory tier, where they are
    /// evicted long before they are flown over, and its regions are never
    /// confirmed.
    #[test]
    fn no_cache_turns_prefetch_off() {
        assert!(with_prefetch(true, false, true)
            .prefetch_off()
            .is_some_and(|reason| reason.contains("--no-cache")));
    }

    #[test]
    fn the_governor_choice_is_contributed() {
        use crate::prefetch::governor::GovernorChoice;
        let mut ctx = BootstrapContext::new("run", None);
        ctx.set_governor(GovernorChoice::FrameRate);
        assert_eq!(ctx.governor(), Some(GovernorChoice::FrameRate));
    }

    #[test]
    fn the_gpus_and_their_plan_are_contributed() {
        use crate::system::{GpuInventory, UnitPlan, XplaneGpu};
        let mut ctx = BootstrapContext::new("run", None);
        ctx.set_gpu_inventory(GpuInventory::default());
        let plan = UnitPlan {
            xplane: XplaneGpu::NotFound,
            gpus: Vec::new(),
            note: Some("why".to_string()),
            warnings: Vec::new(),
        };
        ctx.set_gpu_plan(plan.clone());
        assert!(ctx.gpu_inventory().is_some());
        assert_eq!(ctx.gpu_plan(), Some(&plan));
    }

    /// The session's compressor is the configuration's, once it is loaded.
    #[test]
    fn the_compressor_is_read_from_the_configuration() {
        let mut ctx = BootstrapContext::new("run", None);
        assert_eq!(ctx.compressor(), None, "nothing to read before load-config");
        let mut config = ConfigFile::default();
        config.texture.compressor = "gpu".to_string();
        ctx.set_config(config);
        assert_eq!(ctx.compressor(), Some(crate::system::CompressorKind::Gpu));
    }

    #[test]
    fn the_xworld_pro_detection_and_order_answer_are_contributed() {
        let mut ctx = BootstrapContext::new("run", None);
        ctx.set_xworld_pro(crate::xworld_pro::Detection::default());
        ctx.accept_xworld_order();
        assert!(ctx.xworld_pro().is_some());
        assert!(ctx.xworld_order_accepted());
    }

    #[test]
    fn contributions_are_visible_to_later_readers() {
        let mut ctx = BootstrapContext::new("run", Some("KSFO".to_string()));
        ctx.set_install_location(PathBuf::from("/tmp/packages"));
        ctx.set_custom_scenery_path(PathBuf::from("/tmp/Custom Scenery"));
        assert_eq!(
            ctx.install_location(),
            Some(&PathBuf::from("/tmp/packages"))
        );
        assert_eq!(
            ctx.custom_scenery_path(),
            Some(&PathBuf::from("/tmp/Custom Scenery"))
        );
        assert_eq!(ctx.airport(), Some("KSFO"));
    }

    #[test]
    fn config_is_contributed_not_loaded_by_the_context() {
        let mut ctx = BootstrapContext::new("run", None);
        ctx.set_config(ConfigFile::default());
        assert!(
            ctx.config().is_some(),
            "the context stores what a check gives it and loads nothing itself"
        );
    }

    #[test]
    fn command_accepts_a_borrowed_static_without_allocating() {
        let ctx = BootstrapContext::new("diagnostics", None);
        assert_eq!(ctx.command(), "diagnostics");
    }

    /// `run --compressor` wins over `texture.compressor` for the session,
    /// and is known before the configuration is (#487).
    #[test]
    fn the_requested_compressor_wins_over_the_configurations() {
        use crate::system::CompressorKind;
        let mut ctx = BootstrapContext::new("run", None)
            .with_requested_compressor(Some(CompressorKind::Auto));
        assert_eq!(ctx.compressor(), Some(CompressorKind::Auto));
        ctx.set_config(ConfigFile::default());
        assert_eq!(ctx.compressor(), Some(CompressorKind::Auto));
        let mut plain = BootstrapContext::new("run", None).with_requested_compressor(None);
        plain.set_config(ConfigFile::default());
        assert_eq!(
            plain.compressor(),
            Some(CompressorKind::Ispc),
            "the configuration's"
        );
    }
}
