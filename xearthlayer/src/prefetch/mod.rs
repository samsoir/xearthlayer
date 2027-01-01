//! Predictive tile caching based on X-Plane telemetry.
//!
//! This module provides functionality to pre-fetch satellite imagery tiles
//! around the aircraft's position to reduce FPS drops when the simulator
//! loads new scenery.
//!
//! # Prefetch Strategies
//!
//! ## Adaptive Prefetcher
//!
//! Prefetch with flight phase detection (ground, transition, cruise):
//!
//! ```text
//! X-Plane Web API → WebApiAdapter → AircraftState
//!                                              ↓
//!                                    AdaptivePrefetchCoordinator
//!                                      ├─ PhaseDetector (ground/transition/cruise)
//!                                      ├─ PrefetchBox (square on the ground,
//!                                      │   heading-biased in cruise)
//!                                      └─ BoundaryStrategy (DSF region lifecycle)
//!                                              ↓
//!                                       PrefetchLane → prefetch executor
//! ```
//!
//! Prefetch is on or off by `prefetch.enabled` (`run --no-prefetch` and
//! `--no-cache` turn it off for a session). The frame-rate governor
//! ([`governor`]) limits the prefetch lane's admission rate while X-Plane's
//! frame rate is low.
//!
//! # X-Plane Setup
//!
//! None: position and sim state come from X-Plane's built-in Web API on
//! port 8086 (`WebApiAdapter`).

pub mod adaptive;
mod condition;
pub mod config;
pub mod coordinates;
mod error;
pub mod governor;
pub mod inference;
mod listener;
mod prewarm;
pub mod scenery_cache;
mod scenery_index;
mod state;
mod state_observer;
mod strategy;
pub mod tile_based;
pub mod types;

pub use condition::{
    AlwaysActiveCondition, MinimumSpeedCondition, NeverActiveCondition, PrefetchCondition,
};
pub use error::PrefetchError;
pub use listener::TelemetryListener;
pub use state::{
    resolve_state, AircraftState, BoxBoundsSnapshot, DetailedPrefetchStats, PrefetchState,
    PrefetchStatsSnapshot, PrefetchStatusSnapshot, SharedPrefetchStatus, StateInputs,
};
pub use strategy::Prefetcher;

// FUSE inference (still used by FUSE layer for position callbacks)
pub use config::FuseInferenceConfig;
pub use inference::{Direction, FuseRequestAnalyzer, LoadedEnvelope, TileRequestCallback};
pub use types::{InputMode, PrefetchTile, PrefetchZone, TurnDirection, TurnState};

// Scenery-aware prefetch
pub use scenery_index::{
    IndexingProgress, PackageIndexStats, SceneryIndex, SceneryIndexConfig, SceneryIndexError,
    SceneryTile,
};

// Cold-start prewarm
pub use prewarm::{
    prewarm_area, start_prewarm, DsfGridBounds, FileTerrainScanner, PrewarmHandle, PrewarmStatus,
    TerrainScanner,
};

// Scenery index cache
pub use scenery_cache::{
    cache_path as scenery_cache_path, cache_status, load_cache, save_cache, CacheLoadResult,
    CacheStatus,
};

// DSF tile types (used by FUSE layer and adaptive prefetch)
pub use tile_based::DsfTileCoord;

// Adaptive prefetch (DSF-aligned, phase-aware)
pub use adaptive::{AdaptivePrefetchConfig, AdaptivePrefetchCoordinator, FlightPhase};

// Prefetch state divergence detection (FUSE-side, #176)
pub use state_observer::PrefetchStateObserver;
