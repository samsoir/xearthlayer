//! Interactive setup wizard implementation.
//!
//! Guides users through initial XEarthLayer configuration using
//! dialoguer prompts for a friendly terminal experience.
//!
//! # Architecture
//!
//! This module handles only the **presentation layer** (TUI prompts and formatting).
//! All business logic lives in the core library:
//!
//! - System detection: [`xearthlayer::system::SystemInfo`]
//! - Recommendations: [`xearthlayer::system::RecommendedSettings`]
//! - GPUs: detected by the `gpu-detect` preflight check (`crate::preflight::gpu`), never here
//! - X-Plane detection: [`xearthlayer::config::detect_scenery_dir`]
//! - Configuration: [`xearthlayer::config::ConfigFile`]

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use console::style;
use dialoguer::{theme::ColorfulTheme, Confirm, Input, MultiSelect, Password, Select};

use xearthlayer::config::{
    config_file_path, detect_scenery_dir, format_size, ConfigFile, NetworkLevel,
    SceneryDetectionResult, GB, MB,
};
use xearthlayer::provider::catalog::{find as find_provider, PROVIDERS};
use xearthlayer::system::{
    parse_gpu_devices, resolve_gpus, xplane_gpu, CompressorKind, DefaultEncoderPolicy,
    EncoderPolicy, GpuAdapter, GpuInventory, GpuKind, HardwareProfile, SystemInfo, XplaneGpu,
    GPU_DEVICES_AUTO, MIN_DISK_CACHE_BYTES, MIN_MEMORY_CACHE_BYTES,
};

use crate::error::CliError;

/// Configuration result from the setup wizard.
#[derive(Debug)]
pub struct SetupConfig {
    /// X-Plane Custom Scenery directory
    pub xplane_scenery_dir: Option<PathBuf>,
    /// Package installation directory
    pub package_dir: PathBuf,
    /// Cache directory
    pub cache_dir: PathBuf,
    /// Memory cache size in bytes
    pub memory_cache_size: usize,
    /// Disk cache size in bytes
    pub disk_cache_size: usize,
    /// Fraction of disk cache budget allocated to encoded DDS tiles
    pub dds_disk_ratio: f64,
    /// `texture.compressor`: "ispc" or "auto" (#487)
    pub texture_compressor: String,
    /// `gpu.xplane_device`: the GPU X-Plane renders with, by its full name;
    /// empty when not asked (#487).
    pub gpu_xplane_device: String,
    /// `gpu.devices`: `auto`, or the GPUs chosen for XEarthLayer (#487).
    pub gpu_devices: String,
    /// Imagery provider (`provider.type`).
    pub provider_type: String,
    /// Google Maps API key, when the chosen provider needs one.
    pub google_api_key: Option<String>,
    /// Mapbox access token, when the chosen provider needs one.
    pub mapbox_access_token: Option<String>,
    /// Give SimHeaven X-World Pro priority over XEarthLayer overlays.
    pub xworld_pro: bool,
    /// How many network connections to open (`network.connections`, #367).
    pub network_connections: NetworkLevel,
}

/// Output of the provider step.
struct ProviderSelection {
    provider_type: String,
    google_api_key: Option<String>,
    mapbox_access_token: Option<String>,
}

/// Run the interactive setup wizard.
pub fn run_wizard(gpus: Option<&GpuInventory>) -> Result<(), CliError> {
    let theme = ColorfulTheme::default();

    print_banner();

    // Check for existing config
    let config_path = config_file_path();
    if config_path.exists() {
        let action = handle_existing_config(&theme)?;
        match action {
            ExistingConfigAction::Cancel => {
                println!("Setup cancelled.");
                return Ok(());
            }
            ExistingConfigAction::Reconfigure => {
                println!("Reconfiguring existing installation...");
                println!();
            }
            ExistingConfigAction::BackupAndReplace => {
                let backup_path = config_path.with_extension("ini.backup");
                std::fs::copy(&config_path, &backup_path)
                    .map_err(|e| CliError::Config(format!("Failed to backup config: {}", e)))?;
                println!("Backup created: {}", backup_path.display());
                println!();
            }
        }
    }

    // Step 1: X-Plane Custom Scenery
    print_step_header("Step 1: X-Plane Custom Scenery");
    let xplane_scenery_dir = step_xplane(&theme)?;

    // Step 2: Package Location
    print_step_header("Step 2: Package Location");
    let package_dir = step_package_location(&theme)?;

    // Step 3: Imagery Provider. Before the cache step because which imagery a
    // user gets is a more fundamental choice than how much of it to keep.
    print_step_header("Step 3: Imagery Provider");
    let provider = step_provider(&theme)?;

    // Step 4: Network Connections. Beside the provider, the other choice about
    // downloading (#367).
    print_step_header("Step 4: Network Connections");
    let network_connections = step_network(&theme)?;

    // Step 5: Cache Configuration (directory + budgets)
    print_step_header("Step 5: Cache Configuration");
    let cache_settings = step_cache(&theme)?;

    // Step 6: DDS Encoding (GPU selection if multi-GPU)
    print_step_header("Step 6: DDS Encoding");
    let encoding = step_encoding(&theme, gpus)?;

    // Step 7: Third-party Scenery. Last: it needs Step 1's Custom Scenery folder.
    print_step_header("Step 7: Third-party Scenery");
    let xworld_pro = super::xworld::step_xworld(&theme, xplane_scenery_dir.as_deref())?;

    // Build setup config
    let setup_config = SetupConfig {
        xplane_scenery_dir,
        package_dir,
        cache_dir: cache_settings.cache_dir,
        memory_cache_size: cache_settings.memory_cache_size,
        disk_cache_size: cache_settings.disk_cache_size,
        dds_disk_ratio: cache_settings.dds_disk_ratio,
        texture_compressor: encoding.compressor,
        gpu_xplane_device: encoding.xplane_device,
        gpu_devices: encoding.devices,
        provider_type: provider.provider_type,
        google_api_key: provider.google_api_key,
        mapbox_access_token: provider.mapbox_access_token,
        xworld_pro,
        network_connections,
    };

    let written = write_config(&setup_config)?;
    print_completion_message(&written);

    // Setup leaves no scenery installed, so offer the way to get some. Without
    // a terminal there is nobody to ask and nothing to draw on.
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let answer = tty
        && Confirm::with_theme(&theme)
            .with_prompt("Open the package manager now to install scenery?")
            .default(true)
            .interact()
            .map_err(|e| CliError::Config(format!("Confirm error: {}", e)))?;
    offer_manager(answer, tty, crate::commands::packages::open_manager)
}

fn print_banner() {
    println!();
    println!(
        "{}",
        style("╔══════════════════════════════════════════════════╗").cyan()
    );
    println!(
        "{}",
        style("║         XEarthLayer Setup Wizard                 ║").cyan()
    );
    println!(
        "{}",
        style("╚══════════════════════════════════════════════════╝").cyan()
    );
    println!();
}

fn print_step_header(title: &str) {
    println!();
    println!("{}", style(title).bold().underlined());
    println!();
}

