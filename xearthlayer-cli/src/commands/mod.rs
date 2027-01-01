//! CLI command implementations.
//!
//! Each subcommand has its own module with argument definitions and handlers.
//!
//! # Command Modules
//!
//! - [`cache`] - Cache management (clear, stats)
//! - [`config`] - Configuration management (get, set, list, path)
//! - [`config_gpu`] - Choose the GPU X-Plane renders with and XEarthLayer's (`config gpu`)
//! - [`diagnostics`] - System diagnostics for bug reports
//! - [`gpu_choice`] - The GPU question the wizard and `config gpu` share
//! - [`init`] - Configuration initialization
//! - [`packages`] - Package management (install, remove, update)
//! - [`patches`] - Tile patches management (list, validate, path)
//! - [`run`] - Main command (mount all packages)
//! - [`scenery_index`] - SceneryIndex cache management (update, clear, status)
//! - [`setup`] - Interactive setup wizard

pub mod cache;
pub mod common;
pub mod config;
pub mod config_gpu;
pub mod diagnostics;
pub mod gpu_choice;
pub mod init;
pub mod migrate;
pub mod packages;
pub mod patches;
pub mod run;
pub mod scenery_index;
pub mod setup;
