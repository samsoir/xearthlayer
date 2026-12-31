//! Configuration management CLI commands.
//!
//! Provides `config get`, `config set`, `config list`, `config path`,
//! `config upgrade` and `config gpu` (choose the GPU X-Plane renders with
//! and XEarthLayer's, [`super::config_gpu`]) commands for viewing and
//! modifying configuration settings from the command line.

use clap::Subcommand;
use xearthlayer::config::{
    analyze_config, config_file_path, upgrade_config, ConfigKey, ConfigKeyError, MovedValue,
    MOVED_KEYS, SENSITIVE_VALUE_MASK,
};
use xearthlayer::config::{ConfigFile, ConfigUpgradeAnalysis};
use xearthlayer::preflight::BootstrapContext;

use crate::error::CliError;

/// Config subcommands.
#[derive(Debug, Subcommand)]
pub enum ConfigCommands {
    /// Get a configuration value
    Get {
        /// Configuration key in format section.key (e.g., packages.library_url)
        key: String,
    },

    /// Set a configuration value
    Set {
        /// Configuration key in format section.key (e.g., packages.library_url)
        key: String,

        /// Value to set
        value: String,
    },

    /// List all configuration settings
    List,

    /// Show the configuration file path
    Path,

    /// Upgrade configuration file to current version
    ///
    /// Adds missing settings with their default values and removes deprecated
    /// settings. Creates a timestamped backup before modifying.
    Upgrade {
        /// Show what would be changed without modifying the file
        #[arg(long)]
        dry_run: bool,
    },

    /// Choose the GPU X-Plane renders with and the GPUs XEarthLayer encodes on
    ///
    /// Lists the GPUs (name, kind, PCI address), asks which one X-Plane
    /// renders with, offers the others, and saves gpu.xplane_device,
    /// gpu.devices and, when GPUs are chosen, texture.compressor = auto.
    /// Without a terminal it prints the GPUs and the settings.
    Gpu,
}

/// Run a config subcommand.
pub fn run(command: ConfigCommands, ctx: &BootstrapContext) -> Result<(), CliError> {
    match command {
        ConfigCommands::Get { key } => run_get(&key),
        ConfigCommands::Set { key, value } => run_set(&key, &value),
        ConfigCommands::List => run_list(),
        ConfigCommands::Path => run_path(),
        ConfigCommands::Upgrade { dry_run } => run_upgrade(dry_run),
        ConfigCommands::Gpu => super::config_gpu::run(ctx),
    }
}

/// `key` as a configuration key, or an error that says where a key that
/// moved (`MOVED_KEYS`, #487) lives now.
fn parse_key(key: &str) -> Result<ConfigKey, CliError> {
    key.parse().map_err(|_| {
        CliError::Config(match MOVED_KEYS.iter().find(|moved| moved.from == key) {
            Some(moved) => format!(
                "Unknown configuration key '{key}': it moved to '{}'.",
                moved.to
            ),
            None => format!(
                "Unknown configuration key '{key}'. Use 'xearthlayer config list' to see available keys."
            ),
        })
    })
}

/// Get a configuration value.
fn run_get(key: &str) -> Result<(), CliError> {
    let value = get_in(&config_file_path(), key, cfg!(target_os = "macos"))?;

    if value.is_empty() {
        println!("(not set)");
    } else {
        println!("{}", value);
    }

    Ok(())
}

/// `key`'s value in the configuration file at `path`, on a Mac (`apple`)
/// or another platform. A key that does not apply there (the `[gpu]` keys
/// on a Mac, `ConfigKey::applies_on`) is refused as `config set` refuses
/// it, rather than answered with a default nothing reads.
fn get_in(path: &std::path::Path, key: &str, apple: bool) -> Result<String, CliError> {
    let config_key = parse_key(key)?;
    if !config_key.applies_on(apple) {
        return Err(CliError::Config(
            ConfigKeyError::NotOnThisPlatform(config_key.name().to_string()).to_string(),
        ));
    }
    let config = super::common::load_config_from_on(path, apple)?;
    Ok(config_key.get(&config))
}

