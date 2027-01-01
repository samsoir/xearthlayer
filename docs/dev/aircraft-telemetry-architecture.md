# Aircraft Position & Telemetry Architecture

> **Status (2026-10-20, updated 2027-01-01):** Module 3 (the Scene Tracker) and the APT
> `InferenceAdapter` described below were deleted in #204. Neither had a
> production consumer on any platform, and on macOS the kernel page cache hides
> the repeat reads they were designed around. The live position sources are the
> X-Plane Web API (`PositionSource::Telemetry`) and the `--airport` reference
> (`ManualReference`). The online ATC network adapter was removed in #79; its
> `OnlineNetwork` variant remains with no producer. `PositionSource` has no
> `SceneInference` variant. The Scene Tracker sections stay as the record of a
> design that was built and then removed. Module 2 and the code mapping below
> are the plan as written in January 2026 and are not current: prefetch status is
> `PrefetchState` (`prefetch/state.rs`), and submission goes through the
> prefetch lane (`PrefetchLane`).

This document specifies the architecture for aircraft position tracking, scene loading analytics, and prefetch coordination in XEarthLayer.

## Overview & Philosophy

XEarthLayer requires knowledge of the aircraft's position and trajectory to efficiently stream scenery. This data can come from multiple sources with varying accuracy. The architecture separates concerns into three distinct modules that collaborate through well-defined interfaces.

### Design Principles

1. **Separation of Concerns**: Each module has a single responsibility
2. **Independence**: Modules operate independently - disabling one doesn't break others
3. **SOLID**: Dependencies are injected, interfaces are trait-based
4. **Observable**: Modules expose their state for consumers via broadcast + query APIs
5. **Testability**: Each module can be tested in isolation with mock dependencies

### Module Overview

```
┌─────────────────────────────────────────────────────────────────────────────┐
│                              FUSE Layer                                     │
│                    (DDS access events - empirical data)                     │
└───────────────────────────────┬─────────────────────────────────────────────┘
                                │ unbounded channel (fire-and-forget)
                                ▼
┌─────────────────────────────────────────────────────────────────────────────┐
│                     X-Plane Request Model (Module 3)                        │
│         Scene Tracker - maintains model of X-Plane's requests               │
│                                                                             │
│  • Stores DDS tile coordinates (empirical data)                             │
│  • Detects burst patterns (session init, boundary crossing)                 │
│  • Exposes loaded regions for queries                                       │
│  • Does NOT interpret - consumers derive meaning                            │
└───────────────────────────────┬─────────────────────────────────────────────┘
                                │ burst events + query API
                                ▼
┌─────────────────────────────────────────────────────────────────────────────┐
│              Aircraft Position & Telemetry - APT (Module 1)                 │
│           Single source of truth for aircraft state                         │
│                                                                             │
│  Position Model: Maintains best-known position, refined by multiple sources │
│                                                                             │
│  Inputs (via channels):                                                     │
│  • X-Plane Web API - ~10m accuracy, continuous                              │
│  • Prewarm position (airport ICAO) - ~100m accuracy, one-time seed          │
│  • Scene Tracker inference - ~100km accuracy, on burst completion           │
│                                                                             │
│  Outputs:                                                                   │
│  • Broadcast channel (position updates at 1Hz)                              │
│  • Query API (position, vectors, telemetry status)                          │
└───────────────────────────────┬─────────────────────────────────────────────┘
                                │ broadcast + query
                                ▼
┌─────────────────────────────────────────────────────────────────────────────┐
│                       Prefetch System (Module 2)                            │
│              Predicts and preloads scenery tiles                            │
│                                                                             │
│  • Observes APT for aircraft position/heading                               │
│  • Queries Scene Tracker for loaded regions (avoid re-prefetching)          │
│  • Submits prefetch jobs during quiet periods                               │
└─────────────────────────────────────────────────────────────────────────────┘
```

---

## Module 1: Aircraft Position & Telemetry (APT)

### Responsibility

Provide a **single source of truth** for aircraft position and vector data via a **Position Model** that is continuously refined by multiple data sources with varying accuracy.

### Core Concept: Position Model

Instead of simple source switching (use GPS if available, else use inference), APT maintains a **persistent position model** that is refined by the best available data:

> **The model is the source of truth, not any single input. Inputs refine the model based on their accuracy and freshness.**

This mirrors how real aircraft navigation works:
- **GPS** → Primary, recalibrates the model when available
- **IRS** → Maintains the model via dead reckoning when GPS drops
- **Initial alignment** → Seeds the model at startup

