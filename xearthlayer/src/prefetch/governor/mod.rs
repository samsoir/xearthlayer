//! Prefetch governors (#475): limit the rate prefetch tiles enter the
//! prefetch lane when the simulator shows that prefetch costs it, and only
//! then. Demand tiles are never limited.
//!
//! A governor is an interface ([`PrefetchGovernor`]): it is shown an
//! [`Observation`] and answers a [`Limit`], and reports a
//! [`GovernorStatus`] with a traffic light for the dashboard. It sees
//! nothing else and touches nothing else, so one can be chosen at startup
//! ([`GovernorChoice`], by the `prefetch-governor` preflight check) and
//! others brought later. [`FrameRateGovernor`] is the one this release
//! ships. [`GovernorDriver`] feeds a governor and applies its limit to the
//! prefetch lane's admission.

mod driver;
mod frame_rate;

use std::time::Instant;

pub use driver::{
    observation, Connected, GovernorDriver, GovernorReading, GovernorView, DRIVER_PERIOD,
};
pub use frame_rate::{
    FrameRateGovernor, CUT_AFTER, FLOOR, FLOOR_HOLD, FLOOR_HOLD_STEP, FRAME_RATE_THRESHOLD,
    OWN_RATE_MARGIN, RAISE_CREDIT_CAP, RAISE_EVERY, RAISE_STEP, REFERENCE_WINDOW,
};

/// What a governor is shown, every half second.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct Observation {
    /// When it was taken.
    pub at: Instant,
    /// X-Plane's frame rate, `None` when it has not arrived.
    pub frame_rate: Option<u16>,
    /// Whether the frame rate can be trusted: X-Plane connected and not
    /// paused, in replay or loading scenery.
    pub trusted: bool,
    /// Prefetch tiles admitted since the last observation.
    pub admitted: u64,
}

impl Observation {
    /// At `at`, `admitted` prefetch tiles since the last, and no frame rate.
    pub fn new(at: Instant, admitted: u64) -> Self {
        Self {
            at,
            frame_rate: None,
            trusted: false,
            admitted,
        }
    }

    /// With X-Plane's frame rate, trusted or not.
    pub fn with_frame_rate(mut self, frame_rate: Option<u16>, trusted: bool) -> Self {
        self.frame_rate = frame_rate;
        self.trusted = trusted;
        self
    }
}

/// How fast prefetch tiles may enter the prefetch lane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Limit {
    /// As fast as they come.
    Open,
    /// At most this many tiles a second.
    TilesPerSecond(f64),
}

impl Limit {
    /// The rate, `None` when open.
    pub fn tiles_per_second(self) -> Option<f64> {
        match self {
            Self::Open => None,
            Self::TilesPerSecond(rate) => Some(rate),
        }
    }
}

/// A governor's traffic light, as every governor reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GovernorLight {
    /// No signal to act on: X-Plane not started, paused, in replay or
    /// loading scenery, or the Web API off.
    #[default]
    Grey,
    /// Active, not limiting.
    Green,
    /// Limiting.
    Yellow,
    /// Limiting at its maximum.
    Red,
}

/// What a governor is doing, for the dashboard and the log.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GovernorStatus {
    /// What it is doing, in one of four: every other question about a
    /// status ([`is_limiting`](Self::is_limiting), the summary, the sample
    /// word) is answered from it.
    pub light: GovernorLight,
    /// The limit, tiles a second, while it limits.
    pub limit: Option<f64>,
    /// That limit as a share of the governor's reference (0.25 for 25%),
    /// while it limits: for [`FrameRateGovernor`], the session's high-water
    /// mark of the rate prefetch ran at.
    pub share: Option<f64>,
    /// Anything else it has to say.
    pub note: Option<String>,
}

/// What a governor says while it has no signal to act on: X-Plane is not
/// running, or is paused, in replay or loading scenery.
pub const WAITING_NOTE: &str = "waiting for X-Plane";

impl GovernorStatus {
    /// No signal yet: the normal state until X-Plane reports a frame rate,
    /// and while it is paused or loading.
    pub fn waiting() -> Self {
        Self {
            note: Some(WAITING_NOTE.to_string()),
            ..Self::default()
        }
    }

    /// Whether it limits prefetch now: its light is yellow or red. The one
    /// statement of it: the summary, the dashboard's `Throttled (frame
    /// rate)` and the colour of its column ask here.
    pub fn is_limiting(&self) -> bool {
        matches!(self.light, GovernorLight::Yellow | GovernorLight::Red)
    }

