//! Pre-warm prefetcher for cold-start cache warming.
//!
//! This module provides a one-shot prefetcher that loads tiles around a
//! specific airport before the flight starts, using terrain file scanning.
//!
//! # Architecture
//!
//! The prewarm system is decomposed into focused sub-modules:
//!
//! ```text
//! start_prewarm() (entry point)
//!     │
//!     ├─► grid.rs: the area around the airport
//!     │     └─ prewarm_area(), DsfGridBounds
//!     │
//!     ├─► scanner.rs: Terrain file discovery
//!     │     └─ TerrainScanner trait, FileTerrainScanner
//!     │
//!     └─► context.rs: Job execution with authoritative tracking
//!           └─ PrewarmContext, PrewarmStatus, PrewarmHandle
//! ```
//!
//! # Workflow
//!
//! 1. Take the DSF (1°×1°) tiles of X-Plane's window around the airport,
//!    grown by a buffer (`prewarm_area`, #508)
//! 2. Scan `terrain/` folders to find tiles within the area's bounds
//! 3. Start prewarm context (filters memory cache + disk tiles, submits jobs, tracks completion)
//! 4. Query status via PrewarmHandle
//!
//! # Example
//!
//! ```ignore
//! // Find tiles to prewarm
//! let scanner = FileTerrainScanner::new(ortho_index);
//! let dsf_tiles = prewarm_area(lat, lon);
//! let bounds = DsfGridBounds::from_tiles(&dsf_tiles);
//! let tiles = scanner.scan(&bounds);
//!
//! // Start prewarm and get handle
//! let handle = start_prewarm(
//!     "KSFO".to_string(),
//!     tiles,
//!     dds_client,
//!     memory_cache,
//!     ortho_index,
//!     &runtime,
//! );
//!
//! // Query status in UI loop
//! let status = handle.status();
//! if status.is_complete {
//!     println!("Done: {}/{}", status.completed, status.total);
//! }
//! ```

mod context;
mod grid;
mod scanner;

// Public API
pub use context::{start_prewarm, PrewarmHandle, PrewarmStatus};
pub use grid::{prewarm_area, DsfGridBounds};
pub use scanner::{FileTerrainScanner, TerrainScanner};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prewarm_area_exported() {
        assert_eq!(prewarm_area(37.619, -122.375).len(), 30);
    }
}
