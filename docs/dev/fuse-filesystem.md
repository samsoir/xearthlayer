# FUSE Virtual Filesystem Architecture

This document describes XEarthLayer's FUSE virtual filesystem implementation for serving X-Plane scenery with on-demand orthophoto generation.

## Current Implementation Status

The following features are **implemented and working**:

| Feature | Status | Description |
|---------|--------|-------------|
| PassthroughFS | ✅ Complete | FUSE filesystem that overlays existing scenery packs |
| UnionFS | ✅ Complete | Union filesystem for consolidated multi-source mounting |
| X-Plane Path Detection | ✅ Complete | Auto-detects X-Plane 12 install from reference file |
| On-demand DDS Generation | ✅ Complete | Downloads satellite imagery and encodes to BC1 DDS |
| Multi-provider Support | ✅ Complete | Bing Maps, Google GO2, Google Maps API |
| Three-tier Caching | ✅ Complete | Memory, DDS disk, and chunk disk caches for generated textures |
| Async Pipeline | ✅ Complete | Request coalescing, parallel downloads, async encoding |
| Graceful Shutdown | ✅ Complete | Auto-unmount on SIGTERM/SIGINT |
| Package Management | ✅ Complete | Install, update, remove regional packages |
| Consolidated Mounting | ✅ Complete | Single mount for all sources (v0.2.11+) |
| Tile Patches | ✅ Complete | Custom mesh/elevation from airport addons |
| Overlay Support | ✅ Complete | Consolidated overlay symlinks |
| Predictive Prefetch | ✅ Complete | Radial prefetcher with X-Plane telemetry |
| Scenery Index | ✅ Complete | Fast tile coordinate lookup across packages |

## Overview

XEarthLayer creates virtual filesystem mounts that appear as standard X-Plane scenery folders. The FUSE layer intercepts file requests and either:
1. **Passes through** real files from the scenery pack
2. **Generates on-demand** orthophoto DDS textures
3. **Returns not found** for unrecognized resources

This allows distributing compact scenery packs (DSF + terrain files) without the massive storage requirements of pre-rendered orthophotos.

## Consolidated Mounting (v0.2.11+)

Starting with v0.2.11, XEarthLayer uses **consolidated mounting** - a single FUSE mount that combines all ortho sources (patches + regional packages) into one unified view.

### Benefits

| Before (≤0.2.10) | After (≥0.2.11) |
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

Within the consolidated mount, file resolution follows **alphabetical folder name** ordering:

```
Priority (highest to lowest):
1. _patches/A_KDEN_Mesh/    ('_' prefix sorts first)
2. _patches/B_KLAX_Mesh/
3. eu/                      (alphabetically: eu < na < sa)
4. na/
5. sa/
```

Patches automatically have highest priority because their internal `_patches/` prefix sorts before region codes.

## Regional Scenery Packages

XEarthLayer distributes scenery in regional packages. Each region includes both ortho and overlay components.

### Available Regions

| Region | Code | Description |
|--------|------|-------------|
| North America | `na` | Continental US, Canada, Mexico |
| Europe | `eu` | European continent |
| South America | `sa` | South American continent |

### Package Structure

Each regional package follows standard X-Plane scenery structure:

```
na/
├── ortho/
│   ├── Earth nav data/
│   │   └── +30-120/
│   │       ├── +33-119.dsf
│   │       └── ...
│   └── terrain/
│       ├── 94800_47888_BI18.ter
│       └── ...
└── overlay/
    └── Earth nav data/
        └── +30-120/
            ├── +33-119.dsf
            └── ...
```

**Included in ortho packages:**
- DSF files (mesh, airports, objects)
- Terrain files (.ter)
- Water masks and transitions (.png)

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

All overlay packages are combined into a single `yzXEL_overlay` folder:

```
X-Plane 12/Custom Scenery/yzXEL_overlay/
└── Earth nav data/
    ├── +30-120/           <- From na/overlay
    │   ├── +33-119.dsf
    │   └── ...
    ├── +40+000/           <- From eu/overlay
    │   ├── +48+002.dsf
    │   └── ...
    └── ...
```

The `yz` prefix ensures overlays load **before** the `zz` orthophoto mount (alphabetically), which is required for proper rendering - overlay elements draw on top of the orthophoto terrain.

## Tile Patches

Tile patches allow using custom mesh/elevation data from third-party airport addons. See [patches.md](../patches.md) for full documentation.

### How Patches Integrate

Patches are stored in `~/.xearthlayer/patches/` and automatically included in the consolidated mount with highest priority:

```
zzXEL_ortho (consolidated mount)
├── _patches/A_KLAX_Mesh/   <- Highest priority
├── _patches/B_KDEN_Mesh/
├── eu/                      <- Regional packages
├── na/
└── sa/
```

## Request Routing

