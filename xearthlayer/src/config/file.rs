//! Configuration file handling for ~/.xearthlayer/config.ini.
//!
//! Loads and saves user configuration with sensible defaults.
//! Settings structs live in [`super::settings`], constants in [`super::defaults`],
//! parsing in [`super::parser`], and serialization in [`super::writer`].

use ini::Ini;
use std::path::{Path, PathBuf};
use thiserror::Error;

// Re-export settings structs so that `super::file::ConfigFile` etc. still resolve
// for sibling modules (upgrade.rs, keys.rs) that use `use super::file::*`.
pub use super::settings::*;

// Re-export all defaults so that `super::file::DEFAULT_*` and helper fns still resolve
// for config/mod.rs re-exports.
pub use super::defaults::*;

/// Configuration file errors.
#[derive(Debug, Error)]
pub enum ConfigFileError {
    /// Failed to read config file
    #[error("Failed to read config file: {0}")]
    ReadError(#[from] ini::Error),

    /// Failed to write config file
    #[error("Failed to write config file: {0}")]
    WriteError(String),

    /// Invalid configuration value
    #[error("Invalid configuration: {section}.{key} = '{value}' - {reason}")]
    InvalidValue {
        section: String,
        key: String,
        value: String,
        reason: String,
    },

    /// Failed to create config directory
    #[error("Failed to create config directory: {0}")]
    DirectoryError(std::io::Error),
}

impl ConfigFile {
    /// Load configuration from the default path (~/.xearthlayer/config.ini).
    ///
    /// If the file doesn't exist, creates it with defaults.
    pub fn load() -> Result<Self, ConfigFileError> {
        let path = config_file_path();
        Self::load_from(&path)
    }

    /// Load configuration from a specific path.
    ///
    /// If the file doesn't exist, returns defaults.
    pub fn load_from(path: &Path) -> Result<Self, ConfigFileError> {
        Self::load_from_on(path, cfg!(target_os = "macos"))
    }

    /// [`load_from`](Self::load_from) as a Mac (`apple`) or another
    /// platform reads it: a Mac reads no `[gpu]` section (#487).
    pub fn load_from_on(path: &Path, apple: bool) -> Result<Self, ConfigFileError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let ini = Ini::load_from_file(path)?;
        super::parser::parse_ini(&ini, apple)
    }

    /// Save configuration to the default path (~/.xearthlayer/config.ini).
    pub fn save(&self) -> Result<(), ConfigFileError> {
        let path = config_file_path();
        self.save_to(&path)
    }

    /// Save configuration to a specific path.
    pub fn save_to(&self, path: &Path) -> Result<(), ConfigFileError> {
        self.save_to_on(path, cfg!(target_os = "macos"))
    }

    /// [`save_to`](Self::save_to) as a Mac (`apple`) or another platform
    /// writes it: a Mac writes no `[gpu]` section (#487).
    pub fn save_to_on(&self, path: &Path, apple: bool) -> Result<(), ConfigFileError> {
        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(ConfigFileError::DirectoryError)?;
        }

        let content = super::writer::to_config_string(self, apple);
        // Atomic: an interrupted save leaves the old file, never half of one.
        crate::cache::integrity::write_atomic(path, |w| {
            std::io::Write::write_all(w, content.as_bytes())
        })
        .map_err(|e| ConfigFileError::WriteError(e.to_string()))
    }

    /// Where packages are installed: `packages.install_location`, or
    /// [`crate::paths::packages_dir`] when it is unset (`init` writes it
    /// empty). The one statement of the rule: `run`, the package commands and
    /// manager, `scenery-index` and `diagnostics` all read it here, so they
    /// cannot look in different places.
    pub fn packages_dir(&self) -> PathBuf {
        self.packages
            .install_location
            .clone()
            .unwrap_or_else(crate::paths::packages_dir)
    }

    /// Create the default config file if it doesn't exist.
    ///
    /// Returns the path to the config file.
    pub fn ensure_exists() -> Result<PathBuf, ConfigFileError> {
        let path = config_file_path();
        if !path.exists() {
            let config = Self::default();
            config.save_to(&path)?;
        }
        Ok(path)
    }
}

/// The directory holding the configuration file.
///
/// Delegates to [`crate::paths`], which owns every path the program resolves.
pub fn config_directory() -> PathBuf {
    crate::paths::config_dir()
}

/// The path to `config.ini`.
pub fn config_file_path() -> PathBuf {
    crate::paths::config_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_dir_is_the_configured_install_location() {
        let mut config = ConfigFile::default();
        config.packages.install_location = Some(PathBuf::from("/media/FlightSim/Packages"));
        assert_eq!(
            config.packages_dir(),
            PathBuf::from("/media/FlightSim/Packages")
        );
    }

    #[test]
    fn packages_dir_without_an_install_location_is_the_resolvers() {
        let mut config = ConfigFile::default();
        config.packages.install_location = None;
        assert_eq!(config.packages_dir(), crate::paths::packages_dir());
    }

    #[test]
    fn test_default_config() {
        let config = ConfigFile::default();

        assert_eq!(config.provider.provider_type, "bing");
        assert!(config.provider.google_api_key.is_none());
        assert_eq!(config.cache.memory_size, DEFAULT_MEMORY_CACHE_SIZE);
        assert_eq!(config.cache.disk_size, DEFAULT_DISK_CACHE_SIZE);
        assert!(config.xplane.scenery_dir.is_none());
    }

    #[test]
    fn test_load_nonexistent_returns_defaults() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config_path = temp_dir.path().join("nonexistent.ini");

        let config = ConfigFile::load_from(&config_path).unwrap();
        let default = ConfigFile::default();

        assert_eq!(
            config.provider.provider_type,
            default.provider.provider_type
        );
        assert_eq!(
            config.executor.request_timeout_secs,
            default.executor.request_timeout_secs
        );
    }

    #[test]
    fn prefetch_is_enabled_by_default() {
        assert!(ConfigFile::default().prefetch.enabled);
    }
}
