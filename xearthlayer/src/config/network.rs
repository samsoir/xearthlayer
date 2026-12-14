//! How hard XEarthLayer pushes the local network (#367).
//!
//! Each limit on network connections is written for capable equipment: up to
//! 1,024 chunk requests in flight on each executor lane, and as many idle
//! connections kept per imagery host. Some home routers and modems drop the
//! whole network when their connection tracking table fills, rather than
//! refusing new connections. `network.connections` lowers every limit by the
//! same fraction, so one setting covers the imagery lanes and the package
//! downloads alike. It is a level, not a number, in keeping with the rule
//! that concurrency is derived rather than tuned.
//!
//! An ISP box that dropped the network at 820 connections per lane held at
//! 256 through a whole scene load (#353), so `low` opens 256 and `medium`
//! sits between it and `high`.

use std::fmt;
use std::str::FromStr;

/// The values `network.connections` accepts.
pub const NETWORK_CONNECTIONS_VALUES: &[&str] = &["max", "high", "medium", "low"];

/// How many of XEarthLayer's usual network connections to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkLevel {
    /// Every limit as designed: up to 1,024 connections per lane, for
    /// prosumer or enterprise network hardware.
    Max,
    /// 75% of each limit, for capable home routers. The default.
    #[default]
    High,
    /// Half of each limit, for ISP boxes and mid-range home routers.
    Medium,
    /// A quarter of each limit, for older or low spec routers and for any
    /// network that drops while XEarthLayer downloads.
    Low,
}

impl NetworkLevel {
    /// Every level, fastest first.
    pub const ALL: [NetworkLevel; 4] = [
        NetworkLevel::Max,
        NetworkLevel::High,
        NetworkLevel::Medium,
        NetworkLevel::Low,
    ];

    /// The share of each limit this level opens, in percent, from field
    /// testing of where home routers and ISP boxes drop out (#367, #353).
    /// High and Low were 80% and 65% in 0.5.1, and two thirds and one third
    /// before that.
    pub fn percent(self) -> usize {
        match self {
            NetworkLevel::Max => 100,
            NetworkLevel::High => 75,
            NetworkLevel::Medium => 50,
            NetworkLevel::Low => 25,
        }
    }

    /// `limit` at this level: [`percent`](Self::percent) of it, rounded up
    /// and never below one, so a limit of one still allows a connection.
    pub fn scale(self, limit: usize) -> usize {
        (limit * self.percent()).div_ceil(100).max(1)
    }

    /// The name `config.ini` uses.
    pub fn name(self) -> &'static str {
        match self {
            NetworkLevel::Max => "max",
            NetworkLevel::High => "high",
            NetworkLevel::Medium => "medium",
            NetworkLevel::Low => "low",
        }
    }
}

impl fmt::Display for NetworkLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for NetworkLevel {
    type Err = String;

    /// Case-insensitive, as every enumerated setting is.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        NetworkLevel::ALL
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(s.trim()))
            .ok_or_else(|| format!("must be one of: {}", NETWORK_CONNECTIONS_VALUES.join(", ")))
    }
}

impl super::ConfigFile {
    /// Parallel part downloads for package installs: `packages.concurrent_downloads`
    /// at the `network.connections` level. The one place the package manager
    /// and the package commands read it from.
    pub fn package_downloads(&self) -> usize {
        self.network
            .connections
            .scale(self.packages.concurrent_downloads)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigFile;

    #[test]
    fn package_downloads_scale_the_configured_value() {
        let at = |parts, level| {
            let mut config = ConfigFile::default();
            config.packages.concurrent_downloads = parts;
            config.network.connections = level;
            config.package_downloads()
        };
        assert_eq!(at(5, NetworkLevel::Max), 5);
        // 75% of 5 is 3.75, 50% is 2.5 and 25% is 1.25, each rounded up.
        assert_eq!(at(5, NetworkLevel::High), 4);
        assert_eq!(at(5, NetworkLevel::Medium), 3);
        assert_eq!(at(5, NetworkLevel::Low), 2);
        assert_eq!(at(10, NetworkLevel::High), 8);
        assert_eq!(at(10, NetworkLevel::Medium), 5);
        assert_eq!(at(10, NetworkLevel::Low), 3);
    }

    #[test]
    fn max_keeps_every_limit() {
        for limit in [1, 5, 10, 1024] {
            assert_eq!(NetworkLevel::Max.scale(limit), limit);
        }
    }

    #[test]
    fn high_is_75_percent_rounded_up() {
        assert_eq!(NetworkLevel::High.scale(1024), 768);
        assert_eq!(NetworkLevel::High.scale(10), 8);
        assert_eq!(NetworkLevel::High.scale(5), 4);
        assert_eq!(NetworkLevel::High.scale(3), 3);
        assert_eq!(NetworkLevel::High.scale(1), 1);
    }

    #[test]
    fn medium_is_50_percent_rounded_up() {
        assert_eq!(NetworkLevel::Medium.scale(1024), 512);
        assert_eq!(NetworkLevel::Medium.scale(10), 5);
        assert_eq!(NetworkLevel::Medium.scale(5), 3);
        assert_eq!(NetworkLevel::Medium.scale(3), 2);
        assert_eq!(NetworkLevel::Medium.scale(1), 1);
    }

    #[test]
    fn low_is_25_percent_rounded_up() {
        // 256 per lane is the limit an ISP box that dropped the network at
        // `high` held through a whole scene load (#353).
        assert_eq!(NetworkLevel::Low.scale(1024), 256);
        assert_eq!(NetworkLevel::Low.scale(20), 5);
        assert_eq!(NetworkLevel::Low.scale(10), 3);
        assert_eq!(NetworkLevel::Low.scale(5), 2);
        assert_eq!(NetworkLevel::Low.scale(3), 1);
        assert_eq!(NetworkLevel::Low.scale(1), 1);
    }

    #[test]
    fn no_level_ever_allows_zero_connections() {
        for level in NetworkLevel::ALL {
            assert_eq!(level.scale(0), 1, "{level}");
        }
    }

    #[test]
    fn levels_never_exceed_max_and_are_ordered() {
        for limit in 1..=1024 {
            let scaled = NetworkLevel::ALL.map(|level| level.scale(limit));
            assert!(
                scaled.windows(2).all(|pair| pair[1] <= pair[0]),
                "limit {limit}: {scaled:?}"
            );
            assert_eq!(scaled[0], limit, "max keeps the limit");
        }
    }

    #[test]
    fn the_default_is_high() {
        // Max overwhelms many home routers (#353); High is what most users have.
        assert_eq!(NetworkLevel::default(), NetworkLevel::High);
    }

    #[test]
    fn names_parse_back_case_insensitively() {
        for level in NetworkLevel::ALL {
            assert_eq!(level.name().parse::<NetworkLevel>(), Ok(level));
            assert_eq!(
                level.name().to_uppercase().parse::<NetworkLevel>(),
                Ok(level)
            );
        }
        assert_eq!(NETWORK_CONNECTIONS_VALUES, ["max", "high", "medium", "low"]);
        assert_eq!(
            NETWORK_CONNECTIONS_VALUES,
            NetworkLevel::ALL.map(NetworkLevel::name),
            "the accepted values are the levels, fastest first"
        );
    }

    #[test]
    fn an_unknown_level_is_refused_with_the_choices() {
        let err = "turbo".parse::<NetworkLevel>().unwrap_err();
        assert_eq!(err, "must be one of: max, high, medium, low");
    }
}
