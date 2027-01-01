# Architecture

This is the map of XEarthLayer: what each part does, where its code lives, and
which document holds its design. Start here, then read the design document for
the part you are changing.

## What XEarthLayer is

XEarthLayer streams satellite imagery to X-Plane 12 on demand. It mounts a FUSE
filesystem over the scenery packages' ortho folders: real files pass through,
and the DDS textures X-Plane asks for are generated when it asks. Generating a
texture means downloading its imagery in 256 chunks from a provider (Bing, Google,
Apple and others), assembling them and encoding the result as a BC1 DDS with its
mipmaps, on the CPU or a GPU. Tiles are cached in memory and on disk, and a
prefetcher prepares the tiles ahead of the aircraft, so X-Plane rarely waits.

Regional scenery packages (the mesh, built with Ortho4XP) are installed by the
package manager; the imagery itself is never in the packages.

## Crates

| Crate | What it is |
|---|---|
| `xearthlayer` | The library: the service and everything it runs. |
| `xearthlayer-cli` | The `xearthlayer` binary: commands, the dashboard, the package manager TUI, the setup wizard and the preflight checks. |
| `xearthlayer-package` | The scenery package format: metadata, library index, naming, spec version. Shared by the runtime and the publisher. |
| `xearthlayer-publisher` | Publishing: building packages from Ortho4XP output, archives, library generations, coverage. |
| `xearthlayer-publish` | The `xearthlayer-publish` binary over the publisher. |

The runtime does not link the publisher
([Publisher Separation](publisher-separation-design.md)).

## Components

**FUSE layer** (`fuse/fuse3/`). One union mount over every ortho source, patches
first, then regional packages (`Fuse3OrthoUnionFS`). Real files pass through;
DDS names, `{row}_{col}_{map type}{zoom}.dds` (`BI18`, `GO218`, `ZL16`), are
generated through the demand lane when no source holds them, and `_LIT.dds`
names go to night lighting. Every operation runs on the Tokio
runtime. See [FUSE Filesystem](fuse-filesystem.md) and
[Consolidated Mounting](consolidated-mounting-design.md).

**Job executor** (`executor/`, `jobs/`, `tasks/`). Work is jobs made of tasks;
each task declares the resource it needs (network, CPU, disk I/O) and the
executor takes a permit from that pool before running it. There are two
executors, one per lane: demand (tiles X-Plane is waiting for) and prefetch.
They share the caches and the GPU workers and nothing else. See
[Job Executor Design](job-executor-design.md).

**Tile generation** (`jobs/dds_generate.rs`, `tasks/`). A tile is one
`DdsGenerateJob`: download its 256 chunks (`DownloadChunksTask`), then build and
cache the DDS (`BuildAndCacheDdsTask`). Prefetch jobs first check whether the
tile was cached meanwhile (`CachedTileProbeTask`). See
[Chunk-Row Build](chunk-row-build-design.md).

**Chunk downloads and providers** (`tasks/download_chunks.rs`, `provider/`).
Parallel chunk downloads with retries, HTTP/2 where the provider offers it, a
bound on connects, and hedged requests for demand tiles. See
[Imagery Downloads](imagery-download-design.md).

**DDS encoding** (`dds/`). BC1 with a full mipmap chain, on ISPC (the default),
the pure-Rust software compressor, or GPUs through wgpu. Under `auto` the
compute scheduler routes each tile to the device expected to finish it first.
See [DDS Implementation](dds-implementation.md),
[GPU Encoding](gpu-encoding-design.md) and
[Compute Scheduling](compute-scheduling-design.md).

**Cache** (`cache/`, `service/cache_layer.rs`). Memory, then DDS disk, then chunk
disk, then the network; a separate lit tier when night lighting is on. See
[Cache Design](cache-design.md) and [Cache Integrity](cache-integrity-design.md);
[Cache Service](cache-service-design.md) is the proposal it was built from.

**Runtime orchestrator** (`runtime/`, `service/`). `XEarthLayerService::start`
builds the caches, the encoders, the two executor lanes and the mount;
`XEarthLayerRuntime` owns the lanes and hands each to its consumers (FUSE gets
the demand client, prefetch and prewarm get the prefetch lane). See
[Job Executor Design](job-executor-design.md) for the lanes;
[Service and UI Decoupling](service-ui-decoupling-design.md) proposes running
the service as a daemon of its own (0.6.0).

