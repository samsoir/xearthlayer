//! Core types and traits for the cache system.

use std::fmt;
use thiserror::Error;

/// Cache-related errors.
#[derive(Debug, Error)]
pub enum CacheError {
    /// I/O error during cache operations
    #[error("Cache I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Cache size limit exceeded
    #[error("Cache size limit exceeded: current={current}, limit={limit}")]
    SizeLimitExceeded { current: usize, limit: usize },

    /// Failed to acquire lock
    #[error("Failed to acquire cache lock")]
    LockError,

    /// Invalid cache configuration
    #[error("Invalid cache configuration: {0}")]
    InvalidConfig(String),
}

/// Which disk cache tier a write belongs to.
///
/// Chunk-tier writes are small and frequent (~14 KB, thousands per second);
/// DDS-tier writes are large and rare (11.17 MB, a few per second). Attributing
/// bytes to a tier keeps `chunk_disk_bytes_written` honest — see issue #216.
/// The lit tier (night lighting only) holds generated lit payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskTier {
    /// The chunk disk cache.
    Chunk,
    /// The DDS tile disk cache.
    Dds,
    /// The night lit payload disk cache.
    Lit,
}

impl DiskTier {
    /// Stable label for log fields.
    ///
    /// These exact strings already appear in disk cache log output; changing
    /// them would break existing log greps. Note the asymmetry — the chunk
    /// label is plural, the DDS and lit labels are not.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chunk => "chunks",
            Self::Dds => "dds",
            Self::Lit => "lit",
        }
    }
}

impl fmt::Display for DiskTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_tier_labels_are_stable() {
        assert_eq!(DiskTier::Chunk.as_str(), "chunks");
        assert_eq!(DiskTier::Dds.as_str(), "dds");
        assert_eq!(format!("{}", DiskTier::Chunk), "chunks");
        assert_eq!(format!("{}", DiskTier::Dds), "dds");
    }
}