/// Show where XEarthLayer keeps its files.
///
/// New with the platform-native layout. Everything used to live in one
/// directory, so "where is my stuff" never came up. It now spans three or four,
/// and the end of the wizard is where that question gets answered rather than
/// left for the user to discover.
/// Where things live, from the configuration setup just wrote, so the summary
/// shows the user's choices rather than the role defaults. The package
/// location falls back to its default when the configuration leaves it unset.
fn layout_rows(config: &ConfigFile) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("Configuration", config_file_path()),
        ("Tile cache", config.cache.directory.clone()),
        (
            "Scenery packages",
            config
                .packages
                .install_location
                .clone()
                .unwrap_or_else(xearthlayer::paths::packages_dir),
        ),
        ("Log file", config.logging.file.clone()),
    ]
}

fn print_layout(config: &ConfigFile) {
    println!("{}:", style("Where things live").bold());
    for (label, path) in layout_rows(config) {
        println!("  {:<18}{}", label, style(path.display()).cyan());
    }
}

fn print_completion_message(config: &ConfigFile) {
    println!();
    println!(
        "{}",
        style("╔══════════════════════════════════════════════════╗").green()
    );
    println!(
        "{}",
        style("║         Configuration Complete!                  ║").green()
    );
    println!(
        "{}",
        style("╚══════════════════════════════════════════════════╝").green()
    );
    println!();
    println!(
        "Config written to: {}",
        style(config_file_path().display()).cyan()
    );
    println!();
    print_layout(config);
    println!();
    println!("{}:", style("Next Steps").bold());
    for step in next_steps() {
        for line in step.lines() {
            // Indented lines are commands to type; the rest is the step's text.
            if line.starts_with("     ") {
                println!("{}", style(line).cyan());
            } else {
                println!("{line}");
            }
        }
        println!();
    }
}

/// The numbered steps shown after setup, one string per step, plain text.
///
/// The first line of a step says what it is for; the indented lines under it
/// are the commands to type.
fn next_steps() -> Vec<String> {
    vec![
        "  1. Open the package manager to install scenery:\n     xearthlayer packages".to_string(),
        "  2. View your configuration:\n     xearthlayer config list".to_string(),
        "  3. Install a scenery package from the command line:\n     xearthlayer packages list\n     xearthlayer packages install <region code from the list>"
            .to_string(),
        "  4. Start XEarthLayer:\n     xearthlayer".to_string(),
    ]
}

/// Open the package manager when the user said yes and there is a terminal
/// to draw it in. The decision is separate from the prompt so it can be tested.
fn offer_manager(
    answer: bool,
    tty: bool,
    launch: impl FnOnce() -> Result<(), CliError>,
) -> Result<(), CliError> {
    if tty && answer {
        launch()
    } else {
        Ok(())
    }
}

/// Action to take when config already exists.
enum ExistingConfigAction {
    Reconfigure,
    BackupAndReplace,
    Cancel,
}

/// Handle existing configuration file.
fn handle_existing_config(theme: &ColorfulTheme) -> Result<ExistingConfigAction, CliError> {
    println!("{}", style("Existing configuration found!").yellow().bold());
    println!("Path: {}", config_file_path().display());
    println!();

    let choices = vec![
        "Reconfigure (update settings, preserve compatible values)",
        "Backup and replace (start fresh)",
        "Cancel (exit without changes)",
    ];

    let selection = Select::with_theme(theme)
        .with_prompt("What would you like to do?")
        .items(&choices)
        .default(0)
        .interact()
        .map_err(|e| CliError::Config(format!("Selection error: {}", e)))?;

    Ok(match selection {
        0 => ExistingConfigAction::Reconfigure,
        1 => ExistingConfigAction::BackupAndReplace,
        _ => ExistingConfigAction::Cancel,
    })
}

/// Step 1: Detect and select X-Plane installation.
fn step_xplane(theme: &ColorfulTheme) -> Result<Option<PathBuf>, CliError> {
    match detect_scenery_dir() {
        SceneryDetectionResult::NotFound => {
            println!(
                "{}",
                style("X-Plane 12 Custom Scenery folder not detected.").yellow()
            );
            println!(
                "You can configure this later in {}",
                config_file_path().display()
            );
            println!();

            let manual = Confirm::with_theme(theme)
                .with_prompt("Would you like to enter the path manually?")
                .default(false)
                .interact()
                .map_err(|e| CliError::Config(format!("Confirm error: {}", e)))?;

            if manual {
                let path: String = Input::with_theme(theme)
                    .with_prompt("X-Plane Custom Scenery path")
                    .interact_text()
                    .map_err(|e| CliError::Config(format!("Input error: {}", e)))?;

                let path = PathBuf::from(path);
                if path.exists() {
                    println!("  {} {}", style("✓").green(), path.display());
                    Ok(Some(path))
                } else {
                    println!("  {} Path does not exist, skipping", style("!").yellow());
                    Ok(None)
                }
            } else {
                Ok(None)
            }
        }
        SceneryDetectionResult::Single(path) => {
            println!("{}", style("Detected X-Plane 12 Custom Scenery:").green());
            println!("  {}", path.display());
            println!();

            let use_detected = Confirm::with_theme(theme)
                .with_prompt("Use this installation?")
                .default(true)
                .interact()
                .map_err(|e| CliError::Config(format!("Confirm error: {}", e)))?;

            if use_detected {
                Ok(Some(path))
            } else {
                Ok(None)
            }
        }
        SceneryDetectionResult::Multiple(paths) => {
            println!(
                "{}",
                style("Multiple X-Plane 12 Custom Scenery folders detected:").green()
            );
            println!();

            let items: Vec<String> = paths
                .iter()
                .map(|p| p.display().to_string())
                .chain(std::iter::once("Skip (configure later)".to_string()))
                .collect();

            let selection = Select::with_theme(theme)
                .with_prompt("Select Custom Scenery folder")
                .items(&items)
                .default(0)
                .interact()
                .map_err(|e| CliError::Config(format!("Selection error: {}", e)))?;

            if selection < paths.len() {
                let selected = paths[selection].clone();
                println!("  {} {}", style("✓").green(), selected.display());
                Ok(Some(selected))
            } else {
                Ok(None)
            }
        }
    }
}

/// Step 2: Configure package installation location.
fn step_package_location(theme: &ColorfulTheme) -> Result<PathBuf, CliError> {
    let default_path = xearthlayer::paths::packages_dir();

    println!("Where should XEarthLayer store scenery packages?");
    println!();
    println!("Default: {}", style(default_path.display()).cyan());
    println!();

    let use_default = Confirm::with_theme(theme)
        .with_prompt("Use default location?")
        .default(true)
        .interact()
        .map_err(|e| CliError::Config(format!("Confirm error: {}", e)))?;

    if use_default {
        println!("  {} {}", style("✓").green(), default_path.display());
        Ok(default_path)
    } else {
        let path: String = Input::with_theme(theme)
            .with_prompt("Package directory path")
            .default(default_path.display().to_string())
            .interact_text()
            .map_err(|e| CliError::Config(format!("Input error: {}", e)))?;

        let path = PathBuf::from(path);
        println!("  {} {}", style("✓").green(), path.display());
        Ok(path)
    }
}