For XEL:
- **Web API** → Primary, high accuracy: dataref IDs looked up over REST, then a 10 Hz WebSocket subscription (`aircraft_position/web_api/`)
- **Prewarm** → Seeds model at startup (airport ICAO location)
- **Scene Inference** → Maintained the model when the Web API was unavailable (removed in #204)

### Data Sources

| Source | Accuracy | Confidence Decay | Update Pattern | When Available |
|--------|----------|------------------|----------------|----------------|
| X-Plane Web API | ~10m | None (continuous) | 10 Hz WebSocket updates, broadcast at 1 Hz | X-Plane running |
| Prewarm (Airport ICAO) | ~100m | Rapid (static fix) | One-time seed | `--airport` flag used |

**Key distinction: Accuracy vs Confidence**
- **Accuracy**: Inherent precision of the measurement (the Web API is more precise than an airport fix)
- **Confidence**: Likelihood the position is still correct (Prewarm decays rapidly as aircraft moves)

### State Model

```rust
/// Position accuracy in meters (lower is better).
///
/// Each position source reports its inherent measurement precision.
/// This is combined with timestamp freshness to select the best position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionAccuracy(pub f32);

impl PositionAccuracy {
    /// X-Plane Web API - meter-level precision
    pub const TELEMETRY: Self = Self(10.0);

    /// Online ATC network - no producer since #79
    pub const ONLINE_NETWORK: Self = Self(10.0);

    /// Manual reference point (airport ICAO from `--airport`)
    pub const MANUAL_REFERENCE: Self = Self(100.0);
}

/// Telemetry connection status (is X-Plane Web API telemetry arriving?)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TelemetryStatus {
    /// Telemetry received within the timeout
    Connected,
    /// No telemetry within the timeout, or none yet
    #[default]
    Disconnected,
}

/// Source of the current position data
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionSource {
    /// From the X-Plane Web API
    Telemetry,
    /// From an online ATC network (no producer since #79)
    OnlineNetwork,
    /// User-provided reference point (`--airport`)
    ManualReference,
}

/// How the track value was determined
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackSource {
    /// From the Web API (`sim/flightmodel/position/hpath`)
    Telemetry,
    /// Derived from position history (`FlightPathHistory`)
    Derived,
    /// Not available
    #[default]
    Unavailable,
}

/// Aircraft state snapshot
#[derive(Debug, Clone)]
pub struct AircraftState {
    pub latitude: f64,
    pub longitude: f64,
    pub track: Option<f32>,        // Ground track, degrees true
    pub track_source: TrackSource,
    pub heading: f32,              // Degrees true, 0 if unknown
    pub ground_speed: f32,         // Knots, 0 if unknown
    pub altitude: f32,             // Feet MSL, 0 if unknown
    pub timestamp: Instant,        // When this was measured
    pub source: PositionSource,
    pub accuracy: PositionAccuracy,
    pub on_ground: bool,           // From the Web API's sim state
}

/// Complete APT status for consumers
#[derive(Debug, Clone)]
pub struct AircraftPositionStatus {
    /// Current aircraft state (if any position data available)
    pub state: Option<AircraftState>,

    /// Is X-Plane sending telemetry? (independent of position source)
    pub telemetry_status: TelemetryStatus,

    /// Are heading/speed/altitude available? (only from telemetry)
    pub vectors_available: bool,
}
```

**Key distinction:**
- `TelemetryStatus` answers: "Is the X-Plane Web API reachable?"
- `PositionSource` answers: "Where did this position come from?"
- `PositionAccuracy` answers: "How precise is this measurement?"
- `timestamp` answers: "How fresh is this data?" (callers judge staleness)

These are independent. For example:
- Telemetry could be Connected but the model still holds an older position (brief gap)
- Prewarm position is high accuracy but becomes stale quickly once sim starts

### Position Model Selection Logic

```rust
impl PositionModel {
    /// Determine if an update should replace the current position
    /// (`model.rs`, `should_accept_at`).
    pub fn should_accept_at(&self, update: &AircraftState, now: Instant) -> bool {
        let Some(current) = &self.current else {
            return true; // No position yet - accept anything
        };

        // 1. Higher accuracy always wins (lower meters = better)
        if update.accuracy.is_better_than(&current.accuracy) {
            return true;
        }

        // 2. A stale current position is replaced by any update
        if current.is_stale_at(self.stale_threshold, now) {
            return true;
        }

        // 3. Equal accuracy: the fresher update wins
        update.accuracy == current.accuracy && update.timestamp > current.timestamp
    }
}
```

### Public Interface

```rust
/// Trait for querying aircraft position (pull API)
pub trait AircraftPositionProvider: Send + Sync {
    /// Get complete aircraft position status
    fn status(&self) -> AircraftPositionStatus;

    /// Get current position if available (convenience method)
    fn position(&self) -> Option<(f64, f64)>;

    /// Get telemetry connection status
    fn telemetry_status(&self) -> TelemetryStatus;

    /// Get the source of current position data
    fn position_source(&self) -> Option<PositionSource>;

    /// Check if we have any position data
    fn has_position(&self) -> bool;

    /// Check if vector data (heading, speed, altitude) is available
    fn has_vectors(&self) -> bool;
}

/// Trait for subscribing to position updates (push API)
pub trait AircraftPositionBroadcaster: Send + Sync {
    /// Subscribe to position updates (broadcast at 1Hz max)
    fn subscribe(&self) -> broadcast::Receiver<AircraftState>;
}
```

### Internal Components

1. **WebApiAdapter**: Looks up dataref IDs over REST, then subscribes over a WebSocket for 10 Hz updates of position, track, heading, speed, altitude and sim state; sends positions to the aggregator and reconnects after 5 s on a drop (`aircraft_position/web_api/`)
2. **InferenceAdapter**: Subscribed to Scene Tracker burst events and derived a position on burst completion, with a 30s fallback timer (removed in #204)
3. **PositionModel**: Maintains best-known position, applies selection logic
4. **StateAggregator**: Receives updates from all sources, applies to model, broadcasts changes at 1Hz
5. **FlightPathHistory**: Keeps recent positions and derives a track from them when the source gives none (`TrackSource` records which)

### Behavior

- Position model persists across source transitions (no "lost" position)
- Higher accuracy sources always update the model immediately
- Stale positions can be replaced by fresher lower-accuracy data (configurable threshold)
- Broadcasts position updates at 1Hz max (rate-limited to avoid flooding)
- Query API always returns latest known state with timestamp (callers judge freshness)

### Telemetry status

When telemetry stops for longer than the timeout (5 s), the aggregator logs `Telemetry timeout, marking as disconnected` at INFO. At the next telemetry it logs `Telemetry back, marking as connected` with `gap_ms`, the time since the last telemetry; the session's first telemetry logs nothing. The prefetch runner's `Telemetry stale` and `Telemetry resumed` lines are its own safe mode, past 5 s, and are separate.

### State Transitions

> The Inferred states went with the Scene Tracker (#204). Today the model goes from No Data to Prewarm (with `--airport`) and to Web API when telemetry arrives.

```
┌──────────────┐     prewarm --airport LFBO      ┌──────────────┐
│   No Data    │ ──────────────────────────────► │   Prewarm    │
│              │                                 │ (100m, fresh)│
└──────────────┘                                 └──────┬───────┘
       │                                                │
       │ first burst completes                          │ prewarm stale
       │ (no prewarm)                                   │ + burst completes
       ▼                                                ▼
┌──────────────┐      prewarm stale              ┌──────────────┐
│   Inferred   │ ◄───────────────────────────────│   Inferred   │
│  (100km)     │      + no telemetry             │  (100km)     │
└──────┬───────┘                                 └──────┬───────┘
       │                                                │
       │ Web API connects                               │ Web API
       │ (10m > 100km)                                  │ connects
       ▼                                                ▼
┌──────────────────────────────────────────────────────────────┐
│                     Web API (10m)                              │
│              Always wins - highest accuracy                   │
└──────────────────────────────────────────────────────────────┘
```

---

## Module 2: Prefetch System

> Not implemented as written. See [Adaptive Prefetch](adaptive-prefetch-design.md) for the prefetch system as built.

### Responsibility

Predict and preload scenery tiles of 1x1 deg web mercator based on aircraft position, heading, and scene loading patterns.

### Dependencies

- **APT Module**: Observer for position/heading data
- **Scene Tracker**: Query for loaded areas (to avoid re-prefetching)
- **DDS Client**: Submit prefetch jobs to executor

### State Model

```rust
pub struct PrefetchStatus {
    pub mode: PrefetchMode,
    pub stats: PrefetchStats,
}

pub enum PrefetchMode {
    /// Actively prefetching based on position/heading
    Active,
    /// Idle - no position data or nothing to prefetch
    Idle,
    /// Disabled by configuration
    Disabled,
}

pub struct PrefetchStats {
    pub cycles_completed: u64,
    pub tiles_submitted: u64,
    pub tiles_from_cache: u64,
    pub last_cycle_tiles: u64,
}
```

### Public Interface

```rust
/// Trait for querying prefetch status
pub trait PrefetchStatusProvider: Send + Sync {
    /// Get current prefetch status
    fn status(&self) -> PrefetchStatus;
}
```

### Behavior

- Observes APT for position updates
- Uses Scene Tracker to understand what X-Plane has loaded
- During quiet periods (no active X-Plane loading), predicts and prefetches
- Respects executor backpressure to avoid overloading the pipeline
- Operates independently - can be disabled without affecting APT
- Tracks state of the prefetch jobs allowing for progress and state display in UI and interactions (pause/resume/cancel)

---

## Module 3: X-Plane Request Model (Scene Tracker)

### Responsibility

Build and maintain a **mental model** of what scenery X-Plane has loaded, detect loading patterns, and provide data for position inference and prefetch prediction.

**Important boundary**: The Scene Tracker does NOT interpret or infer meaning from the data. It maintains a factual model of what X-Plane has requested. Interpretation (e.g., "the aircraft is probably here") is the responsibility of consumers like APT.

### Input

- **FUSE Events**: Unbounded channel of DDS file access events from FUSE layer

### What FUSE Provides vs What Scene Tracker Does

| FUSE Layer Responsibility | Scene Tracker Responsibility |
|---------------------------|------------------------------|
| Detect file access | Track which tiles have been accessed |
| Parse DDS path to extract tile coordinates | Aggregate tiles into a coherent model |
| Send event immediately (no blocking) | Detect temporal patterns (bursts) |
| No interpretation of meaning | Expose data for consumers to interpret |

### Data Model Philosophy

**Empirical data is the foundation. Inference is a calculation on top.**

- **Store**: What X-Plane actually requested (DDS tile coordinates)
- **Derive**: 1x1 regions, position, bounds, etc. via calculation
- **Never assume**: Mapping between DDS tiles and geographic regions

This separation means:
- The model reflects reality
- Inference logic can evolve independently
- Multiple consumers can apply different inference strategies
- Testing is straightforward

### State Model

```rust
/// A DDS texture tile coordinate (empirical data - what X-Plane requested)
pub struct DdsTileCoord {
    pub row: u32,   // Web Mercator tile row
    pub col: u32,   // Web Mercator tile column
    pub zoom: u8,   // Zoom level (e.g., 14, 16)
}

impl DdsTileCoord {
    /// Derive the geographic center of this tile
    pub fn to_lat_lon(&self) -> (f64, f64) {
        // Web Mercator -> WGS84 conversion
        let n = 2.0_f64.powi(self.zoom as i32);
        let lon = (self.col as f64 / n) * 360.0 - 180.0;
        let lat_rad = (std::f64::consts::PI * (1.0 - 2.0 * self.row as f64 / n)).sinh().atan();
        (lat_rad.to_degrees(), lon)
    }

    /// Derive which 1x1 region this tile falls within
    pub fn to_geo_region(&self) -> GeoRegion {
        let (lat, lon) = self.to_lat_lon();
        GeoRegion {
            lat: lat.floor() as i32,
            lon: lon.floor() as i32,
        }
    }
}

/// A 1x1 geographic region (derived, not stored)
#[derive(Hash, Eq, PartialEq, Clone, Copy)]
pub struct GeoRegion {
    pub lat: i32,  // Floor of latitude (e.g., 53 for 53.5)
    pub lon: i32,  // Floor of longitude (e.g., 9 for 9.7)
}

/// Scene loading state - empirical model of X-Plane's requests
pub struct SceneLoadingState {
    /// DDS tiles X-Plane has requested this session (empirical data)
    pub requested_tiles: HashSet<DdsTileCoord>,

    /// Tiles requested in the current/most recent burst
    pub current_burst_tiles: Vec<DdsTileCoord>,

    /// Is a loading burst currently in progress?
    pub burst_active: bool,

    /// Timestamp of last tile access
    pub last_activity: Instant,

    /// Timestamp when current burst started (if active)
    pub burst_started: Option<Instant>,

    /// Total tile requests this session
    pub total_requests: u64,
}

/// A completed loading burst (for event broadcasting)
pub struct LoadingBurst {
    pub tiles: Vec<DdsTileCoord>,
    pub started: Instant,
    pub ended: Instant,
}

/// Burst classification (determined by consumers, not Scene Tracker)
pub enum BurstType {
    /// Large burst at session start
    SessionInit,
    /// Burst when aircraft crosses region boundary
    BoundaryCrossing,
    /// Small burst (texture refresh, etc.)
    Minor,
}
```

### Public Interface

```rust
/// Trait for querying scene loading state (pull API)
pub trait SceneTracker: Send + Sync {
    /// Get all DDS tiles X-Plane has requested this session (empirical data)
    fn requested_tiles(&self) -> HashSet<DdsTileCoord>;

    /// Check if a specific DDS tile has been requested
    fn is_tile_requested(&self, tile: &DdsTileCoord) -> bool;

    /// Check if X-Plane is currently in a loading burst
    fn is_burst_active(&self) -> bool;

    /// Get tiles from the current/most recent burst
    fn current_burst_tiles(&self) -> Vec<DdsTileCoord>;

    /// Get total number of tile requests this session
    fn total_requests(&self) -> u64;

    // === Derived queries (calculated from empirical data) ===

    /// Derive which 1x1 regions have been loaded (calculated, not stored)
    fn loaded_regions(&self) -> HashSet<GeoRegion>;

    /// Check if a 1x1 region has any requested tiles
    fn is_region_loaded(&self, region: &GeoRegion) -> bool;

    /// Derive the geographic bounding box of all requested tiles
    fn loaded_bounds(&self) -> Option<GeoBounds>;
}

/// Geographic bounding box (derived from tile coordinates)
pub struct GeoBounds {
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
}

impl GeoBounds {
    /// Get the center point of the bounds
    pub fn center(&self) -> (f64, f64) {
        (
            (self.min_lat + self.max_lat) / 2.0,
            (self.min_lon + self.max_lon) / 2.0,
        )
    }
}

/// Trait for subscribing to scene loading events (push API)
pub trait SceneTrackerEvents: Send + Sync {
    /// Subscribe to completed loading bursts
    fn subscribe_bursts(&self) -> broadcast::Receiver<LoadingBurst>;

    /// Subscribe to individual tile access events (high volume)
    fn subscribe_tile_access(&self) -> broadcast::Receiver<DdsTileCoord>;
}
```

### Consumer Responsibilities

The Scene Tracker provides empirical data. Consumers derive meaning from it:

| Consumer | What They Do With Scene Tracker Data |
|----------|--------------------------------------|
| **APT Module** | Derives position from center of loaded bounds (on burst completion) |
| **Prefetch System** | Queries loaded regions to avoid re-prefetching, predicts next regions |
| **Dashboard** | Could display loaded area visualization |

### Position Inference (APT's Responsibility)

APT's InferenceAdapter subscribes to burst completion events and derives position:

```rust
// In APT module, NOT Scene Tracker
impl InferenceAdapter {
    /// Run the inference loop (spawned as background task).
    async fn run(mut self, position_tx: mpsc::Sender<AircraftState>) {
        let mut fallback_interval = tokio::time::interval(Duration::from_secs(30));

        loop {
            tokio::select! {
                // Trigger 1: Burst completed
                Ok(burst) = self.burst_rx.recv() => {
                    self.infer_and_send(&position_tx).await;
                }
                // Trigger 2: Fallback timer (for steady-state flying)
                _ = fallback_interval.tick() => {
                    self.infer_and_send(&position_tx).await;
                }
            }
        }
    }

    async fn infer_and_send(&self, tx: &mpsc::Sender<AircraftState>) {
        if let Some(bounds) = self.scene_tracker.loaded_bounds() {
            let (lat, lon) = bounds.center();
            let inferred = AircraftState {
                latitude: lat,
                longitude: lon,
                heading: 0.0,
                ground_speed: 0.0,
                altitude: 0.0,
                timestamp: Instant::now(),
                source: PositionSource::SceneInference,
                accuracy: PositionAccuracy::SCENE_INFERENCE,
            };
            let _ = tx.send(inferred).await;
        }
    }
}
```

**Note**: Heading could potentially be derived from burst patterns (direction of new tile requests), but this is speculative and would require tracking request order over time. This is a potential future enhancement.

### Burst Detection Logic

```rust
// Configuration
const BURST_QUIET_THRESHOLD: Duration = Duration::from_millis(500);
const BURST_MIN_TILES: usize = 3;

// A burst ends when no tile requests for BURST_QUIET_THRESHOLD
// A burst is significant if it contains >= BURST_MIN_TILES
```

### FUSE Integration (Informer Pattern)

```rust
/// Event sent from FUSE to Scene Tracker (empirical data)
pub struct FuseAccessEvent {
    /// The DDS tile coordinates (parsed from filename)
    pub tile: DdsTileCoord,

    /// Timestamp of access
    pub timestamp: Instant,
}
```

**Priority Order in FUSE Layer:**

1. **Return DDS resource to X-Plane** (critical path - X-Plane is waiting)
2. **Inform Scene Tracker** (secondary - async, fire-and-forget)

The informing step should NEVER delay the DDS response. Implementation approach:

```rust
// In FUSE read handler (pseudocode)
async fn handle_dds_read(&self, path: &str) -> Result<DdsData> {
    // 1. CRITICAL PATH: Get/generate the DDS resource
    let dds_data = self.get_or_generate_dds(path).await?;

    // 2. SECONDARY: Inform Scene Tracker (fire-and-forget, non-blocking)
    if let Some(tile_coord) = parse_dds_path(path) {
        // try_send on unbounded channel - never blocks
        let _ = self.scene_tracker_tx.send(FuseAccessEvent {
            tile: tile_coord,
            timestamp: Instant::now(),
        });
    }

    // 3. Return to X-Plane immediately
    Ok(dds_data)
}
```

**Key points:**
- Parsing the filename is cheap (string manipulation)
- Channel send is non-blocking (unbounded channel)
- Even if parsing fails, DDS delivery continues
- Scene Tracker processes events asynchronously in its own task

### Why Unbounded Channel?

| Consideration | Decision |
|---------------|----------|
| FUSE must not block | Unbounded = no backpressure |
| Event loss unacceptable | Unbounded = guaranteed delivery |
| Memory concern? | Bounded by session: ~10K-50K tiles typical |
| What if tracker is slow? | Events queue, processed eventually |

---

## Data Flow Diagram

```
                                    X-Plane
                                       │
                                       │ HTTP (Web API)
                                       ▼
                              ┌─────────────────┐
                              │  WebApiAdapter   │
                              └────────┬────────┘
                                       │ SimState → AircraftState (10m accuracy)
        ┌──────────────────────────────┼──────────────────────────────┐
        │                              │                              │
        │   Prewarm ───────────────────┤                              │
        │   (100m accuracy, one-time)  │                              │
        │                              ▼                              │
        │              ┌───────────────────────────────┐              │
        │              │    Aircraft Position &        │              │
        │              │    Telemetry (APT)            │              │
        │              │                               │              │
        │              │  ┌─────────────────────────┐  │              │
        │   burst +    │  │    Position Model       │  │  broadcast   │
        │   30s timer  │  │  (selects best source)  │  │  @ 1Hz       │
        │      ┌───────┼──│                         │──┼───────┐      │
        │      │       │  └─────────────────────────┘  │       │      │
        │      │       └───────────────────────────────┘       │      │
        │      │                                               │      │
        │      │                                               ▼      │
        │      │                                    ┌──────────────────┴──┐
        │      │                                    │  Dashboard (TUI)    │
        │      │                                    │  • Telemetry status │
        │      │                                    │  • Position display │
        │      │                                    └─────────────────────┘
        │      │
        │      │       query loaded regions
        ▼      │       ┌───────────────────────────────────────┐
┌──────────────┴───────────┐                     ┌─────────────┴───────────┐
│  X-Plane Request Model   │                     │    Prefetch System      │
│  (Scene Tracker)         │                     │                         │
│                          │◄────────────────────│  • Observes APT         │
│  • Stores DDS tile coords│  query loaded       │  • Queries Scene Tracker│
│  • Detects burst patterns│  regions            │  • Predicts next regions│
│  • Exposes empirical data│                     │  • Submits prefetch jobs│
│                          │                     │                         │
└──────────────┬───────────┘                     └─────────────────────────┘
               ▲
               │ unbounded channel (DdsTileCoord events)
               │
┌──────────────┴───────────┐
│      FUSE Layer          │
│  (parses DDS filenames)  │
│  (sends tile coords)     │
└──────────────────────────┘
```

**Key principle**: Data flows up from empirical observations (FUSE) through the Scene Tracker. APT maintains a Position Model that is refined by three sources: Web API (primary), Prewarm (seed), and Scene Inference (fallback). The Prefetch System observes APT for position and queries Scene Tracker for loaded regions.

---

## Current Code Mapping

> Historical: the plan as written. Phase 2 (APT) and the dashboard shipped in v0.3.0 and the Web API source in v0.4.0; the Scene Tracker and inference were removed in #204.

### Existing Components -> New Architecture

| Current Code | New Location | Changes Needed |
|--------------|--------------|----------------|
| `TelemetryListener` | APT Module | Replaced by WebApiAdapter, send to aggregator channel |
| `SharedPrefetchStatus` | Split | APT state + Prefetch stats become separate |
| `TileBasedPrefetcher.BurstTracker` | Scene Tracker | Extract to standalone module |
| `DdsAccessEvent` | Deleted (#234) | Its channel was never drained; Scene Tracker's `FuseAccessEvent` already carries this signal |
| `DsfTileCoord` | Remove/Replace | Use `DdsTileCoord` (empirical) + `GeoRegion` (derived) |
| `handle_telemetry_update()` | APT Module | Remove from prefetcher |
| `update_inferred_position()` | APT derives from Scene Tracker | Clean interface |

### Files to Create

```
xearthlayer/src/
├── aircraft_position/          # New APT module
│   ├── mod.rs                  # Module exports
│   ├── provider.rs             # AircraftPositionProvider trait + impl
│   ├── web_api/                # WebApiAdapter (REST lookup, then WebSocket)
│   ├── state.rs                # AircraftState, TelemetryStatus, PositionSource, PositionAccuracy
│   ├── model.rs                # PositionModel (selection logic)
│   ├── inference.rs            # InferenceAdapter (Scene Tracker -> position)
│   └── aggregator.rs           # StateAggregator (combines all sources)
│
├── scene_tracker/              # Scene Tracker module (Phase 1 - COMPLETE)
│   ├── mod.rs                  # Module exports
│   ├── tracker.rs              # SceneTracker trait + impl
│   ├── model.rs                # DdsTileCoord, GeoRegion, SceneLoadingState
│   ├── burst.rs                # Burst detection logic
│   └── coords.rs               # Coordinate conversion (DDS -> geographic)
│
├── prefetch/                   # Refactored prefetch module
│   ├── ...                     # Existing prefetch code
│   ├── status.rs               # PrefetchStatus (stats only, no aircraft)
│   └── apt_observer.rs         # APT observer integration
```

### Files to Modify

| File | Changes |
|------|---------|
| `fuse/fuse3/ortho_union_fs.rs` | Send `DdsTileCoord` events to Scene Tracker |
| `fuse/fuse3/shared.rs` | Parse DDS filename to `DdsTileCoord` |
| `prefetch/tile_based/prefetcher.rs` | Remove aircraft state, observe APT, query Scene Tracker |
| `prefetch/state.rs` | Remove aircraft state, keep prefetch stats only |
| `prefetch/prewarm.rs` | Send prewarm position to APT via channel |
| `ui/dashboard/` | Read from APT for position, Prefetch for stats |
| `commands/run.rs` | Wire new modules, update startup sequence |

### Types to Remove/Replace

| Current Type | Replacement | Reason |
|--------------|-------------|--------|
| `DsfTileCoord` | `GeoRegion` | DSF tiles are derived, not empirical data |
| `GpsStatus` (in prefetch) | `TelemetryStatus` + `PositionSource` | Separate concerns |
| `SharedPrefetchStatus.aircraft` | `AircraftPositionProvider` | Different module |

---

## Implementation Phases

> Historical: the plan as written. Phase 2 (APT) and the dashboard shipped in v0.3.0 and the Web API source in v0.4.0; the Scene Tracker and inference were removed in #204.

### Phase 1: Scene Tracker Module [COMPLETE]
**Goal**: Extract X-Plane request tracking into standalone module

1. Create `scene_tracker/` module structure
2. Create `SceneTracker` trait and implementation
3. Wire FUSE -> Scene Tracker unbounded channel
4. Tests for loaded regions

### Phase 2: Aircraft Position & Telemetry Module
**Goal**: Create unified position provider with Position Model

1. Create `aircraft_position/` module structure
2. Replace `TelemetryListener` with `WebApiAdapter`
3. Create `AircraftPositionProvider` trait
4. Implement Position Model (accuracy-based selection)
5. Implement InferenceAdapter (burst subscription + 30s fallback)
6. Add prewarm channel integration
7. Add broadcast channel for updates (1Hz)
8. Wire Scene Tracker as inference source
9. Tests for source selection and model behavior

### Phase 3: Dashboard Integration
**Goal**: Display position from APT module

1. Update dashboard to use APT provider
2. Remove dependency on `SharedPrefetchStatus` for position
3. GPS status shows actual APT status
4. Position display works regardless of prefetch state
5. Verify position updates when telemetry received

### Phase 4: Prefetch System Refactor
**Goal**: Prefetch becomes observer of APT

1. Remove aircraft state handling from prefetcher
2. Add APT observer for position/heading
3. Query Scene Tracker for loaded tiles
4. Update `PrefetchStatus` to exclude aircraft state
5. Clean separation of concerns complete

### Phase 5: Cleanup & Documentation
**Goal**: Remove dead code, update docs

1. Remove old `SharedPrefetchStatus` aircraft fields
2. Remove duplicate state handling
3. Update CLAUDE.md with new architecture
4. Update user documentation if needed

---

## Testing Strategy

### Unit Tests

- **APT**: Position Model selection (accuracy + staleness), broadcast behavior
- **Scene Tracker**: Burst detection, tile tracking, loaded bounds
- **Prefetch**: Observer integration, backpressure with new APIs

### Integration Tests

- **FUSE -> Scene Tracker -> APT**: Position inference flow
- **Web API -> APT -> Dashboard**: Connection status display
- **Prewarm -> APT**: Seed position flow
- **APT -> Prefetch**: Observer notification

### Manual Testing

- Start without X-Plane running, verify "Inferred" status and position
- Start X-Plane, verify "Connected" status and precise position via Web API
- Use `--airport` flag, verify prewarm seeds position
- Disable prefetch, verify position still displays
- Heavy scene loading, verify burst detection
- Verify Web API auto-reconnects when X-Plane restarts

---

## Design Decisions

This section documents key design decisions made during implementation.

### D1: Numeric Accuracy Score vs Enum

**Decision**: Use numeric `PositionAccuracy(f32)` in meters instead of enum.

**Rationale**: Numeric scores are extensible - future sources (SimConnect, external GPS) can report their precision without modifying an enum. The model's selection logic remains unchanged.

### D2: Position Model vs Simple Source Switching

**Decision**: Maintain a persistent Position Model that sources refine, rather than switching between sources.

**Rationale**: Mirrors real aircraft navigation (IRS + GPS). Solves cold start (prewarm seeds), handles telemetry dropout gracefully, and allows natural accuracy-based priority.

### D3: Scene Tracker -> APT via Burst Subscription

**Decision**: APT's InferenceAdapter subscribes to `subscribe_bursts()` plus 30s fallback timer, not a continuous `watch` channel.

**Rationale**: Event-driven approach is cleaner - burst completion is a clear semantic trigger ("X-Plane just finished loading a region"). Avoids polling overhead and aligns with X-Plane's loading behavior.

### D4: Prewarm as Position Source

**Decision**: Prewarm (airport ICAO) is a third position source with ~100m accuracy but rapid confidence decay.

**Rationale**: Solves cold start problem. When user runs `--airport LFBO`, we know the likely starting position. This seeds the model before telemetry or scene inference is available.

### D5: Confidence via Timestamp (Caller Responsibility)

**Decision**: Position includes timestamp; callers decide if data is stale. No scalar "confidence" field.

**Rationale**: Different consumers have different staleness tolerances. Prefetch may accept 30s-old positions; dashboard may want fresher data. Timestamp provides the raw data for callers to decide.

### D6: 1Hz Broadcast Rate Limit

**Decision**: APT broadcasts position updates at maximum 1Hz.

**Rationale**: No current use case requires higher precision. 1Hz is sufficient for prefetch prediction and dashboard display while minimizing broadcast overhead.

### D7: Module Name `aircraft_position`

**Decision**: Use `aircraft_position` (Rust-friendly snake_case) instead of `aircraft` or `apt`.

**Rationale**: Clear, descriptive, follows Rust naming conventions.

---

## Appendix: Channel Types

| Connection | Channel Type | Rationale |
|------------|--------------|-----------|
| FUSE -> Scene Tracker | `mpsc::unbounded` | Critical events, must not drop |
| Scene Tracker -> APT | `broadcast` (burst events) | APT subscribes to burst completion |
| Web API -> APT | `mpsc` | Single receiver (aggregator) |
| Prewarm -> APT | `mpsc` | Single receiver (aggregator), one-time send |
| APT -> Consumers | `broadcast` | Multiple subscribers, ok to lag |
| APT query | Direct method call | Synchronous current-state queries |
