//! XEarthLayer CLI - Command-line interface
//!
//! This binary provides a command-line interface to the XEarthLayer library.
//!
//! # Architecture
//!
//! The CLI is organized into:
//! - `Cli` / `Commands`: Argument parsing (clap)
//! - `commands/*`: Individual command implementations
//! - `runner::CliRunner`: Common setup (logging, service creation)
//! - `error::CliError`: Centralized error handling with user-friendly messages
//!
//! # Configuration
//!
//! Settings are loaded on startup from the configuration file that
//! `xearthlayer::paths::config_file()` resolves for this platform
//! (`xearthlayer config path` prints it). CLI arguments override config file
//! values when specified.

mod commands;
mod error;
mod logging_init;
mod preflight;
mod runner;
mod signals;
mod stderr_detour;
mod tui_app;
mod ui;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use commands::cache::CacheAction;
use commands::common::ProviderType;
use commands::scenery_index::SceneryIndexAction;
use logging_init::{init_cli_logging, LogTarget};
use xearthlayer::config::ConfigFile;

// ============================================================================
// CLI Argument Definitions
// ============================================================================

/// `--version` output after the version: the notice GPLv3 asks interactive
/// programs to show (copyright, license, no warranty). `-V` stays the bare
/// version line.
const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\n",
    "Copyright (C) 2025-2026 XEarthLayer Contributors\n",
    "License GPL-3.0-or-later <https://www.gnu.org/licenses/gpl-3.0.html>\n",
    "This is free software: you are free to change and redistribute it.\n",
    "There is NO WARRANTY, to the extent permitted by law.",
);

#[derive(Parser)]
#[command(name = "xearthlayer")]
#[command(version = xearthlayer::VERSION)]
#[command(long_version = LONG_VERSION)]
#[command(about = "Satellite imagery streaming for X-Plane", long_about = None)]
struct Cli {
    /// Enable debug-level logging for the xearthlayer crate.
    ///
    /// Applies to the commands that write a log: `run` (xearthlayer.log) and
    /// the `packages` commands (xearthlayer-packages.log), both in the state
    /// directory. Other commands write no log and ignore it. Equivalent to
    /// setting `RUST_LOG=info,xearthlayer=debug`. Use this when filing bug
    /// reports or debugging download / cache issues.
    #[arg(long, global = true)]
    debug: bool,

    /// Enable Chrome Trace profiling output, written beside the log.
    ///
    /// Applies to `run` and the `packages` commands, the ones that write a
    /// log; other commands ignore it. Requires the `profiling` feature.
    #[arg(long, global = true)]
    profile: bool,

    /// Subcommand to run. If omitted, defaults to 'run'.
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a configuration file with default settings
    ///
    /// The file goes in the standard configuration directory for this system:
    /// ~/.config/xearthlayer/config.ini on Linux (honouring XDG_CONFIG_HOME),
    /// ~/Library/Application Support/XEarthLayer/config.ini on macOS.
    /// `xearthlayer config path` prints the path in use.
    Init,

    /// Interactive setup wizard for first-time configuration
    ///
    /// Guides you through configuring XEarthLayer for your system.
    /// Detects X-Plane installation, system hardware, and recommends
    /// optimal settings based on your CPU, memory, and storage.
    Setup,

    /// Get or set configuration values
    Config {
        #[command(subcommand)]
        command: commands::config::ConfigCommands,
    },