/// Set a configuration value.
fn run_set(key: &str, value: &str) -> Result<(), CliError> {
    let config_key = parse_key(key)?;

    set_in(&config_file_path(), key, value)?;
    println!("Set {} = {}", config_key.name(), value);
    Ok(())
}

/// Set `key` to `value` in the configuration file at `path`. A file that does
/// not parse is left as it is (#401).
fn set_in(path: &std::path::Path, key: &str, value: &str) -> Result<(), CliError> {
    set_in_on(path, key, value, cfg!(target_os = "macos"))
}

/// [`set_in`] on a Mac (`apple`) or another platform: a key that does not
/// apply there is refused (`ConfigKey::set_on`).
fn set_in_on(path: &std::path::Path, key: &str, value: &str, apple: bool) -> Result<(), CliError> {
    let config_key = parse_key(key)?;
    let mut config = super::common::load_config_from_on(path, apple)?;
    config_key
        .set_on(&mut config, value, apple)
        .map_err(|e| CliError::Config(e.to_string()))?;
    config.save_to_on(path, apple)?;
    Ok(())
}

/// List all configuration settings.
fn run_list() -> Result<(), CliError> {
    let config = super::common::load_config()?;

    println!("Configuration Settings");
    println!("======================");
    println!();

    let mut current_section = "";

    for key in ConfigKey::all().iter().filter(|k| k.applies()) {
        let section = key.section();

        // Print section header when section changes
        if section != current_section {
            if !current_section.is_empty() {
                println!();
            }
            println!("[{}]", section);
            current_section = section;
        }

        let raw_value = key.get(&config);
        let key_name = key.key_name();

        // Mask credentials so the output is safe to paste into bug
        // reports. `(not set)` shows through unmasked because absence
        // isn't a leak and is informative for users debugging
        // "why isn't my Google provider working." See issue #162.
        let display_value = if raw_value.is_empty() {
            "(not set)".to_string()
        } else if key.is_sensitive() {
            SENSITIVE_VALUE_MASK.to_string()
        } else {
            raw_value
        };

        println!("  {} = {}", key_name, display_value);
    }

    Ok(())
}

/// Show the configuration file path.
fn run_path() -> Result<(), CliError> {
    println!("{}", config_file_path().display());
    Ok(())
}

/// What to do after a GPU setting moved (#487): say which GPU X-Plane
/// renders with, which 0.5.1 never asked.
fn moved_hint(moved: &[MovedValue]) -> Option<&'static str> {
    moved
        .iter()
        .any(|m| m.to.starts_with("gpu."))
        .then_some("Run 'xearthlayer config gpu' to say which GPU X-Plane renders with.")
}