    /// The column's text, by the light: the note alone while grey,
    /// `active, open` while green, `active, limiting 25%` (or `active,
    /// limiting 2.5 tiles/s`, to one decimal, when the governor gives no
    /// share) while it limits, then a note after a comma. Short, to fit
    /// the dashboard's governor column beside the unit lines.
    pub fn summary(&self) -> String {
        let state = if self.is_limiting() {
            match (self.share, self.limit) {
                (Some(share), _) => {
                    format!("active, limiting {}%", (share * 100.0).round() as u32)
                }
                (None, Some(limit)) => format!("active, limiting {limit:.1} tiles/s"),
                (None, None) => "active, limiting".to_string(),
            }
        } else if self.light == GovernorLight::Green {
            "active, open".to_string()
        } else {
            return self.note.clone().unwrap_or_else(|| "waiting".to_string());
        };
        match &self.note {
            Some(note) => format!("{state}, {note}"),
            None => state,
        }
    }

    /// One word for the `Prefetch sample` log line, by the light: red is
    /// the governor's maximum, whatever that is for it.
    pub fn sample_state(&self) -> &'static str {
        match self.light {
            GovernorLight::Grey => "waiting",
            GovernorLight::Green => "open",
            GovernorLight::Yellow => "limiting",
            GovernorLight::Red => "maximum",
        }
    }
}

/// A prefetch governor. Object safe: the session holds a
/// `Box<dyn PrefetchGovernor>` built from a [`GovernorChoice`].
pub trait PrefetchGovernor: Send {
    /// Its name on the dashboard and in the log: `frame rate`.
    fn name(&self) -> &'static str;

    /// The limit, given what is observed now.
    fn observe(&mut self, observation: &Observation) -> Limit;

    /// What it is doing now.
    fn status(&self) -> GovernorStatus;
}

/// Which governor a session runs, as preflight chooses it: a choice, not a
/// governor, so the bootstrap context carries no service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GovernorChoice {
    /// [`FrameRateGovernor`].
    FrameRate,
}

impl GovernorChoice {
    /// The governor chosen.
    pub fn build(self) -> Box<dyn PrefetchGovernor> {
        match self {
            Self::FrameRate => Box::new(FrameRateGovernor::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The status reads as the dashboard's column and the sample line show
    /// it.
    #[test]
    fn a_status_reads_as_its_light_and_its_limit() {
        // Short enough for the Processors pane's governor column, with its
        // four-space indent (#475).
        assert_eq!(GovernorStatus::waiting().summary(), "waiting for X-Plane");
        assert_eq!(WAITING_NOTE, "waiting for X-Plane");
        let limiting = GovernorStatus {
            light: GovernorLight::Yellow,
            limit: Some(20.0),
            share: Some(0.25),
            note: None,
        };
        assert_eq!(limiting.summary(), "active, limiting 25%");
        assert_eq!(limiting.sample_state(), "limiting");
        assert!(limiting.is_limiting());
        let noted = GovernorStatus {
            note: Some("road lights pending".to_string()),
            ..limiting
        };
        assert_eq!(noted.summary(), "active, limiting 25%, road lights pending");
        // A governor with no share is read by its limit, and red is named
        // for any governor.
        let unshared = GovernorStatus {
            light: GovernorLight::Red,
            limit: Some(2.5),
            share: None,
            note: None,
        };
        assert_eq!(unshared.summary(), "active, limiting 2.5 tiles/s");
        assert_eq!(unshared.sample_state(), "maximum");
        assert!(unshared.is_limiting(), "red limits too");
        // Waiting and open do not limit.
        assert!(!GovernorStatus::waiting().is_limiting());
        let open = GovernorStatus {
            light: GovernorLight::Green,
            ..GovernorStatus::default()
        };
        assert!(!open.is_limiting());
        assert_eq!(open.summary(), "active, open");
        assert_eq!(open.sample_state(), "open");
        // The figure is rounded to one decimal, to fit the column.
        let unrounded = GovernorStatus {
            limit: Some(2.4567),
            ..unshared.clone()
        };
        assert_eq!(unrounded.summary(), "active, limiting 2.5 tiles/s");
        assert_eq!(Limit::TilesPerSecond(2.5).tiles_per_second(), Some(2.5));
        assert_eq!(Limit::Open.tiles_per_second(), None);
    }

    /// A governor is chosen as a value and built as a trait object: the
    /// interface is object safe, and the frame-rate governor starts waiting.
    #[test]
    fn the_choice_builds_its_governor() {
        let governor: Box<dyn PrefetchGovernor> = GovernorChoice::FrameRate.build();
        assert_eq!(governor.name(), "frame rate");
        assert_eq!(governor.status(), GovernorStatus::waiting());
    }
}
