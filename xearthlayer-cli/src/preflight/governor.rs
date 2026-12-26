//! The prefetch governor check (#475): for a `run` whose prefetch runs, it
//! chooses the governor that limits prefetch while X-Plane is short of
//! frames, and contributes the choice; the session builds it
//! (`xearthlayer::prefetch::governor`). The frame-rate governor is the one
//! choice this release has. A frame rate that has not arrived is the
//! governor's normal waiting state, so nothing here warns.

use std::borrow::Cow;

use xearthlayer::prefetch::governor::GovernorChoice;
use xearthlayer::preflight::{BootstrapContext, Preflight, PreflightError, Remedy, Status};

use super::names;

/// Chooses the prefetch governor for a `run` whose prefetch runs.
pub struct PrefetchGovernorCheck;

impl Preflight<BootstrapContext> for PrefetchGovernorCheck {
    fn name(&self) -> Cow<'static, str> {
        names::PREFETCH_GOVERNOR.into()
    }

    /// For `run` while prefetch runs this session
    /// ([`BootstrapContext::prefetch_off`]), and while the configuration is
    /// unknown, so `inspect` names it rather than the check silently not
    /// running.
    fn applies(&self, ctx: &BootstrapContext) -> bool {
        ctx.command() == "run" && ctx.prefetch_off().is_none()
    }

    fn inspect(&self, ctx: &BootstrapContext) -> Status {
        if ctx.config().is_none() {
            return Status::unsatisfied("configuration has not been loaded");
        }
        if ctx.governor().is_some() {
            Status::Satisfied
        } else {
            Status::unsatisfied("no prefetch governor has been chosen yet").remediable()
        }
    }

    fn remediate(
        &self,
        ctx: &mut BootstrapContext,
    ) -> Result<Remedy<BootstrapContext>, PreflightError> {
        ctx.set_governor(GovernorChoice::FrameRate);
        Ok(Remedy::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xearthlayer::config::ConfigFile;

    fn run_ctx(enabled: bool, no_prefetch: bool, no_cache: bool) -> BootstrapContext {
        let mut ctx = BootstrapContext::new("run", None).with_prefetch_flags(no_prefetch, no_cache);
        let mut config = ConfigFile::default();
        config.prefetch.enabled = enabled;
        ctx.set_config(config);
        ctx
    }

    /// For a `run` whose prefetch runs, in every compressor; not when a
    /// flag or the configuration turns prefetch off, and never for another
    /// command.
    #[test]
    fn it_applies_to_a_run_whose_prefetch_runs() {
        let check = PrefetchGovernorCheck;
        assert!(check.applies(&run_ctx(true, false, false)));
        assert!(!check.applies(&run_ctx(true, true, false)), "--no-prefetch");
        assert!(!check.applies(&run_ctx(true, false, true)), "--no-cache");
        assert!(
            !check.applies(&run_ctx(false, false, false)),
            "prefetch.enabled = false"
        );
        for command in ["setup", "diagnostics", "config gpu"] {
            assert!(
                !check.applies(&BootstrapContext::new(command, None)),
                "{command}"
            );
        }
        assert!(
            check.applies(&BootstrapContext::new("run", None)),
            "an unknown configuration is no reason to skip"
        );
    }

    /// The frame-rate governor is chosen and contributed; a waiting frame
    /// rate is its normal state, so there is nothing to warn about.
    #[test]
    fn it_contributes_the_frame_rate_governor() {
        let check = PrefetchGovernorCheck;
        let mut ctx = run_ctx(true, false, false);
        assert!(matches!(
            check.inspect(&ctx),
            Status::Unsatisfied {
                remediable: true,
                ..
            }
        ));
        check.remediate(&mut ctx).unwrap();
        assert_eq!(ctx.governor(), Some(GovernorChoice::FrameRate));
        assert_eq!(check.inspect(&ctx), Status::Satisfied);
    }

    /// A misordered registry names the missing configuration.
    #[test]
    fn a_missing_configuration_is_named() {
        match PrefetchGovernorCheck.inspect(&BootstrapContext::new("run", None)) {
            Status::Unsatisfied {
                reason,
                remediable: false,
                ..
            } => assert!(reason.contains("configuration"), "{reason}"),
            other => panic!("{other:?}"),
        }
    }
}