/// The lines `config upgrade` shows of what it will change: what is added
/// (with the value written), removed, folded, moved, rewritten, and not kept.
/// `upgraded` is the file as the upgrade writes it.
fn upgrade_preview(analysis: &ConfigUpgradeAnalysis, upgraded: &ConfigFile) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if !analysis.missing_keys.is_empty() {
        let _ = writeln!(
            out,
            "Missing settings to add ({}):",
            analysis.missing_keys.len()
        );
        for key_name in &analysis.missing_keys {
            if let Ok(config_key) = key_name.parse::<ConfigKey>() {
                let _ = writeln!(out, "  + {} = {}", key_name, config_key.get(&upgraded));
            } else {
                let _ = writeln!(out, "  + {}", key_name);
            }
        }
        out.push('\n');
    }

    if !analysis.deprecated_keys.is_empty() {
        let _ = writeln!(
            out,
            "Deprecated settings to remove ({}):",
            analysis.deprecated_keys.len()
        );
        for key in &analysis.deprecated_keys {
            let _ = writeln!(out, "  - {}", key);
        }
        out.push('\n');
    }

    if !analysis.folded_values.is_empty() {
        let _ = writeln!(
            out,
            "Settings that move to another setting ({}):",
            analysis.folded_values.len()
        );
        for fold in &analysis.folded_values {
            let _ = writeln!(out, "  ~ {}", fold.describe());
        }
        out.push('\n');
    }

    if !analysis.moved_values.is_empty() {
        let _ = writeln!(
            out,
            "Settings that moved ({}):",
            analysis.moved_values.len()
        );
        for moved in &analysis.moved_values {
            let _ = writeln!(out, "  ~ {}", moved.describe());
        }
        if let Some(hint) = moved_hint(&analysis.moved_values) {
            let _ = writeln!(out, "  {hint}");
        }
        out.push('\n');
    }

    if !analysis.migrated_values.is_empty() {
        let _ = writeln!(
            out,
            "Retired values to rewrite ({}):",
            analysis.migrated_values.len()
        );
        for retired in &analysis.migrated_values {
            let _ = writeln!(
                out,
                "  ~ {} = {} -> {}",
                retired.key, retired.value, retired.replacement
            );
        }
        out.push('\n');
    }

    if !analysis.unknown_keys.is_empty() {
        let _ = writeln!(out, "Unknown settings (not kept; the backup has them):");
        for key in &analysis.unknown_keys {
            let _ = writeln!(out, "  ? {}", key);
        }
        out.push('\n');
    }
    out
}