```
┌─────────────────────────────────────────────────────────────────┐
│                     X-Plane File Request                         │
└─────────────────────────────────────────────────────────────────┘
                              │
                              ▼
                    ┌─────────────────┐
                    │  FUSE Intercept │
                    └─────────────────┘
                              │
                              ▼
                 ┌────────────────────────┐
                 │  OrthoUnionIndex       │
                 │  Resolve source        │
                 └────────────────────────┘
                              │
                              ▼
                 ┌────────────────────────┐
                 │ File exists in source? │
                 └────────────────────────┘
                    │              │
                   Yes             No
                    │              │
                    ▼              ▼
            ┌──────────────┐  ┌─────────────────────┐
            │  Passthrough │  │ DDS orthophoto      │
            │  (serve file)│  │ pattern match?      │
            └──────────────┘  └─────────────────────┘
                                  │            │
                                 Yes           No
                                  │            │
                                  ▼            ▼
                          ┌─────────────┐  ┌─────────┐
                          │  Generate   │  │ ENOENT  │
                          │  on-demand  │  │ (not    │
                          │  via async  │  │ found)  │
                          │  pipeline   │  └─────────┘
                          └─────────────┘
```

### File Type Handling

| File Type | Pattern | Handling |
|-----------|---------|----------|
| DSF | `*.dsf` | Passthrough from source |
| Terrain | `*.ter` | Passthrough from source |
| Water masks | `water_*.png` | Passthrough from source |
| Other PNG | `*.png` | Passthrough if exists, else ENOENT |
| Orthophoto DDS | `{row}_{col}_{maptype}{zoom}.dds` | Generate on-demand |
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

Names ending `_LIT.dds` are lit textures for night lighting. They get their own inode (`LIT_INODE_FLAG`), never reach the DDS client, coalescer or caches, and are served by a `LitTextureSource`, which in phase 1 is the 152-byte black DDS. See [night-lighting-design.md](night-lighting-design.md).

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

- **Read counters under-report** -- once the kernel caches a DDS file, repeat reads never reach FUSE, so the `FuseRead` metrics count each tile's *cold first read* only. Nothing functional depends on per-read visibility: the position-inference and scene-tracker consumers that once did were deleted in #204, having had no production caller on any platform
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
memory, so past `MAX_PINNED_TILE_BYTES` `open()` stops handing out memoising
handles and reads fall back to resolving per call -- a throughput bound, never a
correctness one. `open_dds_handles()` and `pinned_tile_bytes()` report the live
figures.

### Synthesized DDS Attributes

For on-demand DDS files, we synthesize file attributes:

```rust
FileAttr {
    size: expected_dds_size,  // Based on encoder settings
    kind: RegularFile,
    perm: 0o444,              // Read-only
    mtime: pack_mtime,        // Use pack modification time
    ...
}
```

## Package Management

### CLI Commands

| Command | Description |
|---------|-------------|
| `xearthlayer packages list` | List available and installed packages |
| `xearthlayer packages install <region>` | Download and install a region |
| `xearthlayer packages update [region]` | Update installed packages |
| `xearthlayer packages remove <region>` | Remove a package |
| `xearthlayer packages check` | Check for available updates |

Installing a region (e.g., `na`) downloads both ortho and overlay components.

### Package Distribution

Packages are distributed as split archives:
- Format: `.tar.gz` split into parts
- Hosted on: GitHub Releases
- Versioning: Semantic versioning per region
- Discovery: Library index at configured URL

## Storage Locations

### Package Location (Configurable)

```
Default: ~/.xearthlayer/packages/
         ├── na/
         │   ├── ortho/
         │   └── overlay/
         ├── eu/
         │   ├── ortho/
         │   └── overlay/
         └── ...
```

### Patches Location

```
~/.xearthlayer/patches/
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
1. Read configuration
2. Discover installed packages from packages directory
3. Discover patches from patches directory
4. Build OrthoUnionIndex (patches + packages, sorted)
5. Create shared XEarthLayerService (cache, pipeline, limiters)
6. Mount Fuse3OrthoUnionFS at zzXEL_ortho
7. Create consolidated overlay symlinks at yzXEL_overlay
8. Start prefetch listener if telemetry enabled
9. Display dashboard and wait for Ctrl+C
```

### Shutdown Sequence

```
1. Signal shutdown (Ctrl+C received)
2. Stop prefetch listener
3. Unmount FUSE filesystem
4. Flush pending cache writes
5. Clean up resources
6. Remove overlay symlinks (optional)
```

### Panics and the Mount