/// Menu entries for the provider step, one per catalog entry, in catalog order.
///
/// Pure so the wording can be asserted: a user has to be able to see from the
/// menu alone whether a provider costs money or needs an account.
fn provider_menu_labels() -> Vec<String> {
    PROVIDERS
        .iter()
        .map(|entry| match entry.credential {
            Some(cred) => format!(
                "{} ({}, needs a {})",
                entry.name,
                entry.summary,
                cred.label()
            ),
            None => format!("{} ({})", entry.name, entry.summary),
        })
        .collect()
}

/// Index to preselect: the configured provider, else the first entry.
///
/// Re-running setup must not move a working installation to a different
/// provider, so whatever is configured comes up selected and Enter keeps it.
/// The catalog guarantees the first entry needs no credentials, which is the
/// right landing place for a value that is unset or no longer recognised.
fn default_provider_index(configured: &str) -> usize {
    find_provider(configured)
        .and_then(|entry| PROVIDERS.iter().position(|p| p.key == entry.key))
        .unwrap_or(0)
}

/// Resolve a credential prompt: empty entry keeps whatever is already set.
///
/// The prompt does not echo, so it cannot show the current value as a default.
/// Accepting an empty entry as "keep" is what lets a user re-run setup without
/// having to find their API key again.
fn resolve_credential(entered: String, existing: Option<&String>) -> Option<String> {
    let trimmed = entered.trim();
    if trimmed.is_empty() {
        return existing.cloned();
    }
    Some(trimmed.to_string())
}

/// Step 3: imagery provider, and its credential if it needs one.
fn step_provider(theme: &ColorfulTheme) -> Result<ProviderSelection, CliError> {
    let existing = ConfigFile::load().unwrap_or_default();

    println!("XEarthLayer streams satellite imagery from one of these sources.");
    println!(
        "{}",
        style("Most need no account. Only Google Maps and Mapbox require credentials.").cyan()
    );
    println!();

    let labels = provider_menu_labels();
    let selection = Select::with_theme(theme)
        .with_prompt("Imagery provider")
        .items(&labels)
        .default(default_provider_index(&existing.provider.provider_type))
        .interact()
        .map_err(|e| CliError::Config(format!("Provider selection failed: {}", e)))?;

    let entry = &PROVIDERS[selection];
    let mut google_api_key = None;
    let mut mapbox_access_token = None;

    if let Some(cred) = entry.credential {
        let already_set = match cred {
            xearthlayer::provider::ProviderCredential::GoogleApiKey => {
                existing.provider.google_api_key.as_ref()
            }
            xearthlayer::provider::ProviderCredential::MapboxAccessToken => {
                existing.provider.mapbox_access_token.as_ref()
            }
        };

        println!();
        if already_set.is_some() {
            println!(
                "{}",
                style(format!(
                    "A {} is already configured. Press Enter to keep it.",
                    cred.label()
                ))
                .cyan()
            );
        }

        // Password rather than Input: the value is a secret, and the terminal
        // may be shared, recorded, or scrolled back through later.
        let entered = Password::with_theme(theme)
            .with_prompt(cred.label())
            .allow_empty_password(true)
            .interact()
            .map_err(|e| CliError::Config(format!("Credential entry failed: {}", e)))?;

        let resolved = resolve_credential(entered, already_set);

        if resolved.is_none() {
            println!();
            println!(
                "{}",
                style(format!(
                    "No {} set. {} will not serve tiles until you run:\n  xearthlayer config set {} <value>",
                    cred.label(),
                    entry.name,
                    cred.config_key()
                ))
                .yellow()
            );
        }

        match cred {
            xearthlayer::provider::ProviderCredential::GoogleApiKey => google_api_key = resolved,
            xearthlayer::provider::ProviderCredential::MapboxAccessToken => {
                mapbox_access_token = resolved
            }
        }
    }

    println!();
    println!("{}", style(format!("Provider: {}", entry.name)).green());

    Ok(ProviderSelection {
        provider_type: entry.key.to_string(),
        google_api_key,
        mapbox_access_token,
    })
}

/// A level's name as the wizard shows it.
fn network_level_title(level: NetworkLevel) -> &'static str {
    match level {
        NetworkLevel::Max => "Max",
        NetworkLevel::High => "High",
        NetworkLevel::Medium => "Medium",
        NetworkLevel::Low => "Low",
    }
}

/// Step 4's choices, in the order of [`NetworkLevel::ALL`].
fn network_menu_labels() -> Vec<String> {
    NetworkLevel::ALL
        .iter()
        .map(|&level| {
            let guidance = match level {
                NetworkLevel::Max => {
                    "maximum number of connections, requires prosumer or enterprise hardware \
                     (Ubiquiti, Cisco, Juniper, QNAP etc)"
                }
                NetworkLevel::High => {
                    "optimized for capable home routers (TP-Link, Netgear, Asus, Eero, Google, \
                     Wyze etc)"
                }
                NetworkLevel::Medium => {
                    "for the router or box your internet provider supplied, and mid-range home \
                     routers"
                }
                NetworkLevel::Low => {
                    "for older or low spec routers, or if your network drops out while \
                     XEarthLayer downloads"
                }
            };
            let default = if level == NetworkLevel::default() {
                " (default)"
            } else {
                ""
            };
            format!("{}{default}: {guidance}", network_level_title(level))
        })
        .collect()
}

/// The warning shown after a choice, if it needs one: Max can take a home
/// router's network down (#353).
fn network_level_warning(level: NetworkLevel) -> Option<&'static str> {
    match level {
        NetworkLevel::Max => Some(
            "Max opens up to 1,024 connections at once for scenery X-Plane is waiting on, and as \
             many again for prefetch. Most home routers cannot track that many and can drop the \
             whole network while XEarthLayer is downloading. Choose Max only with prosumer or \
             enterprise network hardware; you can change it later with \
             `xearthlayer config set network.connections high`.",
        ),
        NetworkLevel::High | NetworkLevel::Medium | NetworkLevel::Low => None,
    }
}

/// The menu entry for the configured level, so re-running setup keeps it.
fn default_network_index(configured: NetworkLevel) -> usize {
    NetworkLevel::ALL
        .iter()
        .position(|level| *level == configured)
        .unwrap_or(0)
}

/// What step 4 says before the menu: what the setting is for, and the
/// symptom that means it is set too high (#353), so a user whose network
/// drops later knows where to come back to.
fn network_intro() -> [&'static str; 3] {
    [
        "XEarthLayer downloads scenery over many connections at once.",
        "Some routers and internet provider boxes cannot keep track of that many and drop the \
         whole network while XEarthLayer is downloading: the internet stops for every device \
         in the house, and X-Plane waits for scenery that never arrives.",
        "If that happens to you, this is the setting to change. Choose a lower level here, or \
         later with `xearthlayer config set network.connections low`. A lower level loads \
         scenery more slowly but keeps your network up.",
    ]
}