    /// Cache management commands
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },

    /// Move configuration and resources between layouts
    Migrate {
        #[command(subcommand)]
        action: Option<commands::migrate::MigrateAction>,

        /// Show what would change without changing anything
        #[arg(long)]
        dry_run: bool,
    },

    /// Scenery index cache management commands
    #[command(name = "scenery-index")]
    SceneryIndex {
        #[command(subcommand)]
        action: SceneryIndexAction,
    },

    /// Output system diagnostics for bug reports
    Diagnostics,

    /// Package manager commands (install and manage scenery packages)
    ///
    /// With no subcommand, in a terminal, opens the package manager.
    ///
    /// Region codes are hierarchical, so install, update, remove and info
    /// accept the start of a code and act on every package it selects,
    /// ignoring case:
    ///
    ///   NA          every North America package
    ///   NA-CANADA   NA-CANADA-WEST and NA-CANADA-EAST
    ///   AS-RUSSIA   AS-RUSSIA-CENTRAL and AS-RUSSIA-EAST
    ///   AF-SOUTH    exactly AF-SOUTH
    ///
    /// A full code still selects every code that starts with it, so EU also
    /// selects EU-WEST and EU-EAST. When a code selects more than one
    /// package, the matches are listed before anything is installed or
    /// removed.
    #[command(verbatim_doc_comment)]
    Packages {
        #[command(subcommand)]
        command: Option<commands::packages::PackagesCommands>,
    },

    /// Tile patches management commands (custom mesh/elevation tiles)
    ///
    /// Patches are pre-built Ortho4XP tiles with custom mesh/elevation data
    /// from airport addons. XEL generates textures dynamically for these tiles.
    Patches {
        #[command(subcommand)]
        command: commands::patches::PatchesCommands,
    },

    /// Start XEarthLayer and mount all installed ortho packages for X-Plane
    ///
    /// This is the main command for running XEarthLayer. It discovers all installed
    /// ortho packages and patches and mounts them as one FUSE filesystem, zzXEL_ortho,
    /// in your X-Plane Custom Scenery directory. DDS textures are generated on demand
    /// when X-Plane requests them. Ctrl+C, SIGTERM or closing the terminal unmounts
    /// cleanly.
    Run {
        /// Imagery provider (default: from config)
        #[arg(long, value_enum)]
        provider: Option<ProviderType>,

        /// Google Maps API key (default: from config)
        #[arg(long)]
        google_api_key: Option<String>,

        /// MapBox access token (default: from config)
        #[arg(long)]
        mapbox_token: Option<String>,

        /// Per-chunk download timeout in seconds (default: executor.request_timeout_secs)
        #[arg(long)]
        timeout: Option<u64>,

        /// Do not read or write the disk caches this session (memory cache only)
        #[arg(long)]
        no_cache: bool,

        /// Disable predictive tile prefetching
        #[arg(long)]
        no_prefetch: bool,

        /// Encoder for this session (default: texture.compressor)
        #[arg(long, value_parser = compressor_values())]
        compressor: Option<xearthlayer::system::CompressorKind>,

        /// ICAO airport code for cold-start pre-warming (e.g., LFBO, KJFK)
        ///
        /// When specified, pre-loads tiles around the airport before starting.
        /// Useful for pre-warming the cache before a flight. Not with
        /// --no-cache: only the memory cache would hold the tiles.
        #[arg(long, conflicts_with = "no_cache")]
        airport: Option<String>,
    },
}

// ============================================================================
// Main Entry Point
// ============================================================================

/// The command being run, as the preflight checks name it.
///
/// Exhaustive on purpose: a new subcommand must decide what it is called here
/// before it compiles, rather than silently inheriting another command's
/// prerequisites.
fn command_name(command: &Option<Commands>) -> &'static str {
    match command {
        // No subcommand defaults to `run`, so it gets `run`'s prerequisites.
        None | Some(Commands::Run { .. }) => "run",
        Some(Commands::Init) => "init",
        Some(Commands::Setup) => "setup",
        Some(Commands::Config {
            command: commands::config::ConfigCommands::Gpu,
        }) => "config gpu",
        Some(Commands::Config { .. }) => "config",
        Some(Commands::Cache { .. }) => "cache",
        Some(Commands::Migrate { .. }) => "migrate",
        Some(Commands::SceneryIndex { .. }) => "scenery-index",
        Some(Commands::Diagnostics) => "diagnostics",
        Some(Commands::Packages { .. }) => "packages",
        Some(Commands::Patches { .. }) => "patches",
    }
}

/// The log a command writes (#320).
///
/// Exhaustive like [`command_name`]: a new subcommand must decide here, and
/// the answer is never the flight log unless the command is `run`.
fn log_target(command: &Option<Commands>) -> LogTarget {
    match command {
        None | Some(Commands::Run { .. }) => LogTarget::Flight,
        Some(Commands::Packages { .. }) => LogTarget::Packages,
        Some(
            Commands::Init
            | Commands::Setup
            | Commands::Config { .. }
            | Commands::Cache { .. }
            | Commands::Migrate { .. }
            | Commands::SceneryIndex { .. }
            | Commands::Diagnostics
            | Commands::Patches { .. },
        ) => LogTarget::None,
    }
}

/// The airport requested on the command line, if any.
fn requested_airport(command: &Option<Commands>) -> Option<String> {
    match command {
        Some(Commands::Run { airport, .. }) => airport.clone(),
        _ => None,
    }
}