**Prefetch** (`prefetch/`). Prepares tiles ahead of the aircraft: a
heading-biased box that grows with speed (the full box, unbiased, on the
ground), flight phases (ground, transition, cruise), a takeoff ramp, and a
governor that slows prefetch when X-Plane's frame rate drops. Prewarm
(`run --airport`) prepares the area around an airport before the flight. See [Adaptive Prefetch](adaptive-prefetch-design.md) and
[Cache Load Transition Ramp](cache-load-transition-ramp-design.md);
[Prefetch V4](prefetch-v4-streaming-design.md) is its proposed successor.

**Aircraft position and telemetry** (`aircraft_position/`). Position and sim
state (paused, on the ground, loading scenery, replay) from X-Plane's Web API,
with the `--airport` reference as the other source; the more accurate fresh
reading wins. See
[Aircraft Telemetry](aircraft-telemetry-architecture.md).

**Ortho union index** (`ortho_union/`). The merged index of every ortho source,
built in parallel and cached on disk, that the mount and prefetch resolve files
through. See [Index Building Optimization](index-building-optimization.md).

**GeoIndex** (`geo_index/`). A region-keyed store of typed layers: which 1°
regions patches own, and each region's prefetch state. See
[GeoIndex Design](geo-index-design.md).

**Night lighting** (`night/`). Lit textures generated from the packages' night
recipes and the user's Laminar lit art, with lamps along the roads of the DSFs
X-Plane loads. See [Night Lighting](night-lighting-design.md).

**Configuration** (`config/`). The INI file, its keys and their validation, and
upgrades of older files. See [Configuration Design](configuration-design.md) and
the user reference, [Configuration](../configuration.md).

**Paths** (`paths/`). Where every file lives, per platform. See
[Path resolution](#path-resolution) below and
[Directory Layout](../directory-layout.md).

**Preflight checks** (`preflight/`, `xearthlayer-cli/src/preflight/`). Startup
prerequisites, run before any command. See [Preflight Design](preflight-design.md).

**Package install queue and manager** (`manager/`, `xearthlayer-cli/src/ui/packages/`).
Downloading, installing, updating and removing packages, and the TUI over it.
See [Package Manager Design](package-manager-design.md).

**Package publisher** (`xearthlayer-publisher/`). See
[Package Publisher Design](package-publisher-design.md).

**Update checker** (`update/`). Checks the published `version.json` at most once
a day (a cached answer in the state directory), off the startup path: the
dashboard runs it on Tokio's blocking pool, the run without a terminal on a
thread of its own. The dashboard shows a footer when a newer release exists.
Off with `general.update_check = false`.

## Module dependencies

```
xearthlayer-cli
    └─→ service (XEarthLayerService::start)
            ├─→ service/cache_layer (CacheLayer)
            │       ├─→ cache/service (CacheService)
            │       └─→ cache/providers (memory, disk; GC jobs on the prefetch lane)
            ├─→ runtime (XEarthLayerRuntime)
            │       └─→ executor (two ExecutorDaemons: demand and prefetch)
            │               └─→ jobs (DdsGenerateJob)
            │                       └─→ tasks (download chunks, build and cache the DDS)
            ├─→ fuse/fuse3 (the union mount)
            │       ├─→ the demand lane's DdsClient, for tiles
            │       └─→ geo_index, for patch regions
            ├─→ prefetch (AdaptivePrefetchCoordinator)
            │       └─→ the prefetch lane and geo_index
            ├─→ geo_index
            ├─→ provider
            └─→ dds (DdsEncoder, used through the executor's encode port)
```

## Coordinate system

Tiles are addressed in Web Mercator (slippy map) coordinates: row, column and
zoom. A tile is 16 × 16 chunks of 256 × 256 pixels, 4096 × 4096 in all, and its
chunks are four zoom levels deeper (`CHUNKS_PER_TILE_SIDE`, `CHUNK_ZOOM_OFFSET`
in `coord/types.rs`; `TileCoord::chunk_origin()`). See
[Coordinate System](coordinate-system.md).

## Threading model

- The main thread runs the CLI. Signals are received on a thread of their own,
  `xel-signals`, which raises the shutdown flag `run` polls.
- One multi-threaded Tokio runtime runs all I/O: FUSE (fuse3 is async),
  HTTP downloads, and the executors.
- CPU-bound work (assembly and encoding) runs on Tokio's blocking pool, which is
  capped at `LaneSizing::blocking_threads_required()`: both lanes' CPU and disk
  I/O pools plus `BLOCKING_POOL_HEADROOM`, built by
  `runtime::build_service_runtime()`, never Tokio's default of 512 (#227).
- Each GPU XEarthLayer encodes on has its own worker thread, `xel-gpu-encoder`,
  and a watch thread, `xel-gpu-watch`. Under `texture.compressor = auto` with a
  GPU, a CPU trial runs once on `xel-cpu-trial`.
- Disk cache GC: one `GcSchedulerDaemon` task per disk tier submits `CacheGcJob`s
  to the prefetch lane, so GC pauses with prefetch.
- The package install queue has its own threads (`xel-queue-download`,
  `xel-queue-install`).

## Concurrency limits

Every task holds a permit from its lane's pool while it runs (`ResourcePool`,
`executor/resource_pool.rs`), so no stage can exhaust a resource the next one
needs. Pool sizes come from the logical core count, not from settings. The
demand lane's pools:

| Pool | Size |
|---|---|
| Network (download tasks) | `clamp(ceil(cpu × 1.5), 8, 64)` |
| CPU (assembly and encoding) | `max(ceil(cores × 1.25), cores + 2)` |
| Disk I/O | 64 (`DEFAULT_DISK_IO_CAPACITY`) |
| HTTP requests in flight | 1024 at `network.connections = max` |

The prefetch lane has its own pools, each `ceil(demand × prefetch.capacity_share)`
(default 0.35), and its own HTTP permits, not scaled by the share
(`executor/lane_sizing.rs`). `network.connections` (`max`, `high`, `medium`,
`low`: 100, 75, 50 and 25%) scales every network limit of both lanes and of
package downloads; the default is `high`. A demand tile's build may borrow up to
four idle CPU permits for helper threads (#450).

## Process memory management (#227)

Two allocator settings bound memory on long flights. Both are applied in
`configure_allocator()`, the first statement of `main`, only on `linux-gnu`, and
both defer to the user's own `MALLOC_*` variable or `GLIBC_TUNABLES` entry:

- `mallopt(M_MMAP_THRESHOLD, 1 MiB)`: glibc's adaptive threshold otherwise rises
  past the 10.66 MiB tile after one allocation and free, after which tiles come
  from arenas and are never returned on free. Pinning it cut committed memory by
  37% at matched work. Override with `MALLOC_MMAP_THRESHOLD_`.
- `mallopt(M_ARENA_MAX, 4)`: glibc's default of 8 per core let every burst
  recruit fresh arenas, each keeping its own high-water mark for the life of the
  process. Capped, the arena settled at 3,916 MB within six minutes of the
  reference leg, against 6,091 MB still climbing at hour 10.75 uncapped.
  Override with `MALLOC_ARENA_MAX`.

The third bound is the blocking-pool cap above: at Tokio's default of 512 the
pool reached 581 threads, and each excursion raised glibc's arena high-water
mark by about 420 MB. The two `mallopt` calls are made in code rather than by
environment variable, and each is skipped when the user set its own (`mallopt`
would silently override it). macOS uses libmalloc and has neither setting nor
the allocator telemetry.

DDS payloads are `bytes::Bytes` from end to end (#237): a FUSE read wants about
4% of a tile, so reads slice the payload rather than copy it.

See [Memory Telemetry](memory-telemetry.md) for diagnosing memory in the field.

## Process environment

Before any thread exists, `main` also changes two things about its own
environment (`system/gpu/environment.rs`):

- `system::disown_display()` removes `DISPLAY` and `WAYLAND_DISPLAY` (#358). The
  process never talks to a display server, but Mesa's device-select layer and
  the NVIDIA driver open the display inside `vkCreateInstance` whatever wgpu
  asks for, and libxcb wrote the server's refusal to fd 2, onto the dashboard.
  XEarthLayer selects its own adapter, so the display's answer was never used.
- `system::exclude_implicit_vulkan_layers()` sets
  `VK_LOADER_LAYERS_DISABLE=~implicit~` unless the user set it (#397). Implicit
  layers are game overlays, capture tools and device-ordering layers; MangoHud,
  enabled system-wide with `MANGOHUD=1`, aborted the process with a double free
  in its own thread. Test binaries never run `main`, so `.cargo/config.toml`
  sets the same variable for every process Cargo runs.

Functions that change the process environment are tested in a process of their
own (see [Design Principles](design-principles.md), "Testing Strategy").

## Path resolution

Every path comes from `xearthlayer::paths`: one resolver, four roles (config,
cache, data, state) and three layouts (`XdgDirectories`, `AppleDirectories`,
`LegacyDirectories`) behind the `BaseDirectories` trait, plus a test double.
macOS collapses config and data into one directory and has no state directory
of its own (logs go to `~/Library/Logs/XEarthLayer`), so the platforms differ in
shape, not only in values. The platform is chosen with `cfg!` in `active()`, not
`#[cfg]`, so every layout is compiled and tested everywhere.

Code uses the role accessors (`config_file()`, `packages_dir()`, `log_file()`,
...) and never builds a path from `home_dir()`. The pre-0.5.0 directory,
`~/.xearthlayer`, is named only where the layout migration and the preflight
checks detect an old install. `LAYOUT_VERSION` (1) and
`general.layout_version` record which layout a configuration conforms to; 0
means pre-0.5.0, and `ConfigFile::default()` uses 0 on purpose because the
parser overlays a file onto the defaults. See
[Directory Layout](../directory-layout.md) and
[Preflight Design](preflight-design.md).

## Key files

### Entry points and service

| File | Purpose |
|---|---|
| `xearthlayer-cli/src/main.rs` | CLI entry point |
| `xearthlayer-cli/src/commands/config.rs` | Config CLI commands |
| `xearthlayer/src/service/facade.rs` | Main service API, wires up runtime |
| `xearthlayer/src/service/builder.rs` | `create_encoder`: `EncoderComponents`, `EncoderBackend` and `GpuWorker` (#447, #475) |
| `xearthlayer-cli/src/commands/config_gpu.rs` | `xearthlayer config gpu` (#487) |
| `xearthlayer-cli/src/commands/gpu_choice.rs` | The GPU question the wizard and `config gpu` share (#487) |
| `xearthlayer/src/update/mod.rs` | Version update checking (VersionManifest, UpdateInfo) |
| `xearthlayer/src/update/checker.rs` | UpdateChecker trait and RemoteUpdateChecker |
| `xearthlayer-cli/src/commands/packages/actions.rs` | The `actions` module shared by the package commands and the TUI (install planning, `run` refusals, overlay rebuild) |
| `xearthlayer-cli/src/logging_init.rs` | `LogTarget`: which log a command writes (`run` the flight log, `packages` its own, the rest none) |
| `xearthlayer-cli/src/signals.rs` | SIGINT/SIGTERM/SIGHUP for the package queue and for `run`'s shutdown flag |
| `xearthlayer/src/system/process.rs` | `running_instance`, `recorded_pid`: the instance lock reading |
| `xearthlayer/src/service/cache_layer.rs` | CacheLayer - cache lifecycle (memory + DDS disk + chunk disk, plus lit disk with night lighting on) |

### Runtime, executor and lanes

| File | Purpose |
|---|---|
| `xearthlayer/src/runtime/orchestrator.rs` | XEarthLayerRuntime - daemon orchestrator |
| `xearthlayer/src/runtime/request.rs` | JobRequest, DdsResponse, RequestOrigin types |
| `xearthlayer/src/runtime/lane.rs` | PrefetchLane trait, LocalPrefetchLane, LaneReceipt |
| `xearthlayer/src/executor/demand.rs` | DemandTracker and DemandGuard (demand jobs in flight, pause state) |
| `xearthlayer/src/executor/lane_sizing.rs` | LaneSizing - prefetch lane pools from `prefetch.capacity_share`, blocking-pool cap |
| `xearthlayer/src/metrics/latency.rs` | LatencyWindow - per-sample FUSE latency median, p95, max; LatencyHistogram - fixed-memory, mergeable |
| `xearthlayer/src/metrics/recent.rs` | RecentDemandRing and RecentFuseDemand - FUSE demand over the last five samples for the dashboard's latency line (#481) |
| `xearthlayer/src/executor/daemon.rs` | ExecutorDaemon - background job processor |
| `xearthlayer/src/executor/client.rs` | DdsClient trait and ChannelDdsClient |
| `xearthlayer/src/executor/job.rs` | Job trait and JobId, JobResult types |
| `xearthlayer/src/executor/dispatch.rs` | `next_dispatch` (the next task with its permit, counted as dispatched), `Dispatched::run`, `run_task` |
| `xearthlayer/src/executor/harness_tests.rs` | The step harness: the executor's rules tested a turn at a time on a test clock, nothing running alongside; its tail is `end_turn`, the one statement of the run loop's tail order, which `run` calls too |
| `xearthlayer/src/executor/task.rs` | Task trait and TaskContext, TaskOutput |
| `xearthlayer/src/jobs/dds_generate.rs` | DdsGenerateJob - tile generation job |
| `xearthlayer/src/jobs/factory.rs` | DdsJobFactory trait for job creation |
| `xearthlayer/src/executor/adapters/dds_encoder.rs` | The executor's encode port, `TextureEncoderAsync`, implemented on DdsEncoder (#446) |
| `xearthlayer/src/executor/admission_rate.rs` | Token bucket and `AdmissionControl`: the prefetch lane's admission rate (#475) |

### Tiles and chunks

| File | Purpose |
|---|---|
| `xearthlayer/src/tasks/cached_tile_probe.rs` | CachedTileProbeTask - prefetch-lane admission cache re-check |
| `xearthlayer/src/tasks/tile_chunks.rs` | `TileChunks`: the build task's chunks as chunk rows, rejects row-major |
| `xearthlayer/src/tasks/chunk_image.rs` | What a usable chunk is: `check_header` (download path), `decode` (the reference) and `decode_into` (assembly: zune-jpeg fast path for YCbCr and grayscale JPEGs, `decode` otherwise), 256×256, JPEG or PNG |
| `xearthlayer/src/tasks/` | Task implementations (CachedTileProbe, DownloadChunks, BuildAndCacheDds, CacheGcBatch) |
| `xearthlayer/src/provider/factory.rs` | Provider factories (sync + async) |

### DDS encoding and compute

| File | Purpose |
|---|---|
| `xearthlayer/src/dds/chunk_row.rs` | The chunk-row build: `ChunkRowSource`, `assemble_canvas`, `ChunkRowBuild` (owner), `ChunkRowHelper` (#449, #450); `CanvasAssembly`, the GPU route's canvas (#475) |
| `xearthlayer/src/dds/layout.rs` | DDS file geometry: every size in a DDS file (#391) |
| `xearthlayer/src/dds/encoder.rs` | DdsEncoder: the CPU compressor, the compute units and lane (`with_scheduler`, #475), `encode`, `chunk_row_build`, `encode_on_gpu`, `expected_size` (#445) |
| `xearthlayer/src/dds/compute/` | Compute scheduling: Scheduler and what it holds of each GPU (`ScheduledGpu`), routing, running estimates, unit load and reservations, the prefetch assembly bound, snapshot (#475); names no channel type, and holds no registry |
| `xearthlayer/src/dds/units.rs` | `ComputeUnits`, the registry of the session's units: the GPU units, the scheduler made over them, the pane names, a ticket's channel, the snapshot (#475) |
| `xearthlayer/src/dds/lane.rs` | `GpuLane`, the tile's executor lane, below compute and the GPU unit's modules (#421) |
| `xearthlayer/src/dds/gpu_channel.rs` | The GPU channel and `send_tile`, `TileEnd`, `GpuUnit` and `start_gpu_unit`, the worker loop, `WgpuTileProcessor`, the start trial (#419 to #425, #475) |
| `xearthlayer/src/dds/calibration.rs` | The compute library: synthetic tile, start trial figures (#477) |
| `xearthlayer/src/dds/gpu_upload.rs` | Upload slots: level 0 written by the caller, prefetch written ahead and lent to demand (#486) |
| `xearthlayer-cli/src/ui/widgets/compute.rs` | The dashboard's Processors pane (#475) |

### FUSE

| File | Purpose |
|---|---|
| `xearthlayer/src/fuse/placeholder.rs` | Magenta placeholder (one BC1 block repeated) and the DDS read gate |
| `xearthlayer/src/fuse/fuse3/` | Fuse3 async multi-threaded filesystem |
| `xearthlayer/src/fuse/fuse3/shared.rs` | Shared FUSE traits (FileAttrBuilder, DdsRequestor) |
| `xearthlayer/src/fuse/fuse3/ortho_union_fs.rs` | Consolidated ortho FUSE mount |

### Cache

| File | Purpose |
|---|---|
| `xearthlayer/src/cache/providers/disk.rs` | DiskCacheProvider: one disk tier (GC runs outside it, through `CacheGcJob`) |
| `xearthlayer/src/cache/adapters/` | Bridge adapters from the cache providers to the executor's cache ports |
| `xearthlayer/src/cache/integrity/` | Canonical cache integrity model (`length_ceiling`, `write_atomic`, `discard`, `CacheEntryValidator`) |

### Prefetch

| File | Purpose |
|---|---|
| `xearthlayer/src/prefetch/state.rs` | PrefetchState and resolve_state - dashboard state by precedence |
| `xearthlayer/src/prefetch/governor/` | Prefetch governors: the interface, `FrameRateGovernor`, the driver (#475) |
| `xearthlayer-cli/src/preflight/governor.rs` | The `prefetch-governor` check (#475) |
| `xearthlayer/src/prefetch/strategy.rs` | Prefetcher trait (strategy pattern) |
| `xearthlayer/src/prefetch/adaptive/coordinator/core.rs` | AdaptivePrefetchCoordinator (sliding box prefetch) |
| `xearthlayer/src/prefetch/adaptive/prefetch_box.rs` | PrefetchBox (heading-biased sliding prefetch region) |
| `xearthlayer/src/prefetch/adaptive/scenery_window.rs` | SceneryWindow (window config and dimensions; nothing outside its tests constructs it) |
| `xearthlayer/src/prefetch/adaptive/boundary_strategy.rs` | BoundaryStrategy (region lifecycle management) |

### Aircraft position

| File | Purpose |
|---|---|
| `xearthlayer/src/aircraft_position/web_api/adapter.rs` | WebApiAdapter - X-Plane Web API position source |
| `xearthlayer/src/aircraft_position/web_api/client.rs` | Web API HTTP/WebSocket client |
| `xearthlayer/src/aircraft_position/web_api/datarefs.rs` | X-Plane dataref definitions |
| `xearthlayer/src/aircraft_position/web_api/sim_state.rs` | SimState - sim state detection (paused, loading, etc.) |
| `xearthlayer/src/aircraft_position/web_api/config.rs` | Web API connection configuration |

### Ortho union index and GeoIndex

| File | Purpose |
|---|---|
| `xearthlayer/src/geo_index/` | GeoIndex geospatial reference database |
| `xearthlayer/src/ortho_union/` | Ortho union index module |
| `xearthlayer/src/ortho_union/index.rs` | OrthoUnionIndex implementation |
| `xearthlayer/src/ortho_union/builder.rs` | OrthoUnionIndexBuilder (with progress + caching) |

### Night lighting

| File | Purpose |
|---|---|
| `xearthlayer/src/night/recipe.rs` | OXO `.oxn` recipe reader and validation |
| `xearthlayer/src/night/store.rs` | RecipeStore - finds and caches recipes per ortho source |
| `xearthlayer/src/night/service.rs` | LitTextureSource trait, BlackLitSource and NightLitSource |
| `xearthlayer/src/night/layout.rs` | Lit DDS layout, `minimal_black_dds()` |
| `xearthlayer/src/night/laminar/` | Laminar lit art reader (`art.rs`, `library.rs`, `ter.rs`) |
| `xearthlayer/src/night/prefs.rs` | StartupTextureSetting - texture setting read once from `X-Plane.prf` |
| `xearthlayer/src/night/footprint.rs` | Footprint geometry (`RecipeField::has_light` decides full-size vs minimal) |
| `xearthlayer/src/night/generator/cpu.rs` | CpuLitGenerator: per-texel lit generation from ground position |
| `xearthlayer/src/night/generator/bc1_repair.rs` | BC1 endpoint repair of blocks whose decode tints dim lit texels green or purple |
| `xearthlayer/src/night/generator/tiling.rs` | Hex stochastic tiling of the Laminar pattern in Web Mercator metres |
| `xearthlayer/src/night/generator/led.rs` | LED lighting model: regions, patches, colour temperature, recolour |
| `xearthlayer/src/night/roads/` | Road lights: pack index, streaming DSF reader (`dsf/`), merge, glow raster (`field.rs`), `RoadService` |
| `xearthlayer/src/night/roads/service/` | RoadService - per-tile builds from overlays only, permits, tile and disk caches, waits, DSF identities (`real.rs`: real-install measurements, external tests) |
| `xearthlayer/src/night/roads/dsf/` | Forward-only DSF reader (raw or 7z) for road networks, with absolute caps |

### Configuration, paths and preflight

| File | Purpose |
|---|---|
| `xearthlayer/src/paths/` | Path resolution: BaseDirectories, platform layouts, role accessors |
| `xearthlayer-cli/src/preflight/migrate.rs` | Layout migration check |
| `xearthlayer-cli/src/preflight/proposal.rs` | Migration decision table and guidance (pure) |
| `xearthlayer/src/preflight/` | Preflight framework: trait, Runner, BootstrapContext |
| `xearthlayer/src/xworld_pro/` | SimHeaven X-World Pro detection, continent coverage, order rule, setup findings |
| `xearthlayer-cli/src/preflight/xworld.rs` | The three `xworld-pro-*` checks and `ConfirmOrder` |
| `xearthlayer-cli/src/preflight/` | The concrete startup checks and the registry |
| `xearthlayer/src/config/file.rs` | Configuration loading |
| `xearthlayer/src/config/keys.rs` | ConfigKey enum with validation (Specification Pattern) |

### Packages and publishing

| File | Purpose |
|---|---|
| `xearthlayer-publish/src/` | Publisher CLI binary (Command Pattern) |
| `xearthlayer/src/manager/queue/` | InstallQueue, DiskLedger, Stages, lock and sweep |
| `xearthlayer-cli/src/ui/packages/` | Package manager TUI: `app.rs` (pure `AppState::update`), `effects.rs` (effects, worker, `ChannelObserver`), `runner.rs` (loop, signals), `view.rs` and `widgets/` |
| `xearthlayer-package/src/` | Scenery package format: metadata, library index, naming, spec version gate (shared by runtime and publisher) |
| `xearthlayer-publisher/src/` | Package publisher library |
| `xearthlayer-publisher/src/dedupe/` | Zoom level overlap detection and gap analysis |

## Key crates

The crates whose role is not obvious from their name, and the rules that come
with them. The reasons for each pin are in the `Cargo.toml` comment beside it.

- `fuse3`: async FUSE on Tokio. Pinned to the `samsoir/fuse3` fork (`master`) for the macOS changes; the reasons and revert condition are in `xearthlayer/Cargo.toml`.
- `reqwest` (rustls, blocking, `http2`, `gzip`; declared once in the workspace): imagery goes through `MultiplexedClient`, which accepts gzip. Package parts use one shared blocking client with gzip off, so a part's SHA-256 is of the published bytes.
- `image`: JPEG and PNG decoding only (`default-features = false`, #443). A chunk body reaches whichever decoder its first bytes name, so every format built in is reachable from the network. Declared by `xearthlayer` alone.
- `zune-jpeg` and `zune-core`: the JPEG decoder `image` uses, called directly for chunk assembly (#390). Kept at the versions `image` resolves, and bumped with it.
- `clap`: command-line arguments.
- `rust-ini` (imported as `ini`): `config.ini`.
- `tracing`, `tracing-subscriber`, `tracing-appender`: logging. `tracing-chrome`: Chrome Trace profiling behind the `profiling` feature.
- `tokio`: the async runtime.
- `rlimit`: raises the soft file-descriptor limit to the hard limit for `run`, in a preflight check.
- `wgpu`: GPU compute for the mip pass and BC1 encoding. `block_compression`: the default GPU BC1 kernel (`Bc1Kernel::BlockCompression`, #484).
- `intel_tex_2`: the ISPC BC1 encoder, pinned to the `samsoir/intel-tex-rs-2` fork (reason in `xearthlayer/Cargo.toml`).
- `indicatif`: progress bars.
- `crossterm` and `ratatui`: the dashboard and the package manager; crossterm is built with `use-dev-tty` (#314).
- `sevenz-rust2`: 7z. The runtime only decodes (default features off), to read DSFs for road lights; the publisher writes DSFs with the `compress` feature.
- `tar` and `flate2`: in-process `tar.gz` (#274), declared once in `[workspace.dependencies]`. flate2 runs on the `zlib-rs` backend, which picks its SIMD at run time, so never set `target-cpu`.