/// Step 4: how many network connections XEarthLayer opens (#367).
fn step_network(theme: &ColorfulTheme) -> Result<NetworkLevel, CliError> {
    let existing = ConfigFile::load().unwrap_or_default();

    for paragraph in network_intro() {
        println!("{paragraph}");
        println!();
    }
    println!(
        "{}",
        style("Choose the level that matches your router. High suits most home networks.").cyan()
    );
    println!();

    let selection = Select::with_theme(theme)
        .with_prompt("Network connections")
        .items(&network_menu_labels())
        .default(default_network_index(existing.network.connections))
        .interact()
        .map_err(|e| CliError::Config(format!("Network selection failed: {}", e)))?;

    let level = NetworkLevel::ALL[selection];
    println!();
    if let Some(warning) = network_level_warning(level) {
        println!("{}", style(format!("Warning: {warning}")).yellow());
        println!();
    }
    println!(
        "{}",
        style(format!(
            "Network connections: {}",
            network_level_title(level)
        ))
        .green()
    );
    Ok(level)
}

/// Output of Step 5, the consolidated cache configuration.
struct CacheSettings {
    cache_dir: PathBuf,
    memory_cache_size: usize,
    disk_cache_size: usize,
    dds_disk_ratio: f64,
}

/// Step 5: Cache directory + disk budget + memory budget.
///
/// This step absorbs what used to be split between "cache location" and
/// "system configuration" — the budgets are derived from system info, so
/// it makes more sense for them to live next to the cache directory choice.
fn step_cache(theme: &ColorfulTheme) -> Result<CacheSettings, CliError> {
    // The same default the program itself uses. These disagreed before the
    // resolver existed: the wizard proposed ~/.xearthlayer/cache while
    // ConfigFile::default() used the platform cache directory, so accepting the
    // wizard's suggestion silently produced a different layout than declining
    // it.
    let default_cache_dir = xearthlayer::paths::tile_cache_dir();

    // 3a. Cache directory selection
    let cache_dir = prompt_cache_directory(theme, &default_cache_dir)?;

    // 3b. Detect hardware for the chosen cache directory
    let system_info = SystemInfo::detect(&cache_dir);
    println!();
    println!("{}", style("Detected Hardware:").bold());
    println!("  CPU Cores:      {}", style(system_info.cpu_cores).cyan());
    println!(
        "  System Memory:  {}",
        style(system_info.memory_display()).cyan()
    );
    println!(
        "  Cache Storage:  {}",
        style(system_info.storage_display()).cyan()
    );
    if system_info.cache_path_available_bytes > 0 {
        println!(
            "  Available:      {}",
            style(format_size(system_info.cache_path_available_bytes as usize)).cyan()
        );
    }
    println!();

    // 3c. Disk cache size
    let disk_cache_size = prompt_disk_cache_size(theme, &system_info)?;

    // 3d. DDS disk ratio
    let dds_disk_ratio = prompt_dds_disk_ratio(theme)?;

    // 3e. Memory cache size
    let memory_cache_size = prompt_memory_cache_size(theme, &system_info)?;

    Ok(CacheSettings {
        cache_dir,
        memory_cache_size,
        disk_cache_size,
        dds_disk_ratio,
    })
}

fn prompt_cache_directory(theme: &ColorfulTheme, default_path: &Path) -> Result<PathBuf, CliError> {
    println!("Where should XEarthLayer store cached tiles?");
    println!();
    println!("Default: {}", style(default_path.display()).cyan());
    println!();

    let use_default = Confirm::with_theme(theme)
        .with_prompt("Use default location?")
        .default(true)
        .interact()
        .map_err(|e| CliError::Config(format!("Confirm error: {}", e)))?;

    if use_default {
        println!("  {} {}", style("✓").green(), default_path.display());
        Ok(default_path.to_path_buf())
    } else {
        let path: String = Input::with_theme(theme)
            .with_prompt("Cache directory path")
            .default(default_path.display().to_string())
            .interact_text()
            .map_err(|e| CliError::Config(format!("Input error: {}", e)))?;
        let path = PathBuf::from(path);
        println!("  {} {}", style("✓").green(), path.display());
        Ok(path)
    }
}

fn prompt_disk_cache_size(
    theme: &ColorfulTheme,
    system_info: &SystemInfo,
) -> Result<usize, CliError> {
    let recommended = system_info.recommended_disk_cache();
    let recommended_gb = recommended / GB;
    let available_gb = (system_info.cache_path_available_bytes / GB as u64) as usize;

    println!("{}", style("Disk cache size:").bold());
    if available_gb > 0 {
        println!(
            "  ℹ  Available: {} GB — default is 25% floored to nearest 10 GB ({} GB)",
            available_gb, recommended_gb
        );
    } else {
        println!(
            "  ℹ  Default is 25% of free space; floor is {} GB",
            MIN_DISK_CACHE_BYTES / GB
        );
    }

    let chosen_gb: usize = Input::with_theme(theme)
        .with_prompt("Disk cache size (GB)")
        .default(recommended_gb)
        .interact_text()
        .map_err(|e| CliError::Config(format!("Input error: {}", e)))?;

    if available_gb > 0 && chosen_gb > available_gb {
        println!(
            "  {} {} GB exceeds available space ({} GB) — proceeding anyway",
            style("⚠").yellow(),
            chosen_gb,
            available_gb
        );
    }
    let final_gb = chosen_gb.max(MIN_DISK_CACHE_BYTES / GB);
    if final_gb != chosen_gb {
        println!("  {} Clamped to minimum {} GB", style("ℹ").cyan(), final_gb);
    }
    println!("  {} {} GB", style("✓").green(), final_gb);
    Ok(final_gb * GB)
}

fn prompt_dds_disk_ratio(theme: &ColorfulTheme) -> Result<f64, CliError> {
    const DEFAULT_RATIO: f64 = 0.6;
    println!();
    println!("{}", style("DDS disk ratio:").bold());
    println!("  ℹ  Proportion of disk cache for encoded DDS tiles vs raw image chunks.");
    println!("     Recommended to leave at default unless you know you need to change it.");

    let raw: String = Input::with_theme(theme)
        .with_prompt("DDS disk ratio")
        .default(format!("{}", DEFAULT_RATIO))
        .interact_text()
        .map_err(|e| CliError::Config(format!("Input error: {}", e)))?;

    let ratio: f64 = raw
        .parse()
        .map_err(|_| CliError::Config(format!("'{}' is not a number", raw)))?;
    let ratio = ratio.clamp(0.0, 1.0);
    println!("  {} {}", style("✓").green(), ratio);
    Ok(ratio)
}

