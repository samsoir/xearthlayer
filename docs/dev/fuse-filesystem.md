# FUSE Virtual Filesystem Architecture

This document describes XEarthLayer's FUSE virtual filesystem implementation for serving X-Plane scenery with on-demand orthophoto generation.

## Current Implementation Status

The following features are **implemented and working**:

| Feature | Status | Description |
|---------|--------|-------------|
| OrthoUnionFS | ✅ Complete | The one FUSE mount: every ortho source (patches + packages) as one union filesystem (`Fuse3OrthoUnionFS`; the earlier `Fuse3PassthroughFS` and `Fuse3UnionFS` were deleted in #233) |
| X-Plane Path Detection | ✅ Complete | Auto-detects X-Plane 12 install from reference file |
| On-demand DDS Generation | ✅ Complete | Downloads satellite imagery and encodes to BC1 DDS |
| Multi-provider Support | ✅ Complete | Bing Maps, Google GO2, Google Maps API, Apple Maps and others |
| Three-tier Caching | ✅ Complete | Memory, DDS disk, and chunk disk caches for generated textures |
| Async Pipeline | ✅ Complete | Request coalescing, parallel downloads, async encoding |
| Graceful Shutdown | ✅ Complete | Auto-unmount on SIGINT, SIGTERM and SIGHUP (#314) |
| Package Management | ✅ Complete | Install, update, remove regional packages |
| Consolidated Mounting | ✅ Complete | Single mount for all sources (v0.2.12+) |
| Tile Patches | ✅ Complete | Custom mesh/elevation from airport addons |
| Overlay Support | ✅ Complete | Consolidated overlay symlinks |
| Predictive Prefetch | ✅ Complete | Adaptive prefetch (sliding box, flight phases) with X-Plane telemetry |
| Scenery Index | ✅ Complete | Fast tile coordinate lookup across packages |

## Overview

XEarthLayer creates virtual filesystem mounts that appear as standard X-Plane scenery folders. The FUSE layer intercepts file requests and either:
1. **Passes through** real files from the scenery pack
2. **Generates on-demand** orthophoto DDS textures
3. **Returns not found** for unrecognized resources

This allows distributing compact scenery packs (DSF + terrain files) without the massive storage requirements of pre-rendered orthophotos.

## Consolidated Mounting (v0.2.12+)

Starting with v0.2.12 (v0.2.11 was never released), XEarthLayer uses **consolidated mounting** - a single FUSE mount that combines all ortho sources (patches + regional packages) into one unified view. The design record is [consolidated-mounting-design.md](consolidated-mounting-design.md).

### Benefits

| Before (≤0.2.10) | After (≥0.2.12) |
|------------------|-----------------|
| N mounts for N packages | Single `zzXEL_ortho` mount |
| Separate patches mount | Patches integrated into main mount |
| Per-region overlays | Single `yzXEL_overlay` folder |
| N FUSE sessions | Single shared FUSE session |
| N XEarthLayerService instances | Single shared service |

### Mount Points

| Mount | Type | Description | Priority |
|-------|------|-------------|----------|
| `yzXEL_overlay` | Symlinks | Consolidated overlay DSFs | Highest (loaded first) |
| `zzXEL_ortho` | FUSE | All ortho sources (patches + packages) | Lowest (loaded last) |

### Source Priority

Within the consolidated mount, file resolution follows the alphabetical order of each source's **sort key** (`OrthoSource::sort_key`). Sort keys are index keys, not folders:

```
Priority (highest to lowest), by sort key:
1. _patches/A_KDEN_Mesh     (patch: '_patches/' + folder name; '_' sorts first)
2. _patches/B_KLAX_Mesh
3. af-south                 (package: the region code, lower case)
4. eu-west
5. na-canada-west
```

Patches automatically have highest priority because their `_patches/` prefix sorts before region codes. In a 1° region a patch covers, the patch sources are also searched first for files that are resolved lazily (see [Request Routing](#request-routing)).

## Regional Scenery Packages

XEarthLayer distributes scenery in regional packages. A region can have an ortho package and an overlay package; each is installed on its own.

### Region Codes

Region codes are `<CONTINENT>-<TERRITORIES>`, the continent one of `AF`, `AN`, `AS`, `EU`, `NA`, `OC` and `SA` (`xearthlayer_package::continent_name`); legacy single-segment codes such as `eu` still map to their continent. See [Selecting Packages by Region Code](../package-management.md#selecting-packages-by-region-code) for how the commands match them.

### Package Structure

Each package is one flat folder under `packages.install_location`, named by `xearthlayer_package::package_mountpoint`: `zzXEL_<region>_ortho` or `yzXEL_<region>_overlay`, the region in lower case. Each follows the standard X-Plane scenery structure:

```
{install_location}/
├── zzXEL_na-canada-west_ortho/
│   ├── Earth nav data/
│   │   └── +40-130/
│   │       ├── +49-123.dsf
│   │       └── ...
│   └── terrain/
│       ├── 94800_47888_BI18.ter
│       └── ...
└── yzXEL_na-canada-west_overlay/
    └── Earth nav data/
        └── +40-130/
            ├── +49-123.dsf
            └── ...
```

**Included in ortho packages:**
- DSF files (mesh, airports, objects)
- Terrain files (.ter)
- Water masks and transitions (.png)
- Night lighting recipes (`night/<block>/<tile>.oxn`), which X-Plane never sees

**NOT included in ortho packages:**
- Orthophoto textures (.dds) - generated on-demand

**Included in overlay packages:**
- DSF files with road networks, railways, powerlines, forest placement

## Overlays

Overlays restore roads, railways, powerlines, and forests that are excluded from orthophoto tiles.

### Why Overlays Are Needed

Orthophoto imagery shows the ground as photographed from satellites, but X-Plane needs vector data for:
- **Roads** - For AI traffic and visual accuracy
- **Railways** - Track routing and visual rendering
- **Powerlines** - Visual scenery elements
- **Forests** - 3D tree placement and autogen

Without overlays, orthophoto scenery would show roads in the imagery but lack the 3D elements X-Plane expects.

### Consolidated Overlays

All overlay packages are combined into a single `yzXEL_overlay` folder (`manager/symlinks.rs` `create_consolidated_overlay_except`). It holds real 10° folders, each with one symlink per DSF into the overlay packages:

```
X-Plane 12/Custom Scenery/yzXEL_overlay/
└── Earth nav data/
    ├── +40-130/           <- real folder
    │   ├── +49-123.dsf    -> {install_location}/yzXEL_na-canada-west_overlay/Earth nav data/+40-130/+49-123.dsf
    │   └── ...
    ├── +40+000/
    │   ├── +48+002.dsf    -> {install_location}/yzXEL_eu-west_overlay/Earth nav data/+40+000/+48+002.dsf
    │   └── ...
    └── ...
```

The folder is deleted and built again at every start. Packages are taken in lower-case region order and the first to provide a DSF wins. Overlay packages for continents X-World Pro covers are left out (`packages.xworld_pro`, see [x-world-pro.md](../x-world-pro.md)), and with `packages.disable_overlays = true` the folder is removed instead of built.

The `yz` prefix ensures overlays load **before** the `zz` orthophoto mount (alphabetically), which is required for proper rendering - overlay elements draw on top of the orthophoto terrain.

## Tile Patches

Tile patches allow using custom mesh/elevation data from third-party airport addons. See [patches.md](../patches.md) for full documentation.

### How Patches Integrate

Patches are stored in `patches.directory` (default `paths::patches_dir()`, see [directory-layout.md](../directory-layout.md)) and automatically included in the consolidated mount with highest priority. The entries below are the sources' sort keys in the union index, not folders of the mount, which shows one merged scenery tree:

```
zzXEL_ortho (consolidated mount), sources by sort key
├── _patches/A_KLAX_Mesh     <- Highest priority
├── _patches/B_KDEN_Mesh
├── af-south                 <- Regional packages
├── eu-west
└── na-canada-west
```

## Request Routing

`Fuse3OrthoUnionFS::lookup` resolves a name in this order:

```
                 X-Plane lookup(name)
                          │
                          ▼
   In the union index (scanned at start)? ──Yes──► Passthrough (serve file)
                          │ No
                          ▼
   A directory of the union? ───────────────Yes──► Virtual directory
                          │ No
                          ▼
   In a source's terrain/ or textures/? ────Yes──► Passthrough (serve file)
   (lazy; in a patched region, patch
    sources first, then every source)
                          │ No
                          ▼
   Name ends in .dds? ───────────────────────No──► ENOENT
                          │ Yes
                          ▼
   A .png of the same name resolves? ───────Yes──► ENOENT (water mask, #68)
                          │ No
                          ▼
   Orthophoto DDS name pattern? ─────────────No──► ENOENT
                          │ Yes
                          ▼
   Virtual DDS inode: generated on demand
   via the async pipeline (_LIT names go to
   the lit texture source)
```

- **Lazy resolution.** `terrain/` and `textures/` can hold millions of files, so the index does not scan them at start (`OrthoUnionIndex::resolve_lazy`, `LAZY_DIRECTORIES`); a name there is looked up in each source's real folder, in priority order.
- **Patched regions.** When the GeoIndex holds `PatchCoverage` for the name's 1° region, `resolve_lazy_geo` tries the patch sources first (`resolve_lazy_filtered`) and then every source, so packages fill the gaps a patch leaves. A texture no source holds is generated, in a patched region as anywhere else (#51). See [scenery-patches.md](scenery-patches.md).
- **Water-mask guard (#68).** X-Plane asks for a `.ter`'s `BORDER_TEX` as `.dds` first, while the mask is a `.png` on disk. Generating a DDS there would give it imagery instead of the mask, so a `.dds` whose `.png` twin resolves answers ENOENT and X-Plane falls back to the `.png`.

### File Type Handling

| File Type | Pattern | Handling |
|-----------|---------|----------|
| DSF | `*.dsf` | Passthrough from source |
| Terrain | `*.ter` | Passthrough from source |
| Water masks | `textures/{row}_{col}_ZL{zoom}.png` | Passthrough from source |
| Other PNG | `*.png` | Passthrough if exists, else ENOENT |
| Orthophoto DDS | `{row}_{col}_{maptype}{zoom}.dds` | Passthrough if a source holds it; ENOENT if a `.png` of the same name exists (#68); else generate on-demand |
| Other DDS | `*.dds` | ENOENT (not an orthophoto) |
| Unknown | `*` | Passthrough if exists, else ENOENT |

### DDS Pattern Recognition

Orthophoto DDS files follow the Ortho4XP naming convention:

```
{row}_{col}_{maptype}{zoom}.dds
```

**Examples:**
- `100000_125184_BI18.dds` - Valid orthophoto, generate on-demand
- `airplane_texture.dds` - Not an orthophoto pattern, return ENOENT
- `normals_100000_125184.dds` - Not an orthophoto pattern, return ENOENT

The regex pattern for recognition:
```regex
(\d+)_(\d+)_([A-Za-z]+\d?)(\d{2})(_LIT)?\.dds$
```

### Lit Textures (Night Lighting)

Names ending `_LIT.dds` are lit textures for night lighting. They get their own inode (`LIT_INODE_FLAG`), never reach the DDS client, coalescer or caches, and are served by a `LitTextureSource`: `NightLitSource`, which generates them, when night lighting is on and the X-Plane installation is found, else the 152-byte black DDS (`manager/mounts.rs` `resolve_night_lit_source`). See [night-lighting-design.md](night-lighting-design.md).

## FUSE Operations

### Directory Operations

| Operation | Behavior |
|-----------|----------|
| `readdir` | Union of all sources, with priority ordering |
| `getattr` | Return attributes from winning source |
| `lookup` | Resolve via OrthoUnionIndex, pattern match for DDS |

### File Operations

| Operation | Behavior |
|-----------|----------|
| `open` | Virtual DDS inodes: `VIRTUAL_DDS_OPEN_FLAGS` (platform-dependent, see below) plus a file handle; Real passthrough files: default flags, no handle |
| `read` | For DDS: slice the handle's tile, producing it on first read; For others: seek and read the requested range |
| `release` | Drop the handle's tile |

### Open Flags for Virtual DDS Files

The ortho union filesystem sets `VIRTUAL_DDS_OPEN_FLAGS` (single source of truth in
`fuse/fuse3/ortho_union_fs.rs`) on virtual DDS inodes in `open()`. The value is
platform-dependent:

**Linux: `FOPEN_DIRECT_IO`** -- bypasses the kernel page cache for generated textures:

- **Exact read counters** -- every X-Plane DDS read goes through the FUSE handler, so the `FuseRead` metrics count every read
- **No stale data** -- page cache cannot serve outdated DDS data after provider changes or cache clears
- **Reduced kernel memory** -- no page cache duplication of data already in the moka memory cache
- Real passthrough files use default kernel caching (unchanged)

**macOS: `0` (page cache enabled)** -- direct I/O breaks X-Plane's `mmap`-based
texture loading under macFUSE (`EXC_BAD_ACCESS` in the sim's texture loader),
so generated textures use normal kernel caching. Consequences:

- **Read counters under-report** -- once the kernel caches a DDS file, repeat reads never reach FUSE, so the `FuseRead` metrics count each tile's *cold first read* only. Nothing functional depends on per-read visibility: the position-inference and scene-tracker consumers that once did were deleted in #204, having had no production caller on any platform. `ServiceOrchestrator::start` still builds a `FuseRequestAnalyzer` when prefetch is on, but it is dead: its callback is stored on `XEarthLayerService` and never handed to `Fuse3OrthoUnionFS`, so it receives no requests, and `fuse_analyzer()` has no caller
- **Prefetch is unaffected** in practice: the adaptive prefetcher is driven by Web API telemetry, and cold reads (the ones that matter for generation) always reach FUSE
- Stale-data risk is acceptable: generated DDS content for a given tile/provider is immutable within a run
### Ranged Reads and Handle Reuse (#233, #234)

A FUSE `read()` is always a *ranged* request. Linux caps every one at
`max_pages * PAGE_SIZE` -- 1 MiB -- regardless of what the application asked
for, so one X-Plane whole-file read arrives as many calls: 12-23 for an
11.17 MB DDS, up to 238 for the largest ortho DSF. Direct I/O does not change
this; it only stops the kernel answering any of them from cache.

Both read paths are built around that:

- **Passthrough files** seek to the offset and read only the requested window.
  Reading the whole file to serve one window moved it once per call (#233).
- **Virtual DDS files** get a handle at `open()`. The first read produces the
  tile, later reads slice it, and `release()` drops it. Each read used to be a
  separate executor round trip that cloned the whole tile twice (#234).

`open()` deliberately does **not** produce the tile: generation can take up to
the configured timeout, and X-Plane may open a file it never reads. Handles pin
memory, so past `DEFAULT_PINNED_TILE_CEILING` (512 MiB of tile bytes, held by
`pinned_budget::PinnedTileBudget`) `open()` stops handing out memoising handles
and reads fall back to resolving per call -- a throughput bound, never a
correctness one. `open_dds_handles()` and `pinned_tile_bytes()` report the live
figures. The pinned fraction of that ceiling is also one of prefetch's two
backpressure signals, `fuse_pressure` (#246).

### Synthesized DDS Attributes

For on-demand DDS files, we synthesize file attributes (`FileAttrBuilder::virtual_dds_attr`, `fuse/fuse3/shared.rs`):

```rust
FileAttr {
    size: expected_dds_size,  // Based on encoder settings
    kind: RegularFile,
    perm: 0o444,              // Read-only
    mtime: now,               // SystemTime::now() at the getattr or lookup; atime and ctime too
    ...
}
```

## Package Management

### CLI Commands

| Command | Description |
|---------|-------------|
| `xearthlayer packages` | The package manager TUI (when stdin and stdout are terminals) |
| `xearthlayer packages list` | List installed packages |
| `xearthlayer packages check` | Compare the installed packages with the library |
| `xearthlayer packages install <region>...` | Download and install the packages the codes select (or `--all`) |
| `xearthlayer packages update [region]` | Update installed packages |
| `xearthlayer packages remove <region>...` | Remove packages (or `--all`) |

Installing a region installs the package type asked for (`--type`, default `ortho`). The matching overlay follows only with `packages.auto_install_overlays = true` (default `false`). See [package-manager-design.md](package-manager-design.md).

### Package Distribution

Packages are distributed as split archives:
- Format: `.tar.gz` split into parts
- Hosted on: GitHub Releases
- Versioning: Semantic versioning per region
- Discovery: Library index at configured URL

## Storage Locations

### Package Location (Configurable)

`packages.install_location`, default `paths::packages_dir()` (`{data}/packages`; see [directory-layout.md](../directory-layout.md)). One flat folder per package:

```
{install_location}/
├── zzXEL_eu-west_ortho/
├── zzXEL_na-canada-west_ortho/
├── yzXEL_na-canada-west_overlay/
└── ...
```

### Patches Location

`patches.directory`, default `paths::patches_dir()` (`{data}/patches`):

```
{patches.directory}/
├── A_KLAX_Mesh/
│   ├── Earth nav data/
│   └── terrain/
└── B_KDEN_Mesh/
    └── ...
```

### Mount Points (X-Plane Custom Scenery)

```
X-Plane 12/Custom Scenery/
├── Global Airports/              <- Real folder (X-Plane default)
├── yzXEL_overlay/                <- Symlink folder (consolidated overlays)
└── zzXEL_ortho/                  <- FUSE mount (consolidated ortho)
```

## Mount Lifecycle

### Startup Sequence

```
1. Read configuration (preflight checks)
2. Start the signal watch (SIGINT, SIGTERM, SIGHUP)
3. Discover installed packages from packages directory
4. Discover patches from patches directory
5. Build OrthoUnionIndex (patches + packages, sorted) and the GeoIndex of patched regions
6. Clear a stale mount an earlier run left (recover_stale_fuse_mount); create the
   mount folder (on macOS, recreate it when empty, #369)
7. Create shared XEarthLayerService (cache, pipeline, limiters)
8. Mount Fuse3OrthoUnionFS at zzXEL_ortho (on macOS, log the FSKit volume, #362)
9. Rebuild yzXEL_overlay (removed instead with packages.disable_overlays)
10. Start telemetry, the scenery index and prefetch (when enabled)
11. Run the dashboard (or the headless loop) until `q` or a signal
```

### Shutdown Sequence

`ServiceOrchestrator::shutdown` (`service/orchestrator/core.rs`):

```
1. Cancel prefetch, telemetry and the other background tasks
2. MountManager::unmount_all: the night lit source first, then zzXEL_ortho
   (dropping the session unmounts it, and dropping the service ends its runtime)
3. Log the malloc trim measurement (#227)
```

Nothing is flushed: the disk tiers are written as each tile finishes, and the memory tier is dropped with the service. `yzXEL_overlay` stays in place and is rebuilt at the next start. GPU workers stop when the service drops (`XEarthLayerService`'s `Drop`).

### Signals and the Mount

`run` stops cleanly on SIGINT, SIGTERM and SIGHUP (#314). `SignalWatch::start_for_shutdown` (`xearthlayer-cli/src/signals.rs`) starts before `ServiceOrchestrator::start`, so a signal during startup (mount and scenery index) is remembered rather than given its default action, which used to kill the process with the volume still mounted. Each signal raises the shutdown flag the dashboard and the headless loop poll; the front end leaves, and the mount comes down through `shutdown` as above, even when the dashboard failed on a dead terminal. The first signal gives the exit code (130, 143, 129, as `CliError::Stopped`).

SIGHUP also points stdout and stderr at `/dev/null` (`detach_terminal`): `println!` and ratatui's `Terminal` drop panic on a write to a dead terminal, which turned a clean exit into exit 101. crossterm is built with `use-dev-tty`, because its default event source never returns once the terminal is hung up, so the dashboard would never see the flag.

### macOS: the FSKit Volume (#362, #369)

macOS mounts through macFUSE's FSKit backend only: `mount_options` in `ortho_union_fs.rs` sets `MacFuseBackend::FsKit` unconditionally (fuse3's own default is macFUSE's other transport). There is no backend setting and no fallback.

`fskitd` mounts only on a folder the user owns, which external drives can defeat (`system/mount_folder.rs`). The `mount-volume-ownership` preflight check refuses a Custom Scenery drive that ignores ownership (`MNT_IGNORE_OWNERSHIP`, every file owned by uid 99) and names the `diskutil enableOwnership` command that fixes it. `prepare_mount_folder` recreates an empty mount folder before each macOS mount, because a folder made while ownership was ignored keeps uid 99 on disk after ownership is turned back on. macFUSE reports both cases as `os error 35`; the cause is only in `fskitd`'s log.

Which volume serves the mount is read from the mount table (`system::macfuse_mounts_in`, the `fskit` flag on the `mount(8)` line), never asked of fuse3, so `xearthlayer diagnostics` gets the same answer from its own process. After mounting, `MountManager` waits up to 2 s (`MOUNT_TABLE_DEADLINE`) for the volume to be listed and logs `macFUSE FSKit volume mounted` with the macFUSE version (`CFBundleShortVersionString` from the bundle's `Info.plist`, `system::macfuse`), warning when the volume never appears or lacks the `fskit` flag. This is for diagnostics and the log only. The macFUSE smoke tests (`xearthlayer/tests/macfuse_smoke.rs`) assert FSKit through the same parser (`macfuse_mount_in`).

### Panics and the Mount

The process-wide panic hook (`xearthlayer::panic`, installed first thing in `run`) writes a
report (banner, location, message) to stderr, which is the flight log while the dashboard
runs (see below), and **never unmounts** (#418). A hook runs at the panic, before the stack unwinds and
before any `catch_unwind` or tokio's own catching sees it, so it cannot know whether the
panic will be caught, and nearly every panic during a session is: a panic in a tokio task,
a FUSE handler or a `spawn_blocking` closure becomes a `JoinError`, and the GPU worker
catches its own. When the hook used to unmount, one such panic left XEarthLayer running
with nothing mounted.

The mount is removed only as the process ends:

- A panic on the main thread during `run` unwinds through it and drops `ServiceOrchestrator`,
  whose `MountManager` drops its ortho session first: `SpawnedMountHandle::unmount_sync`
  signals the FUSE task (`signal_unmount`), waits up to 5 s, then escalates through
  `system::unmount_fuse` (`fusermount3 -u`, then `-uz`, on Linux; `umount -f` on macOS).
  The signal on drop is unit-tested with a handle that has no task (`signal_only`, test
  builds only), which signals and does nothing else.
- Under the dashboard, startup (mount, overlays, scenery index, prefetch) runs on a scoped
  thread. `tui_app.rs` `wait_for_init` joins it and resumes its panic on the main thread,
  which then unwinds as above. Before, the wait never ended and the process could only be
  killed.
- A panic on any other thread does not touch the mount.
- A panic during that unwind (a double panic) aborts, and `SIGKILL` gives no chance to
  clean up. Either leaves a stale mount, which `recover_stale_fuse_mount` clears at the next
  `run`.

Tests install the hook through `panic::install(sink)` with their own writer
(`xearthlayer/tests/panic_hook.rs`, a binary of its own because the hook is process-wide).

While the dashboard owns the terminal, `StderrDetour` (`xearthlayer-cli/src/stderr_detour.rs`,
#358) points descriptor 2 at the flight log (opened for append, as `tracing`'s appender is)
or, when that cannot be opened, at `/dev/null`, and puts the terminal back when it drops,
unless SIGHUP took the terminal. C libraries (the Vulkan loader, Mesa, libxcb) write to
descriptor 2 past `tracing`, into the dashboard's frame, and a panic message would otherwise
be lost with the alternate screen. Its tests run in a process of their own
(`xearthlayer-cli/tests/stderr_detour.rs`, #471).

### Runtime Management

```bash
# Primary command - mount all installed packages
xearthlayer run

# With pre-warming around an airport
xearthlayer run --airport KJFK

# Override provider for this session
xearthlayer run --provider go2
```

## Implementation Modules

```
xearthlayer/src/
├── fuse/
│   ├── mod.rs              # Module exports
│   ├── fuse3/              # Async multi-threaded FUSE
│   │   ├── mod.rs          # Fuse3 module exports
│   │   ├── shared.rs       # FileAttrBuilder, DdsRequestor
│   │   └── ortho_union_fs.rs   # The consolidated ortho mount
│   ├── coalesce.rs         # Request coalescing
│   ├── filename.rs         # DDS filename parsing
│   └── placeholder.rs      # Magenta placeholder: header + one BC1 block repeated, built at service start
├── ortho_union/
│   ├── mod.rs              # Module exports
│   ├── index.rs            # OrthoUnionIndex (tile → source mapping)
│   └── source.rs           # OrthoSource, SourceType
├── patches/
│   ├── mod.rs              # Module exports
│   ├── discovery.rs        # Patch directory scanning
│   └── union_index.rs      # PatchUnionIndex
├── service/
│   ├── mod.rs              # Module exports
│   ├── facade.rs           # High-level service API (XEarthLayerService)
│   ├── builder.rs          # create_encoder: the DDS encoders and GPU units
│   ├── cache_layer.rs      # CacheLayer: the cache tiers and their budgets
│   └── runtime_builder.rs  # The runtime and its two executor lanes
├── manager/
│   ├── mod.rs              # Module exports
│   ├── mounts.rs           # MountManager for consolidated mounting
│   └── symlinks.rs         # Overlay symlink management
├── executor/
│   ├── mod.rs              # Module exports
│   ├── daemon.rs           # ExecutorDaemon (channel-based job processing)
│   ├── client.rs           # DdsClient trait, job submission
│   └── resource_pool.rs    # Concurrency limiting by resource type
├── runtime/
│   ├── mod.rs              # Module exports
│   └── health.rs           # RuntimeHealth monitoring
├── jobs/
│   ├── mod.rs              # Module exports
│   └── dds_generate.rs     # DdsGenerateJob
├── tasks/
│   ├── mod.rs              # Module exports
│   ├── download_chunks.rs  # Parallel chunk downloads
│   ├── tile_chunks.rs      # TileChunks: the chunks as chunk rows
│   ├── chunk_image.rs      # What a usable chunk is; JPEG and PNG decode
│   └── build_and_cache_dds.rs  # JPEG decode, chunk-row build or GPU route, BC1 encode, cache write
├── prefetch/
│   ├── mod.rs              # Module exports
│   ├── strategy.rs         # Prefetcher trait
│   └── adaptive/           # AdaptivePrefetchCoordinator (sliding box)
├── aircraft_position/
│   └── web_api/            # X-Plane Web API telemetry
├── config/                 # Configuration system
├── cache/                  # Three-tier caching
├── provider/               # Imagery providers
└── dds/                    # DDS encoding (DdsEncoder, the compressors, the GPU worker)
```

### Key Types

| Type | Module | Purpose |
|------|--------|---------|
| `Fuse3OrthoUnionFS` | `fuse/fuse3/ortho_union_fs.rs` | Consolidated FUSE filesystem |
| `OrthoUnionIndex` | `ortho_union/index.rs` | Maps files to sources with priority |
| `MountManager` | `manager/mounts.rs` | Orchestrates consolidated mounting |
| `DdsClient` | `executor/client.rs` | FUSE's demand tile requests to the executor |
| `AdaptivePrefetchCoordinator` | `prefetch/adaptive/coordinator/core.rs` | Predictive tile caching |

## Error Handling

### Runtime Errors

| Error | Handling |
|-------|----------|
| DDS generation fails | Return magenta placeholder texture |
| Network timeout | Return cached version if available, else placeholder |
| Source file missing | Check next source in priority order |
| Disk full | Log warning, evict cache entries |

### Graceful Degradation

XEarthLayer prioritizes availability:
1. Always return something for valid orthophoto requests (placeholder if needed)
2. Never crash the FUSE mount due to transient errors
3. Log errors for debugging but don't block X-Plane

## Performance Considerations

### Caching Strategy

See [cache-design.md](cache-design.md) for detailed caching architecture.

Summary:
1. Memory cache for hot tiles (512 MB default, `cache.memory_size`)
2. Disk cache for generated DDS files and downloaded chunks (20 GB default, `cache.disk_size`, 60% DDS and 40% chunks by default)
3. Request coalescing prevents duplicate work

### Job Executor Daemon

The DDS generation system uses a job/task framework:
- Jobs (DdsGenerateJob) submitted via DdsClient trait
- Tasks execute sequentially: `DownloadChunksTask`, then `BuildAndCacheDdsTask` (decode and encode, a chunk row at a time on the CPU or as one image on a GPU, then the cache writes)
- HTTP downloads via tokio + reqwest (non-blocking)
- CPU-bound work (decode and encode) via spawn_blocking; a GPU encode is awaited
- Resource pools limit concurrency by type (Network, CPU, DiskIO)

### Concurrency Limiting

| Resource | Limiter | Scaling |
|----------|---------|---------|
| HTTP (chunk connections) | HTTP semaphore, per lane | 1,024 at `network.connections = max`, scaled to 75%, 50% or 25% (`high`, the default, `medium`, `low`) |
| CPU (assemble + encode) | CPU `ResourcePool` | `max(cpus * 1.25, cpus + 2)` |
| Disk I/O | Disk I/O `ResourcePool` | 64 (`DEFAULT_DISK_IO_CAPACITY`), flat |

## Security Considerations

### Mount Permissions

- FUSE mounts are user-space, no root required (with fuse group membership)
- Mount points are read-only to X-Plane
- Source files are read-only

### Network Access

- Orthophoto downloads only from configured providers, over HTTPS
- `packages.library_url` may be `http://` or `https://`; every package part is checked against its SHA-256 from the package metadata
- No execution of downloaded content

## Compatibility

### X-Plane Versions

- X-Plane 11: untested; installation detection reads X-Plane 12's install file (`x-plane_install_12.txt`) only
- X-Plane 12: Supported (primary target)

### Operating Systems

- Linux: Native FUSE support (✅ fully working)
- macOS: Requires [macFUSE](https://macfuse.io) 5.3.3 or later on macOS 15.4 or later, mounted through its FSKit backend only (✅ working, Apple Silicon tested; see [macOS guide](../macos.md))
- Windows: Requires WinFSP (⏳ planned)

### The fuse3 Fork

fuse3 comes from `samsoir/fuse3` `master` (a git dependency in `xearthlayer/Cargo.toml`): upstream master at 0.10.0, which already has the configurable `max_background` and `congestion_threshold`, plus macOS-only changes:

- reply resilience (upstream PR [Sherlock-Holo/fuse3#137](https://github.com/Sherlock-Holo/fuse3/pull/137))
- comma-joined mount options
- reply drops logged at debug
- the MFMount (FSKit) channel transport
- `Channel::receive` retrying `EINTR` (samsoir/fuse3#4): without it, a Ctrl+C landing on the receive thread ended the session with the volume still mounted
- a MFMount load refused by library validation named as such, rather than as a macFUSE version problem (samsoir/fuse3#5)

The fork is synced by merging upstream, never by rebasing: released `Cargo.lock` files pin its commits. It is to be replaced by the published fuse3 once these changes ship on crates.io (#155).

### Scenery Compatibility

XEarthLayer manages its own scenery packages created with Ortho4XP. Third-party patches (custom airport mesh) are supported via the patches system.
