//! Task implementations for the executor framework.
//!
//! This module provides the tasks of a tile's job (`DdsGenerateJob`) and of
//! the cache GC job, containing the core business logic for tile processing.
//!
//! # DDS Pipeline Tasks
//!
//! A tile's job runs these tasks in order:
//!
//! - [`CachedTileProbeTask`] - Prefetch lane only: finds the tile already
//!   cached when the job is admitted, so the tasks after it return at once
//! - [`DownloadChunksTask`] - Downloads 256 satellite imagery chunks
//! - [`BuildAndCacheDdsTask`] - Assembles, encodes, and caches the DDS tile
//!
//! # Data Flow
//!
//! ```text
//! CachedTileProbe    → "tile_cached": bool, on a hit (prefetch lane only)
//! DownloadChunks     → "chunks": ChunkResults; each chunk downloaded with a
//!                      usable header is written to the chunk disk tier
//! BuildAndCacheDds   → takes "chunks", assembles them, discards the chunks
//!                      that do not decode from the chunk disk tier (#388),
//!                      encodes, and writes a whole tile (every chunk the
//!                      provider has imagery for, #541) to the memory and
//!                      DDS disk tiers
//! ```
//!
//! # Resource Types
//!
//! Each task declares its resource type for the executor's resource pools:
//! - `CachedTileProbeTask`: `ResourceType::DiskIO`
//! - `DownloadChunksTask`: `ResourceType::Network`
//! - `BuildAndCacheDdsTask`: `ResourceType::CPU`
//! - `CacheGcBatchTask`: `ResourceType::DiskIO`

mod build_and_cache_dds;
mod cache_gc_batch;
mod cached_tile_probe;
pub(crate) mod chunk_image;
mod download_chunks;
mod tile_chunks;

// Primary task types
pub use build_and_cache_dds::{BuildAndCacheDdsTask, DEMAND_BUILD_HELPERS};
pub use cache_gc_batch::{
    get_deleted_count_from_output, get_freed_bytes_from_output, CacheGcBatchTask, GcTally,
    OUTPUT_KEY_DELETED_COUNT, OUTPUT_KEY_FREED_BYTES,
};
pub use cached_tile_probe::{
    tile_already_cached, CachedTileProbeTask, CACHED_TILE_PROBE_TASK, TILE_CACHED_KEY,
};
pub use download_chunks::DownloadChunksTask;
