//! The #353 diagnostic connection cap, read from the environment.
//!
//! A binary of its own with a single test: it sets an environment variable,
//! and the cap is read once per process.

use xearthlayer::config::{diagnostic_cap, NetworkLevel, DIAGNOSTIC_CAP_VAR};

#[test]
fn the_environment_caps_every_connection_limit() {
    std::env::set_var(DIAGNOSTIC_CAP_VAR, "64");

    assert_eq!(diagnostic_cap(), Some(64));
    // The demand and prefetch lanes' HTTP permits and the idle pool are all
    // 1,024 scaled by the level.
    for level in NetworkLevel::ALL {
        assert_eq!(level.scale(1024), 64, "{level}");
    }
    // Package part downloads are already below the cap.
    assert_eq!(NetworkLevel::Low.scale(5), 4);
}