/// `run --compressor`'s values: `CompressorKind::NAMES`, the values
/// `texture.compressor` takes (#487), listed in the help.
fn compressor_values(
) -> impl clap::builder::TypedValueParser<Value = xearthlayer::system::CompressorKind> {
    use clap::builder::TypedValueParser;
    clap::builder::PossibleValuesParser::new(xearthlayer::system::CompressorKind::NAMES)
        .map(|name| name.parse().expect("a value clap accepted is a compressor"))
}

/// The compressor `run --compressor` asked for, if any (#487), for the
/// bootstrap context: the GPU checks and `run` read the session's
/// compressor there.
fn requested_compressor(command: &Option<Commands>) -> Option<xearthlayer::system::CompressorKind> {
    match command {
        Some(Commands::Run { compressor, .. }) => *compressor,
        _ => None,
    }
}

/// `run`'s prefetch flags, `--no-prefetch` and `--no-cache` (#475), for the
/// bootstrap context, where whether prefetch runs is decided for `run` and
/// the `prefetch-governor` check alike.
fn requested_prefetch_flags(command: &Option<Commands>) -> (bool, bool) {
    match command {
        Some(Commands::Run {
            no_prefetch,
            no_cache,
            ..
        }) => (*no_prefetch, *no_cache),
        _ => (false, false),
    }
}