fn prompt_memory_cache_size(
    theme: &ColorfulTheme,
    system_info: &SystemInfo,
) -> Result<usize, CliError> {
    let recommended = system_info.recommended_memory_cache();
    let recommended_mb = recommended / MB;
    let total_mb = system_info.total_memory / MB;
    let max_mb = (system_info.total_memory / 4) / MB;
    let min_mb = MIN_MEMORY_CACHE_BYTES / MB;

    println!();
    println!("{}", style("Memory cache size:").bold());
    println!(
        "  ℹ  System RAM: {} MB — default is RAM ÷ 12, rounded to the nearest GB ({} MB)",
        total_mb, recommended_mb
    );
    println!(
        "     Allowed range: {} MB – {} MB (clamped if outside)",
        min_mb, max_mb
    );

    let chosen_mb: usize = Input::with_theme(theme)
        .with_prompt("Memory cache size (MB)")
        .default(recommended_mb)
        .interact_text()
        .map_err(|e| CliError::Config(format!("Input error: {}", e)))?;

    let clamped_mb = chosen_mb.clamp(min_mb, max_mb.max(min_mb));
    if clamped_mb != chosen_mb {
        println!(
            "  {} Clamped to {} MB (was {} MB)",
            style("ℹ").cyan(),
            clamped_mb,
            chosen_mb
        );
    }
    println!("  {} {} MB", style("✓").green(), clamped_mb);
    Ok(clamped_mb * MB)
}

/// What the encoding step writes (#487).
#[derive(Debug, Clone, PartialEq, Eq)]
struct EncodingChoice {
    /// `texture.compressor`.
    compressor: String,
    /// `gpu.xplane_device`.
    xplane_device: String,
    /// `gpu.devices`.
    devices: String,
}

/// ISPC, with X-Plane's GPU as answered (empty when not asked).
fn ispc_choice(xplane_device: String) -> EncodingChoice {
    EncodingChoice {
        compressor: CompressorKind::Ispc.config_value().to_string(),
        xplane_device,
        devices: GPU_DEVICES_AUTO.to_string(),
    }
}

/// The real GPUs (never a software rasteriser) when there are two or more:
/// only then is there a question about which one renders X-Plane (#487).
/// Indices into `hw.adapters`; `None` means one GPU or none.
fn gpu_question(hw: &HardwareProfile) -> Option<Vec<usize>> {
    let real: Vec<usize> = hw
        .adapters
        .iter()
        .enumerate()
        .filter(|(_, a)| a.kind != GpuKind::Cpu)
        .map(|(i, _)| i)
        .collect();
    (real.len() >= 2).then_some(real)
}

/// Step 6: the GPU X-Plane renders with, and the GPUs XEarthLayer may
/// encode on (#487). With two real GPUs or more it asks which one renders
/// X-Plane, saved as `gpu.xplane_device`, then offers the others; any chosen
/// make `auto` over the CPU and them. One GPU or none (a software rasteriser
/// is not a GPU), or a Mac: ISPC, the policy's default, and no GPU question
/// (a Mac's `[gpu]` section is not written). The GPUs are the ones the
/// `gpu-detect` preflight check detected (#475): the wizard never enumerates.
fn step_encoding(
    theme: &ColorfulTheme,
    gpus: Option<&GpuInventory>,
) -> Result<EncodingChoice, CliError> {
    step_encoding_on(theme, gpus, cfg!(target_os = "macos"))
}

/// [`step_encoding`] on a Mac (`apple`) or not, so both outcomes are tested
/// on any host.
fn step_encoding_on(
    theme: &ColorfulTheme,
    gpus: Option<&GpuInventory>,
    apple: bool,
) -> Result<EncodingChoice, CliError> {
    if apple {
        // `gpu-detect` does not run for `setup` on a Mac: its one GPU
        // renders X-Plane, so there is nothing to choose.
        println!(
            "{}",
            style("macOS: tiles are encoded on the CPU with ISPC; there is no GPU to choose.")
                .cyan()
        );
        return Ok(ispc_choice(String::new()));
    }
    let hw = gpus
        .ok_or_else(|| CliError::Config(crate::preflight::gpu::NOT_DETECTED.to_string()))?
        .profile()
        .clone();
    let policy = DefaultEncoderPolicy;

    let Some(real) = gpu_question(&hw) else {
        match hw.adapters.iter().find(|a| a.kind != GpuKind::Cpu) {
            None => println!(
                "{}",
                style("No GPU adapters detected: using ISPC (CPU-based, recommended).").cyan()
            ),
            Some(only) => println!(
                "{}",
                style(format!(
                    "Single GPU detected ({only}): using ISPC (CPU-based, avoids competing with X-Plane)."
                ))
                .cyan()
            ),
        }
        let decision = policy.select(&hw, None);
        return Ok(EncodingChoice {
            compressor: decision.backend.config_value().to_string(),
            ..ispc_choice(String::new())
        });
    };

    println!("Multiple GPUs detected.");
    println!();

    let mut items: Vec<String> = real.iter().map(|&i| hw.adapters[i].to_string()).collect();
    items.push("Not sure".to_string());
    let asked = Select::with_theme(theme)
        .with_prompt("Which GPU does X-Plane render with?")
        .items(&items)
        .default(real.len())
        .interact()
        .map_err(|e| CliError::Config(format!("Selection error: {}", e)))?;
    if asked == real.len() {
        println!(
            "  {} ISPC (CPU): XEarthLayer leaves the GPUs alone when it cannot tell which renders X-Plane",
            style("✓").green()
        );
        return Ok(ispc_choice(String::new()));
    }
    let render = real[asked];

    let offered = offered_gpus(&hw.adapters, render);
    let chosen: Vec<usize> = if offered.is_empty() {
        Vec::new()
    } else {
        let labels: Vec<String> = offered
            .iter()
            .map(|&i| hw.adapters[i].to_string())
            .collect();
        let picked = MultiSelect::with_theme(theme)
            .with_prompt(
                "GPUs XEarthLayer may encode on (space to choose, enter to confirm; none keeps ISPC)",
            )
            .items(&labels)
            .interact()
            .map_err(|e| CliError::Config(format!("Selection error: {}", e)))?;
        picked.into_iter().map(|i| offered[i]).collect()
    };
    let (choice, note) = encoding_choice(&hw, render, &offered, &chosen);
    if let Some(note) = note {
        println!("{}", style(note).yellow());
    }
    if choice.compressor == CompressorKind::Auto.config_value() {
        println!(
            "  {} auto: each tile on the CPU or the chosen GPUs, whichever finishes it first (gpu.devices = {})",
            style("✓").green(),
            choice.devices
        );
    } else {
        println!("  {} ISPC (CPU)", style("✓").green());
    }
    Ok(choice)
}

/// The GPUs offered to XEarthLayer (#487), as indices into `adapters`:
/// every GPU but the one X-Plane renders with (`render`), and never a
/// software rasteriser.
fn offered_gpus(adapters: &[GpuAdapter], render: usize) -> Vec<usize> {
    adapters
        .iter()
        .enumerate()
        .filter(|(i, adapter)| *i != render && adapter.kind != GpuKind::Cpu)
        .map(|(i, _)| i)
        .collect()
}