/// Upgrade configuration file to current version.
fn run_upgrade(dry_run: bool) -> Result<(), CliError> {
    let path = config_file_path();

    if !path.exists() {
        println!("No configuration file found at {}", path.display());
        println!("Run 'xearthlayer init' to create one.");
        return Ok(());
    }

    // Analyze first to show what will change
    let analysis = analyze_config(&path).map_err(|e| CliError::Config(e.to_string()))?;

    if !analysis.needs_upgrade {
        println!("Configuration is up to date.");
        return Ok(());
    }

    // Display analysis
    println!("Configuration Upgrade Analysis");
    println!("==============================");
    println!();

    // The values the upgrade writes: a missing key that a retired one moved
    // to (#487) or folded into shows that value, not its default. Read only
    // when there is a missing key to show.
    let upgraded = if analysis.missing_keys.is_empty() {
        ConfigFile::default()
    } else {
        super::common::load_config_from(&path)?
    };
    print!("{}", upgrade_preview(&analysis, &upgraded));

    if dry_run {
        println!("[DRY RUN] No changes made.");
        return Ok(());
    }

    // Perform upgrade
    let result = upgrade_config(&path, false).map_err(|e| CliError::Config(e.to_string()))?;

    println!("Upgrade complete!");
    if let Some(backup) = result.backup_path {
        println!("Backup created: {}", backup.display());
    }
    println!(
        "Added {} setting(s), removed {} deprecated setting(s), rewrote {} retired value(s).",
        result.added_keys.len(),
        result.removed_keys.len(),
        result.migrated_values.len()
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::common::load_config_from;

    /// #401: a file the parser refuses must not be replaced by the defaults
    /// with one setting changed, which is what `config set` did when it
    /// loaded with `unwrap_or_default` and saved.
    #[test]
    fn set_leaves_a_config_file_that_does_not_parse_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        let original = "[provider]\ntype = go2\n\n[cache]\ndds_disk_ratio = 1.5\n";
        std::fs::write(&path, original).unwrap();

        assert!(set_in(&path, "cache.dds_disk_ratio", "0.6").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn set_keeps_every_other_setting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        std::fs::write(&path, "[provider]\ntype = go2\n").unwrap();

        set_in(&path, "cache.dds_disk_ratio", "0.5").unwrap();

        let config = ConfigFile::load_from(&path).unwrap();
        assert_eq!(config.provider.provider_type, "go2");
        assert_eq!(config.cache.dds_disk_ratio, 0.5);
    }

    /// A key that moved (`MOVED_KEYS`) is refused naming its new home, for
    /// `get` and `set` alike (#487); any other unknown key is not.
    #[test]
    fn a_moved_key_names_the_key_it_moved_to() {
        let error = parse_key("texture.gpu_device").unwrap_err().to_string();
        assert!(
            error.contains("texture.gpu_device") && error.contains("gpu.devices"),
            "{error}"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        let error = set_in(&path, "texture.gpu_device", "discrete")
            .unwrap_err()
            .to_string();
        assert!(error.contains("gpu.devices"), "{error}");
        let other = parse_key("texture.no_such_key").unwrap_err().to_string();
        assert!(!other.contains("moved"), "{other}");
        assert!(parse_key("gpu.devices").is_ok());
    }

    /// On a Mac `config get` refuses the `[gpu]` keys as `config set` does
    /// (`ConfigKey::applies_on`), rather than print a default nothing reads;
    /// elsewhere, and for every other key, it answers.
    #[test]
    fn get_refuses_a_key_that_does_not_apply_on_this_platform() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        std::fs::write(&path, "[gpu]\ndevices = RTX 4090\n").unwrap();
        for key in ["gpu.devices", "gpu.xplane_device"] {
            let refused = get_in(&path, key, true).unwrap_err().to_string();
            let set_refused = set_in_on(&path, key, "discrete", true)
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains(key) && refused.contains("macOS"),
                "{refused}"
            );
            assert_eq!(refused, set_refused, "get refuses as set does");
        }
        assert_eq!(get_in(&path, "gpu.devices", false).unwrap(), "RTX 4090");
        assert_eq!(get_in(&path, "texture.compressor", true).unwrap(), "ispc");
    }

    /// `config upgrade` suggests `config gpu` after a GPU setting moved, and
    /// only then (#487).
    #[test]
    fn a_moved_gpu_setting_suggests_config_gpu() {
        let moved = |to: &'static str| MovedValue {
            from: "texture.gpu_device",
            to,
            value: "integrated".to_string(),
            becomes: Some("auto".to_string()),
        };
        assert!(moved_hint(&[moved("gpu.devices")])
            .is_some_and(|h| h.contains("xearthlayer config gpu")));
        assert_eq!(moved_hint(&[]), None);
        assert_eq!(moved_hint(&[moved("cache.directory")]), None);
    }

    /// The preview of the upgrade of `contents` on this platform.
    fn preview_of(contents: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ini");
        std::fs::write(&path, contents).unwrap();
        let analysis = analyze_config(&path).unwrap();
        let upgraded = load_config_from(&path).unwrap();
        upgrade_preview(&analysis, &upgraded)
    }

    /// A missing setting that a retired one moved to shows the value the
    /// upgrade writes, not the default it replaces (#487).
    #[test]
    fn the_upgrade_preview_shows_the_value_a_moved_setting_writes() {
        if cfg!(target_os = "macos") {
            // A Mac writes no [gpu] section.
            return;
        }
        let p = preview_of(
            "[general]\nlayout_version = 1\n\n[texture]\ncompressor = gpu\ngpu_device = discrete\n",
        );

        assert!(p.contains("+ gpu.devices = discrete"), "{p}");
        assert!(!p.contains("gpu.devices = auto"), "{p}");
    }

    /// `config upgrade` rewrites the whole file, so a setting it does not
    /// know is not kept; the preview says so.
    #[test]
    fn the_upgrade_preview_says_unknown_settings_are_not_kept() {
        let p = preview_of("[general]\nlayout_version = 1\nno_such_setting = 1\n");

        assert!(p.contains("? general.no_such_setting"), "{p}");
        assert!(p.contains("not kept"), "{p}");
        assert!(!p.contains("will be preserved"), "{p}");
    }

    #[test]
    fn the_upgrade_preview_lists_a_deprecated_setting_to_remove() {
        let p = preview_of("[general]\nlayout_version = 1\n\n[texture]\ngpu_device = auto\n");

        assert!(p.contains("Deprecated settings to remove"), "{p}");
        assert!(p.contains("- texture.gpu_device"), "{p}");
    }
}