fn main() -> ExitCode {
    // First, before anything allocates in earnest, and before any thread is
    // created — the arena ceiling only bounds arenas not yet made.
    //
    // Two glibc parameters, both from issue #227:
    //
    // - mmap threshold: glibc adapts it upward past the 10.66 MiB DDS tile
    //   size after a single allocate/free cycle, after which tiles come from
    //   arenas and are never returned on free. Pinning costs ~0.16 ms per tile
    //   and bounded arena retention at 4.6 MB against 191.5 MB in a 64-thread
    //   benchmark.
    // - arena ceiling: glibc's default of 8 x ncores lets every burst recruit
    //   fresh arenas, each keeping its own high-water mark forever. An
    //   11-hour flight reached a 6,091 MB arena holding 1,002 MB of live data,
    //   still growing at hour 10.75. Capped, the same route settled at
    //   3,916 MB within six minutes and held to the byte.
    //
    // Either can be overridden with MALLOC_MMAP_THRESHOLD_ / MALLOC_ARENA_MAX
    // or GLIBC_TUNABLES; an explicit user setting always wins.
    xearthlayer::metrics::configure_allocator();

    // Also before any thread: the environment is process-wide. XEarthLayer
    // never presents to a display, but the Vulkan stack opens one when it is
    // named, and the display server's refusal lands on the dashboard (#358).
    xearthlayer::system::disown_display();
    // Nor does it want the overlays and other implicit layers the Vulkan
    // loader injects into every process that creates an instance: MangoHud,
    // enabled system-wide, aborted it with a double free (#397).
    xearthlayer::system::exclude_implicit_vulkan_layers();

    let cli = Cli::parse();

    // Initialize logging once, to the log this command writes (#320): `run`
    // the flight log, `packages` its own, the rest none. Falls back to default
    // config (and therefore the default log path) if the user's config
    // file is missing or unparseable; that keeps first-run scenarios and
    // misconfigured installs from running with no diagnostic output. (#194)
    let config_for_logging = ConfigFile::load().unwrap_or_default();
    let _logging_guard = match init_cli_logging(
        log_target(&cli.command),
        &config_for_logging,
        cli.debug,
        cli.profile,
    ) {
        Ok(guard) => guard,
        Err(e) => {
            eprintln!(
                "warning: failed to initialize logging ({}); continuing without log file",
                e
            );
            None
        }
    };

    // Prerequisites run before dispatch, not inside `run`. Both `run` and the
    // setup wizard independently answer "does this installation exist" from the
    // same state, so a check that lived in `run` alone would leave `setup`
    // treating an existing user as new and discarding their settings.
    let (no_prefetch, no_cache) = requested_prefetch_flags(&cli.command);
    let mut ctx = xearthlayer::preflight::BootstrapContext::new(
        command_name(&cli.command),
        requested_airport(&cli.command),
    )
    .with_requested_compressor(requested_compressor(&cli.command))
    .with_prefetch_flags(no_prefetch, no_cache);

    let result = preflight::enforce(&mut ctx).and_then(|()| match cli.command {
        // Default to 'run' when no subcommand is provided
        None => commands::run::run(commands::run::RunArgs::default(), &ctx),

        Some(Commands::Init) => commands::init::run(),
        Some(Commands::Setup) => commands::setup::run(&ctx),
        Some(Commands::Config { command }) => commands::config::run(command, &ctx),
        Some(Commands::Cache { action }) => commands::cache::run(action),
        Some(Commands::Migrate { action, dry_run }) => commands::migrate::run(action, dry_run),
        Some(Commands::SceneryIndex { action }) => commands::scenery_index::run(action),
        Some(Commands::Diagnostics) => commands::diagnostics::run(&ctx),
        Some(Commands::Packages { command }) => commands::packages::run(command),
        Some(Commands::Patches { command }) => commands::patches::run(command),
        Some(Commands::Run {
            provider,
            google_api_key,
            mapbox_token,
            timeout,
            no_cache,
            // `no_prefetch` reaches `run` through the context (#475).
            no_prefetch: _,
            // `compressor` reaches `run` through the context (#487).
            compressor: _,
            airport,
        }) => commands::run::run(
            commands::run::RunArgs {
                provider,
                google_api_key,
                mapbox_token,
                timeout,
                no_cache,
                airport,
            },
            &ctx,
        ),
    });

    // Returning ExitCode (rather than calling process::exit) lets the
    // _logging_guard drop normally, which forces tracing-appender's
    // background writer to flush. Calling process::exit here would
    // truncate the log on every failed run — exactly the symptom #194
    // was filed to prevent. See CliError::report.
    let exit_code = match result {
        Ok(()) => 0u8,
        Err(e) => e.report(),
    };
    ExitCode::from(exit_code)
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::{
        command_name, log_target, requested_compressor, requested_prefetch_flags, Cli, Commands,
        LogTarget,
    };

    /// `--compressor` picks the encoder for one session, from the values
    /// `texture.compressor` takes (#487).
    #[test]
    fn run_takes_a_compressor_for_the_session() {
        for value in xearthlayer::system::CompressorKind::NAMES {
            let cli = Cli::try_parse_from(["xearthlayer", "run", "--compressor", value]).unwrap();
            match &cli.command {
                Some(Commands::Run { compressor, .. }) => {
                    assert_eq!(compressor.map(|kind| kind.config_value()), Some(value))
                }
                _ => panic!("run parsed as another command"),
            }
            assert_eq!(
                requested_compressor(&cli.command).map(|kind| kind.config_value()),
                Some(value),
                "the context gets the flag"
            );
        }
        assert!(Cli::try_parse_from(["xearthlayer", "run", "--compressor", "cuda"]).is_err());
        for argv in [&["xearthlayer", "run"][..], &["xearthlayer"][..]] {
            let cli = Cli::try_parse_from(argv).unwrap();
            assert_eq!(requested_compressor(&cli.command), None, "{argv:?}");
        }
    }

    /// The compressors are listed once (`CompressorKind::ALL`): `run
    /// --compressor` offers exactly them, in that order, and `config set
    /// texture.compressor` accepts exactly them. Catches: a list of values
    /// written out again and drifting.
    #[test]
    fn the_compressors_clap_and_config_set_take_are_compressor_kind_all() {
        use xearthlayer::config::ConfigKey;
        use xearthlayer::system::CompressorKind;

        let command = Cli::command();
        let run = command.find_subcommand("run").expect("run is a subcommand");
        let flag = run
            .get_arguments()
            .find(|arg| arg.get_id() == "compressor")
            .expect("run takes --compressor");
        let offered: Vec<String> = flag
            .get_possible_values()
            .iter()
            .map(|value| value.get_name().to_string())
            .collect();
        let all: Vec<String> = CompressorKind::ALL.iter().map(|k| k.to_string()).collect();
        assert_eq!(offered, all, "clap lists CompressorKind::ALL");
        for kind in CompressorKind::ALL {
            assert!(
                ConfigKey::TextureCompressor
                    .validate(&kind.to_string())
                    .is_ok(),
                "config set accepts {kind}"
            );
            assert_eq!(kind.to_string().parse::<CompressorKind>(), Ok(kind));
        }
        assert!(ConfigKey::TextureCompressor.validate("cuda").is_err());
        assert!("cuda".parse::<CompressorKind>().is_err());
    }

    /// `--no-prefetch` and `--no-cache` reach the context, where whether
    /// prefetch runs is decided (#475).
    #[test]
    fn the_prefetch_flags_reach_the_context() {
        let flags =
            |argv: &[&str]| requested_prefetch_flags(&Cli::try_parse_from(argv).unwrap().command);
        assert_eq!(
            flags(&["xearthlayer", "run", "--no-prefetch"]),
            (true, false)
        );
        assert_eq!(flags(&["xearthlayer", "run", "--no-cache"]), (false, true));
        assert_eq!(flags(&["xearthlayer", "run"]), (false, false));
        assert_eq!(flags(&["xearthlayer"]), (false, false));
        assert_eq!(flags(&["xearthlayer", "diagnostics"]), (false, false));
    }

    fn target_of(argv: &[&str]) -> LogTarget {
        let cli = Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        log_target(&cli.command)
    }

    /// `config gpu` is named apart from the other `config` commands: the
    /// GPU detection applies to it alone (#487).
    #[test]
    fn config_gpu_is_named_apart() {
        let name = |argv: &[&str]| command_name(&Cli::try_parse_from(argv).unwrap().command);
        assert_eq!(name(&["xearthlayer", "config", "gpu"]), "config gpu");
        assert_eq!(name(&["xearthlayer", "config", "path"]), "config");
        assert_eq!(
            target_of(&["xearthlayer", "config", "gpu"]),
            LogTarget::None
        );
    }

    #[test]
    fn only_run_writes_the_flight_log() {
        // #320: a package command opened during a flight erased its log.
        assert_eq!(target_of(&["xearthlayer"]), LogTarget::Flight);
        assert_eq!(target_of(&["xearthlayer", "run"]), LogTarget::Flight);

        assert_eq!(target_of(&["xearthlayer", "packages"]), LogTarget::Packages);
        assert_eq!(
            target_of(&["xearthlayer", "packages", "install", "na"]),
            LogTarget::Packages
        );
        assert_eq!(
            target_of(&["xearthlayer", "packages", "list"]),
            LogTarget::Packages
        );

        for argv in [
            &["xearthlayer", "init"][..],
            &["xearthlayer", "setup"],
            &["xearthlayer", "config", "path"],
            &["xearthlayer", "cache", "stats"],
            &["xearthlayer", "migrate", "status"],
            &["xearthlayer", "scenery-index", "status"],
            &["xearthlayer", "diagnostics"],
            &["xearthlayer", "patches", "list"],
        ] {
            assert_eq!(target_of(argv), LogTarget::None, "{argv:?}");
        }
    }

    /// Pre-warming fills the cache around an airport before the flight; with
    /// the disk tiers off only the memory tier would hold it, a few dozen
    /// tiles, so the combination is refused rather than silently wasted.
    #[test]
    fn airport_prewarm_cannot_be_combined_with_no_cache() {
        let Err(err) =
            Cli::try_parse_from(["xearthlayer", "run", "--no-cache", "--airport", "KJFK"])
        else {
            panic!("--airport with --no-cache must not parse");
        };
        let message = err.to_string();
        assert!(
            message.contains("--no-cache") && message.contains("--airport"),
            "{message}"
        );

        assert!(Cli::try_parse_from(["xearthlayer", "run", "--airport", "KJFK"]).is_ok());
        assert!(Cli::try_parse_from(["xearthlayer", "run", "--no-cache"]).is_ok());
    }

    #[test]
    fn run_has_no_dds_format_option() {
        // BC1 is the only format (#395): the option that chose it is gone.
        for argv in [
            ["xearthlayer", "run", "--dds-format", "bc1"],
            ["xearthlayer", "run", "--dds-format", "bc3"],
        ] {
            let Err(err) = Cli::try_parse_from(argv) else {
                panic!("{argv:?} must not parse");
            };
            assert!(
                err.to_string().contains("--dds-format"),
                "the error should name the removed option: {err}"
            );
        }
    }

    #[test]
    fn publish_is_no_longer_a_subcommand() {
        // Publishing moved to the xearthlayer-publish binary (#284). This
        // pins the removal so a later merge cannot quietly restore the
        // variant and with it the publisher's dependencies.
        let Err(err) = Cli::try_parse_from(["xearthlayer", "publish", "init", "."]) else {
            panic!("`xearthlayer publish` must not parse");
        };

        assert!(
            err.to_string().contains("publish"),
            "the error should name the removed subcommand: {err}"
        );
    }

    #[test]
    fn packages_help_explains_partial_region_codes() {
        // Prefix selection is invisible unless the help says so (#293).
        let mut cli = Cli::command();
        let packages = cli.find_subcommand_mut("packages").unwrap();

        let help = packages.render_long_help().to_string();
        assert!(help.contains("NA-CANADA"), "packages --help: {help}");

        for name in ["install", "update", "remove", "info"] {
            let help = packages
                .find_subcommand_mut(name)
                .unwrap()
                .render_long_help()
                .to_string();
            assert!(
                help.contains("or the start of one"),
                "{name} --help: {help}"
            );
        }
    }

    use super::commands::packages::PackagesCommands;

    fn packages_command(args: &[&str]) -> Result<Option<PackagesCommands>, clap::Error> {
        let argv = ["xearthlayer", "packages"].iter().chain(args);
        match Cli::try_parse_from(argv)?.command {
            Some(Commands::Packages { command }) => Ok(command),
            _ => panic!("expected a packages command"),
        }
    }

    /// A packages subcommand, which these tests always give.
    fn packages(args: &[&str]) -> Result<PackagesCommands, clap::Error> {
        packages_command(args).map(|command| command.expect("a subcommand"))
    }

    #[test]
    fn packages_with_no_subcommand_parses_to_none_for_the_manager() {
        assert!(matches!(packages_command(&[]), Ok(None)));
        assert!(matches!(
            packages_command(&["list"]),
            Ok(Some(PackagesCommands::List { .. }))
        ));
    }

    #[test]
    fn install_and_remove_take_several_regions() {
        let Ok(PackagesCommands::Install { regions, all, .. }) =
            packages(&["install", "NA", "EU-WEST"])
        else {
            panic!("install with two regions must parse");
        };
        assert_eq!((regions, all), (vec!["NA".into(), "EU-WEST".into()], false));

        let Ok(PackagesCommands::Remove { regions, all, .. }) =
            packages(&["remove", "AF", "AS-RUSSIA", "--force"])
        else {
            panic!("remove with two regions must parse");
        };
        assert_eq!(
            (regions, all),
            (vec!["AF".into(), "AS-RUSSIA".into()], false)
        );
    }

    #[test]
    fn install_and_remove_take_all_with_their_other_options() {
        let Ok(PackagesCommands::Install {
            regions,
            all,
            r#type,
            ..
        }) = packages(&["install", "--all", "--type", "overlay"])
        else {
            panic!("install --all must parse");
        };
        assert!(all && regions.is_empty());
        assert_eq!(
            xearthlayer_package::PackageType::from(r#type),
            xearthlayer_package::PackageType::Overlay
        );

        let Ok(PackagesCommands::Remove {
            regions,
            all,
            force,
            ..
        }) = packages(&["remove", "--all", "-f"])
        else {
            panic!("remove --all must parse");
        };
        assert!(all && force && regions.is_empty());
    }

    #[test]
    fn install_and_remove_need_regions_or_all_but_not_both() {
        for command in ["install", "remove"] {
            assert!(packages(&[command]).is_err(), "{command} with nothing");
            assert!(
                packages(&[command, "NA", "--all"]).is_err(),
                "{command} with a region and --all"
            );
        }
    }

    fn version_output(binary: &str, flag: &str) -> String {
        let Err(err) = <Cli as clap::Parser>::try_parse_from([binary, flag]) else {
            panic!("{flag} must stop parsing to print the version");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        err.to_string()
    }

    #[test]
    fn long_version_states_the_license_and_the_absence_of_warranty() {
        let out = version_output("xearthlayer", "--version");

        assert!(
            out.starts_with(&format!("xearthlayer {}\n", env!("CARGO_PKG_VERSION"))),
            "{out}"
        );
        assert!(out.contains("XEarthLayer Contributors"), "{out}");
        assert!(out.contains("GPL-3.0-or-later"), "{out}");
        assert!(out.contains("NO WARRANTY"), "{out}");
    }

    #[test]
    fn short_version_is_the_version_alone() {
        let out = version_output("xearthlayer", "-V");

        assert_eq!(
            out.trim_end(),
            format!("xearthlayer {}", env!("CARGO_PKG_VERSION"))
        );
    }
}