/// The GPUs `gpu.devices` selects, read back as the service reads the
/// configuration: `None` when `devices` does not parse or resolve.
fn read_back(adapters: &[GpuAdapter], xplane: &XplaneGpu, devices: &str) -> Option<Vec<usize>> {
    let parsed = parse_gpu_devices(devices).ok()?;
    let mut found = resolve_gpus(adapters, &parsed, xplane).ok()?.found;
    found.sort_unstable();
    Some(found)
}

/// What the step writes once X-Plane renders with adapter `render` and
/// `chosen` of `offered` are XEarthLayer's (#487), and a note when the
/// answer could not be written as given. X-Plane's GPU is saved by its full
/// name; `auto` with `gpu.devices = auto` when every offered GPU is chosen,
/// with their list (each entry its `config_value`) when some are; ISPC when
/// none is.
///
/// Selectors name a GPU by its name or a part of it, the first that
/// matches, so two GPUs of one name, or one name inside another, cannot
/// always be told apart. The choice is read back as the service reads it
/// (`xplane_gpu`, `resolve_gpus`) and only what selects the GPUs the user
/// answered is kept: XEarthLayer never encodes on X-Plane's GPU unless it
/// is named.
fn encoding_choice(
    hw: &HardwareProfile,
    render: usize,
    offered: &[usize],
    chosen: &[usize],
) -> (EncodingChoice, Option<String>) {
    let adapters = &hw.adapters;
    let render_name = adapters[render].name.clone();

    let named = xplane_gpu(adapters, &render_name);
    // A name is saved only when it selects X-Plane's GPU and no other real
    // GPU shares it (the pick between two identical lines carries no
    // information), and the file can read it back (no comma).
    let named_ok = matches!(named, XplaneGpu::Known { index, .. } if index == render)
        && !render_name.contains(',')
        && !adapters.iter().enumerate().any(|(i, a)| {
            i != render && a.kind != GpuKind::Cpu && a.name.eq_ignore_ascii_case(&render_name)
        });
    let (xplane_device, xplane) = if named_ok {
        (render_name.clone(), named)
    } else {
        (String::new(), xplane_gpu(adapters, ""))
    };
    let mut want = chosen.to_vec();
    want.sort_unstable();
    let unnamed_note = format!(
        "The configuration cannot tell {render_name} from another GPU of the same name, so it cannot say which renders X-Plane."
    );

    if chosen.is_empty() {
        return (
            ispc_choice(xplane_device),
            (!named_ok).then_some(unnamed_note),
        );
    }

    if !named_ok {
        // X-Plane's GPU cannot be named; `auto` leaves out whatever may be it.
        let auto = read_back(adapters, &xplane, GPU_DEVICES_AUTO).unwrap_or_default();
        let note = unnamed_note;
        if !auto.is_empty() && auto.iter().all(|i| want.contains(i)) {
            return (
                EncodingChoice {
                    compressor: CompressorKind::Auto.config_value().to_string(),
                    xplane_device,
                    devices: GPU_DEVICES_AUTO.to_string(),
                },
                Some(format!(
                    "{note} XEarthLayer uses only the GPUs that cannot be X-Plane's."
                )),
            );
        }
        return (
            ispc_choice(xplane_device),
            Some(format!(
                "{note} XEarthLayer leaves the GPUs alone and encodes on the CPU."
            )),
        );
    }

    if chosen.len() == offered.len()
        && read_back(adapters, &xplane, GPU_DEVICES_AUTO).as_deref() == Some(want.as_slice())
    {
        return (
            EncodingChoice {
                compressor: CompressorKind::Auto.config_value().to_string(),
                xplane_device,
                devices: GPU_DEVICES_AUTO.to_string(),
            },
            None,
        );
    }

    // A list: keep each entry that selects exactly its GPU.
    let mut entries: Vec<(usize, String)> = Vec::new();
    for &index in chosen {
        let entry = adapters[index].config_value(adapters);
        if read_back(adapters, &xplane, &entry).as_deref() == Some(&[index][..]) {
            entries.push((index, entry));
        }
    }
    let note = (entries.len() != chosen.len()).then(|| {
        "Some of the chosen GPUs share a name with another GPU, so the configuration cannot select them; XEarthLayer leaves those alone.".to_string()
    });
    if entries.is_empty() {
        return (ispc_choice(xplane_device), note);
    }
    let devices = entries
        .into_iter()
        .map(|(_, entry)| entry)
        .collect::<Vec<_>>()
        .join(", ");
    (
        EncodingChoice {
            compressor: CompressorKind::Auto.config_value().to_string(),
            xplane_device,
            devices,
        },
        note,
    )
}