The process-wide panic hook (`xearthlayer::panic`, installed first thing in `run`) writes a
report (banner, location, message) to stderr, which is the flight log while the dashboard
runs, and **never unmounts** (#418). A hook runs at the panic, before the stack unwinds and
before any `catch_unwind` or tokio's own catching sees it, so it cannot know whether the
panic will be caught, and nearly every panic during a session is: a panic in a tokio task,
a FUSE handler or a `spawn_blocking` closure becomes a `JoinError`, and the GPU worker
catches its own. When the hook used to unmount, one such panic left XEarthLayer running
with nothing mounted.

The mount is removed only as the process ends:

- A panic on the main thread during `run` unwinds through it and drops `ServiceOrchestrator`,
  whose `MountManager` drops its ortho session first: `SpawnedMountHandle::unmount_sync`
  signals the FUSE task, waits up to 5 s, then escalates through `system::unmount_fuse`
  (`fusermount3 -u`, then `-uz`, on Linux; `umount -f` on macOS).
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

### Runtime Management

```bash
# Primary command - mount all installed packages
xearthlayer run

# With pre-warming around an airport
xearthlayer run --airport KJFK

# Override provider for this session
xearthlayer run --provider go2

# Advanced: mount single scenery pack (debugging)
xearthlayer start --source /path/to/scenery
```

## Implementation Modules

```
xearthlayer/src/
├── fuse/
│   ├── mod.rs              # Module exports
│   ├── fuse3/              # Async multi-threaded FUSE (primary)
│   │   ├── mod.rs          # Fuse3 module exports
│   │   ├── passthrough_fs.rs   # Single-source passthrough
│   │   ├── union_fs.rs         # Multi-source union (patches)
│   │   └── ortho_union_fs.rs   # Consolidated ortho mount
│   ├── filename.rs         # DDS filename parsing
│   └── placeholder.rs      # Magenta placeholder: header + one BC1 block repeated, built at service start
├── ortho_union/
│   ├── mod.rs              # Module exports
│   ├── index.rs            # OrthoUnionIndex (tile → source mapping)
│   └── source.rs           # OrthoSource, SourceType
├── patches/
│   ├── mod.rs              # Module exports
│   ├── discovery.rs        # Patch directory scanning
│   └── index.rs            # PatchUnionIndex
├── service/
│   ├── mod.rs              # Module exports
│   ├── facade.rs           # High-level service API
│   ├── dds_handler.rs      # DDS request handling
│   └── fuse_mount.rs       # FUSE mount management
├── manager/
│   ├── mod.rs              # Module exports
│   ├── mounts.rs           # MountManager for consolidated mounting
│   └── symlinks.rs         # Overlay symlink management
├── executor/
│   ├── mod.rs              # Module exports
│   ├── daemon.rs           # JobExecutorDaemon (channel-based job processing)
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
│   └── build_and_cache_dds.rs  # JPEG decode, canvas assembly, BC1 encode, cache write
├── prefetch/
│   ├── mod.rs              # Module exports
│   ├── strategy.rs         # Prefetcher trait
│   ├── radial.rs           # RadialPrefetcher (recommended)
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
| `DdsHandler` | `service/dds_handler.rs` | Async DDS generation pipeline |
| `RadialPrefetcher` | `prefetch/radial.rs` | Predictive tile caching |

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
1. Memory cache for hot tiles (2GB default)
2. Disk cache for generated DDS files (20GB default)
3. Request coalescing prevents duplicate work

### Job Executor Daemon

The DDS generation system uses a job/task framework:
- Jobs (DdsGenerateJob) submitted via DdsClient trait
- Tasks execute sequentially: Download → Assemble → Encode → Cache
- HTTP downloads via tokio + reqwest (non-blocking)
- CPU-bound work (encode) via spawn_blocking
- Resource pools limit concurrency by type (Network, CPU, DiskIO)

### Concurrency Limiting

| Resource | Limiter | Scaling |
|----------|---------|---------|
| HTTP | `ConcurrencyLimiter` | `min(cpus * 16, 256)` |
| CPU (assemble + encode) | `CPUConcurrencyLimiter` | `max(cpus * 1.25, cpus + 2)` |
| Disk I/O | `StorageConcurrencyLimiter` | Auto-detected by storage type |

## Security Considerations

### Mount Permissions

- FUSE mounts are user-space, no root required (with fuse group membership)
- Mount points are read-only to X-Plane
- Source files are read-only

### Network Access

- Orthophoto downloads only from configured providers
- HTTPS required for all downloads
- No execution of downloaded content

## Compatibility

### X-Plane Versions

- X-Plane 11: Supported
- X-Plane 12: Supported (primary target)

### Operating Systems

- Linux: Native FUSE support (✅ fully working)
- macOS: Requires [macFUSE](https://macfuse.io) 5.3.3 or later on macOS 15.4 or later, mounted through its FSKit backend only (✅ working, Apple Silicon tested; see [macOS guide](../macos.md))
- Windows: Requires WinFSP (⏳ planned)

### Scenery Compatibility

XEarthLayer manages its own scenery packages created with Ortho4XP. Third-party patches (custom airport mesh) are supported via the patches system.