/// Write the setup configuration to config.ini.
/// Write the setup choices into the configuration and return what was saved.
fn write_config(setup: &SetupConfig) -> Result<ConfigFile, CliError> {
    let mut config = ConfigFile::load().unwrap_or_default();

    if let Some(ref scenery_dir) = setup.xplane_scenery_dir {
        config.xplane.scenery_dir = Some(scenery_dir.clone());
        config.packages.custom_scenery_path = Some(scenery_dir.clone());
    }

    config.packages.install_location = Some(setup.package_dir.clone());
    config.packages.xworld_pro = setup.xworld_pro;
    config.network.connections = setup.network_connections;

    config.cache.directory = setup.cache_dir.clone();
    config.cache.memory_size = setup.memory_cache_size;
    config.cache.disk_size = setup.disk_cache_size;
    config.cache.dds_disk_ratio = setup.dds_disk_ratio;

    config.texture.compressor = setup.texture_compressor.clone();
    config.gpu.devices = setup.gpu_devices.clone();
    config.gpu.xplane_device = setup.gpu_xplane_device.clone();

    config.provider.provider_type = setup.provider_type.clone();
    // Written only when present, so choosing a credential-free provider does
    // not discard a key the user may still want when switching back.
    if setup.google_api_key.is_some() {
        config.provider.google_api_key = setup.google_api_key.clone();
    }
    if setup.mapbox_access_token.is_some() {
        config.provider.mapbox_access_token = setup.mapbox_access_token.clone();
    }

    if let Some(parent) = setup.package_dir.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if let Some(parent) = setup.cache_dir.parent() {
        std::fs::create_dir_all(parent).ok();
    }

    config
        .save()
        .map_err(|e| CliError::Config(format!("Failed to save config: {}", e)))?;

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(name: &str, kind: GpuKind) -> GpuAdapter {
        GpuAdapter {
            name: name.to_string(),
            kind,
            backend: "vulkan".to_string(),
            pci_bus: String::new(),
        }
    }

    fn three_gpus() -> HardwareProfile {
        HardwareProfile::new(vec![
            gpu("AMD Radeon 890M", GpuKind::Integrated),
            gpu("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            gpu("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            gpu("llvmpipe (LLVM 17)", GpuKind::Cpu),
        ])
    }

    fn profile(gpus: &[(&str, GpuKind)]) -> HardwareProfile {
        HardwareProfile::new(gpus.iter().map(|(n, k)| gpu(n, *k)).collect())
    }

    /// What the service finds from a choice: X-Plane's GPU and the GPUs
    /// XEarthLayer encodes on, with `gpu.devices` read as it reads it.
    fn service_reads(hw: &HardwareProfile, choice: &EncodingChoice) -> (XplaneGpu, Vec<usize>) {
        let xplane = xplane_gpu(&hw.adapters, &choice.xplane_device);
        if choice.compressor != "auto" {
            return (xplane, Vec::new());
        }
        let devices = parse_gpu_devices(&choice.devices).unwrap();
        let mut found = resolve_gpus(&hw.adapters, &devices, &xplane).unwrap().found;
        found.sort_unstable();
        (xplane, found)
    }

    fn assert_never_on_xplane(hw: &HardwareProfile, render: usize, choice: &EncodingChoice) {
        let (xplane, found) = service_reads(hw, choice);
        assert!(
            !found.contains(&render),
            "{choice:?} encodes on X-Plane's GPU"
        );
        for i in found {
            assert!(!xplane.may_be(i), "{choice:?}");
        }
    }

    #[test]
    fn only_real_gpus_make_the_question() {
        let asked = |gpus: &[(&str, GpuKind)]| gpu_question(&profile(gpus));
        assert_eq!(
            asked(&[
                ("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
                ("llvmpipe (LLVM 17)", GpuKind::Cpu)
            ]),
            None
        );
        assert_eq!(
            asked(&[
                ("AMD Radeon 890M", GpuKind::Integrated),
                ("llvmpipe (LLVM 17)", GpuKind::Cpu)
            ]),
            None
        );
        assert_eq!(
            asked(&[("NVIDIA GeForce RTX 5090", GpuKind::Discrete)]),
            None
        );
        assert_eq!(
            asked(&[
                ("AMD Radeon 890M", GpuKind::Integrated),
                ("llvmpipe (LLVM 17)", GpuKind::Cpu),
                ("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            ]),
            Some(vec![0, 2])
        );
    }

    #[test]
    fn a_mac_asks_nothing() {
        let choice = step_encoding_on(&ColorfulTheme::default(), None, true).unwrap();
        assert_eq!(choice, ispc_choice(String::new()));
    }

    #[test]
    fn the_gpu_x_plane_renders_with_and_software_rasterisers_are_not_offered() {
        let hw = three_gpus();
        assert_eq!(offered_gpus(&hw.adapters, 1), vec![0, 2]);
    }

    /// X-Plane's GPU is saved by its full name; all the others make `auto`
    /// with `gpu.devices = auto`, some of them `auto` with their list, which
    /// selects them again at startup; none keeps ISPC (#487).
    #[test]
    fn the_answers_make_x_planes_gpu_and_xearthlayers() {
        let hw = three_gpus();
        let offered = offered_gpus(&hw.adapters, 1);
        let (all, note) = encoding_choice(&hw, 1, &offered, &offered);
        assert_eq!(note, None);
        assert_eq!(
            all,
            EncodingChoice {
                compressor: "auto".to_string(),
                xplane_device: "NVIDIA GeForce RTX 5090".to_string(),
                devices: "auto".to_string(),
            }
        );
        let (some, _) = encoding_choice(&hw, 1, &offered, &[2]);
        assert_eq!(some.devices, "NVIDIA GeForce RTX 4090");
        assert_eq!(
            encoding_choice(&hw, 1, &offered, &[]).0,
            ispc_choice("NVIDIA GeForce RTX 5090".to_string())
        );
        assert_eq!(service_reads(&hw, &all).1, vec![0, 2]);
        assert_eq!(service_reads(&hw, &some).1, vec![2]);
    }

    #[test]
    fn two_gpus_of_one_name_never_put_xearthlayer_on_x_planes() {
        let hw = profile(&[
            ("AMD Radeon 890M", GpuKind::Integrated),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        for (render, all_chosen) in [(1usize, true), (2, true), (1, false), (2, false)] {
            let offered = offered_gpus(&hw.adapters, render);
            let chosen: Vec<usize> = if all_chosen {
                offered.clone()
            } else {
                vec![3 - render] // the other 4090
            };
            let (choice, note) = encoding_choice(&hw, render, &offered, &chosen);
            assert_never_on_xplane(&hw, render, &choice);
            if choice.compressor == "auto" {
                let (_, found) = service_reads(&hw, &choice);
                assert!(!found.is_empty());
                assert!(found.iter().all(|i| chosen.contains(i)), "{choice:?}");
            }
            // The two lines are identical, so the pick says nothing: the name
            // is never saved, whichever one was picked.
            assert_eq!(choice.xplane_device, "", "{choice:?}");
            assert!(note.is_some(), "render {render}");
        }
        // Everything chosen, either way: the iGPU only.
        for render in [1, 2] {
            let offered = offered_gpus(&hw.adapters, render);
            let (choice, _) = encoding_choice(&hw, render, &offered, &offered);
            assert_eq!(service_reads(&hw, &choice).1, vec![0]);
        }
    }

    #[test]
    fn an_ambiguous_name_is_not_saved_even_when_nothing_is_chosen() {
        let hw = profile(&[
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        for render in [0, 1] {
            let offered = offered_gpus(&hw.adapters, render);
            let (choice, note) = encoding_choice(&hw, render, &offered, &[]);
            assert_eq!(choice, ispc_choice(String::new()), "render {render}");
            assert!(note.is_some());
        }
    }

    #[test]
    fn a_name_the_file_cannot_read_back_is_not_saved() {
        let hw = profile(&[
            ("AMD Radeon 890M", GpuKind::Integrated),
            ("Odd GPU, rev 2", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        let offered = offered_gpus(&hw.adapters, 1);
        let (choice, _) = encoding_choice(&hw, 1, &offered, &offered);
        assert_eq!(choice.xplane_device, "");
    }

    #[test]
    fn a_name_inside_another_never_puts_xearthlayer_on_x_planes() {
        let hw = profile(&[
            ("NVIDIA GeForce RTX 4070 Ti", GpuKind::Discrete),
            ("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ]);
        // X-Plane on the 4070, XEarthLayer on the Ti.
        let offered = offered_gpus(&hw.adapters, 1);
        let (choice, _) = encoding_choice(&hw, 1, &offered, &offered);
        assert_never_on_xplane(&hw, 1, &choice);
        assert_eq!(service_reads(&hw, &choice).1, vec![0], "{choice:?}");
        // X-Plane on the Ti, XEarthLayer on the 4070: only the first match is
        // the Ti, so the 4070 is selected by its exact name.
        let offered = offered_gpus(&hw.adapters, 0);
        let (choice, _) = encoding_choice(&hw, 0, &offered, &offered);
        assert_never_on_xplane(&hw, 0, &choice);
    }

    #[test]
    fn ispc_writes_no_gpu_to_encode_on() {
        assert_eq!(
            ispc_choice(String::new()),
            EncodingChoice {
                compressor: "ispc".to_string(),
                xplane_device: String::new(),
                devices: "auto".to_string(),
            }
        );
    }

    #[test]
    fn the_network_menu_offers_every_level_fastest_first() {
        let labels = network_menu_labels();
        assert_eq!(
            labels,
            vec![
                "Max: maximum number of connections, requires prosumer or enterprise hardware \
                 (Ubiquiti, Cisco, Juniper, QNAP etc)",
                "High (default): optimized for capable home routers (TP-Link, Netgear, Asus, \
                 Eero, Google, Wyze etc)",
                "Medium: for the router or box your internet provider supplied, and mid-range \
                 home routers",
                "Low: for older or low spec routers, or if your network drops out while \
                 XEarthLayer downloads",
            ]
        );
    }

    #[test]
    fn the_network_step_says_which_symptom_this_setting_fixes() {
        let intro = network_intro().join(" ");
        // The symptom, in the words a user would recognise it by (#353).
        assert!(intro.contains("drop the whole network"), "{intro}");
        assert!(intro.contains("this is the setting to change"), "{intro}");
        // How to change it after setup, with a level that exists.
        let command = "xearthlayer config set network.connections low";
        assert!(intro.contains(command), "{intro}");
        assert!("low".parse::<NetworkLevel>().is_ok());
    }

    #[test]
    fn only_max_is_warned_about() {
        let warning = network_level_warning(NetworkLevel::Max).expect("Max warns");
        assert!(warning.contains("drop the"), "{warning}");
        assert!(
            warning.contains("xearthlayer config set network.connections high"),
            "{warning}"
        );
        for level in [NetworkLevel::High, NetworkLevel::Medium, NetworkLevel::Low] {
            assert_eq!(network_level_warning(level), None, "{level}");
        }
    }

    #[test]
    fn the_network_menu_defaults_to_the_configured_level() {
        assert_eq!(default_network_index(NetworkLevel::Max), 0);
        assert_eq!(default_network_index(NetworkLevel::High), 1);
        assert_eq!(default_network_index(NetworkLevel::Medium), 2);
        assert_eq!(default_network_index(NetworkLevel::Low), 3);
        for level in NetworkLevel::ALL {
            assert_eq!(NetworkLevel::ALL[default_network_index(level)], level);
        }
    }

    #[test]
    fn provider_menu_offers_every_provider_in_catalog_order() {
        let labels = provider_menu_labels();

        assert_eq!(labels.len(), PROVIDERS.len());
        assert!(
            labels[0].starts_with("Bing Maps"),
            "the wizard must lead with a credential-free option, got {:?}",
            labels[0]
        );
        for (label, entry) in labels.iter().zip(PROVIDERS) {
            assert!(
                label.contains(entry.name),
                "{label} should name {}",
                entry.name
            );
            assert!(
                label.contains(entry.summary),
                "{label} should summarise the provider"
            );
        }
    }

    #[test]
    fn menu_labels_mark_the_providers_that_need_credentials() {
        // A first-time user has to be able to see the cost before choosing.
        for (label, entry) in provider_menu_labels().iter().zip(PROVIDERS) {
            if let Some(cred) = entry.credential {
                assert!(
                    label.contains(cred.label()),
                    "{label} should say it needs a {}",
                    cred.label()
                );
            }
        }
    }

    #[test]
    fn default_selection_is_the_configured_provider() {
        // Re-running setup must not silently move a working install to another
        // provider: the current value is preselected so Enter keeps it.
        let google = PROVIDERS.iter().position(|p| p.key == "google").unwrap();
        assert_eq!(default_provider_index("google"), google);
        assert_eq!(default_provider_index("GOOGLE"), google);
    }

    #[test]
    fn default_selection_falls_back_to_the_first_free_provider() {
        // An unset or unrecognised value lands on the first entry, which the
        // catalog guarantees needs no credentials.
        assert_eq!(default_provider_index(""), 0);
        assert_eq!(default_provider_index("nonsuch"), 0);
        assert!(PROVIDERS[0].is_free());
    }

    #[test]
    fn an_empty_credential_entry_keeps_the_existing_one() {
        let existing = Some("existing-key".to_string());

        assert_eq!(
            resolve_credential(String::new(), existing.as_ref()),
            Some("existing-key".to_string()),
            "pressing Enter must not wipe a working credential"
        );
    }

    #[test]
    fn a_new_credential_entry_replaces_and_is_trimmed() {
        let existing = Some("old".to_string());

        assert_eq!(
            resolve_credential("  new-key \n".to_string(), existing.as_ref()),
            Some("new-key".to_string()),
            "pasted credentials pick up surrounding whitespace"
        );
    }

    #[test]
    fn an_empty_entry_with_nothing_existing_stays_unset() {
        assert_eq!(resolve_credential("   ".to_string(), None), None);
    }

    fn row<'a>(rows: &'a [(&'static str, PathBuf)], label: &str) -> &'a PathBuf {
        &rows.iter().find(|(l, _)| *l == label).unwrap().1
    }

    #[test]
    fn the_layout_shows_the_configured_locations() {
        let mut config = ConfigFile::default();
        config.cache.directory = PathBuf::from("/media/Cache/xearthlayer-cache");
        config.packages.install_location =
            Some(PathBuf::from("/media/FlightSim/XEarthLayer Packages"));
        config.logging.file = PathBuf::from("/var/log/xel.log");
        let rows = layout_rows(&config);
        assert_eq!(
            row(&rows, "Tile cache"),
            &PathBuf::from("/media/Cache/xearthlayer-cache")
        );
        assert_eq!(
            row(&rows, "Scenery packages"),
            &PathBuf::from("/media/FlightSim/XEarthLayer Packages")
        );
        assert_eq!(row(&rows, "Log file"), &PathBuf::from("/var/log/xel.log"));
        assert_eq!(row(&rows, "Configuration"), &config_file_path());
    }

    #[test]
    fn an_unset_package_location_shows_the_default() {
        let mut config = ConfigFile::default();
        config.packages.install_location = None;
        assert_eq!(
            row(&layout_rows(&config), "Scenery packages"),
            &xearthlayer::paths::packages_dir()
        );
    }

    #[test]
    fn the_manager_opens_only_for_a_yes_at_a_terminal() {
        for (answer, tty, opens) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
            (false, false, false),
        ] {
            let mut launched = false;
            offer_manager(answer, tty, || {
                launched = true;
                Ok(())
            })
            .unwrap();
            assert_eq!(launched, opens, "answer {answer}, tty {tty}");
        }
    }

    #[test]
    fn a_failing_manager_reports_its_error() {
        let result = offer_manager(true, true, || Err(CliError::Config("boom".to_string())));

        assert!(matches!(result, Err(CliError::Config(ref m)) if m == "boom"));
    }

    #[test]
    fn the_next_steps_lead_with_the_package_manager() {
        let steps = next_steps();

        assert!(
            steps[0].contains("xearthlayer packages"),
            "the first step should open the package manager, got {:?}",
            steps[0]
        );
        assert!(
            steps.iter().any(|s| s.contains("packages install")),
            "the install command should still be listed"
        );
    }
}
