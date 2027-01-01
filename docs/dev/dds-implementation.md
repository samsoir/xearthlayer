# DDS Implementation Summary

## Overview

XEarthLayer serves every ortho tile as a DDS (DirectDraw Surface) file: BC1 (DXT1)
with the full mipmap chain, 11,184,952 bytes for a 4096×4096 tile with its 13
levels. BC1 is the only format XEarthLayer encodes; see
[Supported formats](#supported-formats). The default encoder is ISPC
(`IspcCompressor`); `texture.compressor` selects `software`, `gpu` or `auto` instead
(see `docs/configuration.md`, `gpu-encoding-design.md` for the GPU and
`compute-scheduling-design.md` for `auto`).

## Encoder layers

A tile goes from the build task to a kernel through three layers (#445, #446):

1. **The encode port.** `BuildAndCacheDdsTask` encodes through
   `TextureEncoderAsync` (`executor/traits.rs`), which `DdsEncoder` implements in
   `executor/adapters/dds_encoder.rs`. Its `encode_tile` asks the encoder's
   compute scheduler where the tile goes (`Scheduler::decide`): the CPU route is
   the chunk-row build below, on the task's blocking executor under its CPU
   permit, and the GPU route assembles the canvas and awaits the GPU, so a GPU
   encode parks no thread (#422). An encoder without a scheduler runs the
   chunk-row build. Its `encode` (the whole image already assembled) runs
   `DdsEncoder::encode` on the blocking executor. A `DdsError` becomes a
   `TextureEncodeError` once (`From<DdsError>`), so the build task reports a
   failed encode as `Encoding failed: <the DdsError>`, the prefix once.
2. **`DdsEncoder`** (`dds/encoder.rs`) holds the format, the level count, its
   CPU compressor, `cpu: Arc<dyn ImageCompressor>`, always set (ISPC by default,
   `SoftwareCompressor` with `texture.compressor = software`, ISPC named by the
   service with `gpu` and `auto`, #420), and in the service the session's
   compute units (`ComputeUnits`, the registry holding the GPU units and the
   scheduler made over them) and its lane (`with_scheduler`, `scheduled()`). It sizes and
   allocates the file and writes the header. `encode` compresses each level
   into its slice with `cpu` on the calling thread; `chunk_row_build` makes the
   chunk-row build; `encode_on_gpu` makes the check at the send and hands the
   image and the file to the channel it is given, the ticket's
   (`ComputeUnits::channel`; `GpuEncoderChannel::send_tile`),
   then checks the file the GPU returns. `format()` and `expected_size` (FUSE
   `st_size`) answer what it was built with.
3. **The kernels.** An `ImageCompressor` compresses one level (`IspcCompressor`,
   `SoftwareCompressor`); a GPU unit's worker builds and compresses the whole
   chain (see `gpu-encoding-design.md`).

The service builds the encoders in `service/builder.rs` `create_encoder`. Its
`EncoderComponents` holds the demand lane's encoder and the prefetch lane's (one
each, on one registry of compute units, #421, #475), the `EncoderBackend` built
(`Software`, `Ispc` or `Scheduled { mode, gpus, note }`, which the dashboard's
Status pane reads through `ServiceOrchestrator::encoder_backend()`, #447), the GPU
workers (`gpu_workers`, one `GpuWorker` per GPU unit, its adapter and its
handle), which the service stops at shutdown, and the registry (`units`).

A `DdsEncoder` built by the service carries the compute units and its lane
(`with_scheduler`, #475). Its encode port decides each tile's unit before the
tile is assembled (`Scheduler::decide`): the CPU route is the chunk-row build
below, and the GPU route the assembled image (`CanvasAssembly`, a chunk row at
a time with the same lent helpers), whose level 0 the caller writes into one
of the GPU's upload slots (#486) before it is sent. A prefetch tile routed to
a GPU first waits its turn to be assembled (at most four per GPU, #532). A
tile the GPU hands back, or that the check at the send moves to the CPU, is
encoded whole with the encoder's CPU compressor, ISPC (`DdsEncoder::encode`).
A tile the GPU took and failed, or holds in a stuck worker (#529), has lost its
image and is built again by the chunk-row build from the chunks the port kept
(#531).
See [Compute Scheduling](compute-scheduling-design.md).

`dds::bc1` (#448) holds the BC1 primitives the crate shares: `endpoints` and
`index` read a block, `unpack` and `pack` take a 565 endpoint to and from its three
channels, `expand5` and `expand6` widen a channel to 8 bits, and `palette` gives the
four colours a block's endpoints decode to, with a D3D-exact decoder's arithmetic.
Tests pin `palette` to `bcdec_rs` for 4,096 endpoint pairs and for every pair of
values of each channel in each mode. The software encoder chooses its indices
against `palette`, and night lighting's BC1 repair (`night/generator/bc1_repair.rs`)
decodes blocks and moves their endpoints with the same functions.

## Chunk-row build

On the CPU encoders a tile is built one chunk row at a time (#449, #450): the
design is in [chunk-row-build-design.md](chunk-row-build-design.md), and this
is its essentials. A chunk row is one row of the tile's 16 by 16 chunks, 4096 x
256 pixels at level 0 (#449 and #450 call it a band). It is a row and not a
column because a level's blocks are stored row by row, so a chunk row is one
contiguous slice of every level; a column's blocks would scatter across the
whole level.

Each chunk row is filled by a `ChunkRowSource`, compressed into its slice of
level 0, downsampled (`downsample_box_2x_into`) and compressed into its slice
of level 1, and so on to level 6 (`CHUNK_ROW_LEVELS`, 7 levels); levels 7 to 12
are built afterwards from the 64 x 64 level 6, gathered from the 16 chunk rows.
Nothing reads across a chunk row's edge: the 2x2 box filter pairs source rows
`2y` and `2y + 1`, and a chunk row's height is even down to level 5, and every
BC1 block is 4 rows, which a chunk row's height is a multiple of down to level 6.
The file is therefore byte for byte the whole-image encode's, for either
compressor, any helper count and any order of rows (tests in `dds/chunk_row.rs`
against `assemble_canvas` + `DdsEncoder::encode`, and in `tasks/tile_chunks.rs`
against the chunk corpus of #390). A build holds about 16 MiB (measured peak
16.33 MiB) against 74.70 MiB measured for the CPU whole-image encode (neither
includes the tile's downloaded JPEG bytes).

A demand tile's build may borrow idle CPU permits for helper threads
(`ChunkRowHelper`). A helper builds rows into buffers of its own and sends each
finished row to the owner, which copies it into place and drains them after
each row of its own. A stop token ends the owner and every helper between chunk
rows. The GPU route needs the whole image, which `CanvasAssembly` fills a
chunk row at a time with the same owner and helpers (`assemble_canvas` is its
single-thread reference).

```text
  ChunkRowSource           level 0 (4096x4096)     level 1          ...  level 6 (64x64)
  fill(chunk_row) --+      +------------------+    +--------+            +--+
                    |      | chunk row 0      |    | row 0  |            |0 |
                    +----> | chunk row 1      |    | row 1  |            |1 |
   4096 x 256 RGBA         | ...              |    | ...    |            |..|  --> levels 7..12
   per chunk row           | chunk row 15     |    | row 15 |            |15|      (32x32 .. 1x1)
                           +------------------+    +--------+            +--+
   each chunk row: fill, compress into level 0's slice, downsample, compress into level 1's, ... level 6
```

## Module Structure

```
xearthlayer/src/dds/
├── types.rs            - DdsFormat, DdsError, DdsHeader
├── conversion.rs       - RGB565 conversion and the software encoder's colour distance
├── layout.rs           - DDS file geometry: header length, block bytes, level, chain and file sizes
├── header.rs           - DDS header construction and serialization
├── bc1.rs              - BC1 primitives (block fields, 565 endpoints, the D3D-exact palette)
│                         and the software encoder's block encoder, Bc1Encoder
├── compressor.rs       - ImageCompressor, IspcCompressor, SoftwareCompressor,
│                         compress_level / compress_level_into (pad one level to whole
│                         blocks, compress it into a new buffer or a given slice),
│                         default_compressor, create_gpu_device
├── encoder.rs          - DdsEncoder: the CPU compressor, the compute units and lane,
│                         encode, chunk_row_build, encode_on_gpu, expected_size
├── chunk_row.rs        - The chunk-row build (ChunkRowBuild, ChunkRowHelper), CanvasAssembly
│                         (the GPU route's canvas), assemble_canvas (the reference)
├── mipmap.rs           - MipmapGenerator (box filter in linear light), MipmapStream
├── compute/            - Compute scheduling (#475): Scheduler and ScheduledGpu, routing,
│                         running estimates, unit load and reservations, ComputeSnapshot;
│                         names no channel type
├── units.rs            - ComputeUnits, the registry: the GPU units, the scheduler made
│                         over them, their pane names, a ticket's channel, the snapshot
├── lane.rs             - GpuLane (demand, prefetch), below every module that names it
├── calibration.rs      - The compute library (#477): the synthetic trial tile, TrialReport
├── gpu_channel.rs      - GpuEncoderChannel and send_tile, TileEnd, GpuUnit and start_gpu_unit,
│                         the GPU worker loop, WgpuTileProcessor, the start trial
├── gpu_upload.rs       - Upload slots (#486): UploadSlots, SlotClaim
├── gpu_mips.rs/.wgsl   - The GPU mip pass
├── gpu_bc1.rs/.wgsl    - The GPU BC1 kernels (Bc1Kernel)
├── gpu_health.rs       - SharedGpuHealth, the GPU's health for the session (#420)
├── gpu_stats.rs        - GpuEncodeStats, the `GPU encode sample` line
├── gpu_timestamps.rs   - GPU timestamp queries for the mip and BC1 pass times (#476)
└── mod.rs              - Public API exports

xearthlayer/src/executor/adapters/dds_encoder.rs - TextureEncoderAsync on DdsEncoder
```

## DDS geometry

`dds::layout` (`dds/layout.rs`, #391) owns every size in a DDS file, as const
fns: `HEADER_LEN` (128), `BLOCK_DIM` (4), `DdsFormat::block_bytes`, `level_len`
(one level, `ceil(w/4) * ceil(h/4) * block_bytes`, so 2×2 and 1×1 levels take one
block each), `full_chain_levels` (`floor(log2(min(w, h))) + 1`: the chain stops at
the smaller side), `chain_levels` (a requested count clamped to the full chain),
`chain_len` and `file_len`. The header, both CPU compressors, the GPU worker,
`DdsEncoder::expected_size` (FUSE `st_size`), `EXPECTED_DDS_SIZE`, the night
lighting layout (`LitLayout`, `minimal_black_dds`), the BC1 repair pass, the Laminar
pattern decoder and the magenta placeholder all call it; none writes the arithmetic
out. It is not `cache::layout`, which places the cache tiers on disk.

`dds::compress_level_into(kernel, level, format, out)` (#392, #393) is the one
definition of encoding a single level: it pads the level to whole 4×4 blocks and
compresses it with the kernel it is given into `out`, which must be exactly
`level_len` bytes. `compress_level` is the same into a buffer of its own. Kernels
write in place through `ImageCompressor::compress_into` (ISPC through
`intel_tex_2`'s `compress_blocks_into`; the default compresses and copies, which
is what `SoftwareCompressor` does).

So every DDS buffer is sized from `dds::layout` before anything is encoded, and
allocated once:

- `DdsEncoder` allocates the whole file at `file_len` for the resolved level
  count, writes the header into its first `HEADER_LEN` bytes and compresses each
  level into its slice (`compress_chain_into`; a level that would overrun the
  file, or a file left short, is an error). The returned `Vec` has no spare
  capacity, so `Bytes::from` adopts it as is: an encoded 4096 tile is one
  allocation of 11,184,952 bytes. It used to start from the header and grow by
  doubling to 16,777,472 bytes, a mapping of which the unwritten third took no
  memory but counted in the allocator's `mmap_mb` (see
  `memory-telemetry.md`), with a copy of every level on the way. Measured on a
  4096 noise tile with the service's allocator settings (#227): about 1,000 to
  2,700 fewer page faults and 1 to 1.5 ms less per encode, about 3%.
- Night lighting's `encode_visible` allocates the lit payload at its exact size
  and compresses each lit level into its slice with `IspcCompressor` named,
  then repairs that slice in place (`bc1_level_into`).
- The GPU path gets the same file: `DdsEncoder` allocates it at `file_len` with
  the header written and moves it through the request
  (`GpuEncodeRequest::output`), and the worker copies the levels' blocks into it
  (#423). A file of any other length coming back is an error, never a file
  (`DdsEncoder::gpu_file`).

## Supported formats

XEarthLayer encodes BC1 (DXT1) only (#395). BC3 (DXT5) was retired: a BC3 tile is
twice the size of a BC1 tile (22,369,776 against 11,184,952 bytes for a 4096×4096
full chain) for an alpha channel that opaque ortho imagery does not use, and VRAM is
the binding constraint. BC3 also never worked end to end, because the FUSE read gate
validates every tile against the BC1 size and served the magenta placeholder in its
place. There is no user setting for the format: the `texture.format` key and
`run --dds-format` were removed.

The encoder interfaces keep their `format` parameter (`DdsFormat`) as the extension
point for future formats:

- `ImageCompressor::compress(image, format)`
- `ImageCompressor::compress_into(image, format, out)`
- `compress_level(kernel, level, format)` and `compress_level_into(kernel, level, format, out)`
- `TileForGpu::format`, the format a tile sent to a GPU (`GpuEncoderChannel::send_tile`) is encoded in
- `DdsEncoder::new(format)`
- `TextureConfig::new(format)`

Only BC1 is implemented behind them. `DdsFormat::BC3` remains as a named but
unsupported format, and `DdsFormat::is_supported()` is the one statement of what is
supported. Any value other than BC1 is rejected with `DdsError::UnsupportedFormat`:

- when the encoder is built at service start (`create_encoder` in
  `service/builder.rs`), so a wrong format fails at startup and not once per tile;
- at the top of `DdsEncoder::encode`, before any work;
- in `compress_level` and `compress_level_into`, before the level is padded or
  the kernel runs or `out` is written (an empty level is refused there too, with
  `InvalidDimensions(0, 0)`, and an `out` that is not exactly `level_len` bytes
  with `CompressionFailed`);
- at each backend entry point: `IspcCompressor`, `SoftwareCompressor`, and
  `GpuEncoderChannel`, which rejects before the request is sent to the GPU worker.
  `IspcCompressor` also refuses a level that is not whole 4×4 blocks
  (`InvalidDimensions`) rather than letting the kernel read past it;
  `compress_level(_into)` pads first, so no caller reaches that.

The format facts stay where they describe the format and encode nothing: the block
size (8 or 16 bytes) is `DdsFormat::block_bytes` in `dds::layout`, and the FourCC
(`DXT1` or `DXT5`) is in `DdsHeader`. `EXPECTED_DDS_SIZE`
(`file_len(4096, 4096, full_chain_levels(4096, 4096), BC1)`), the FUSE read gate
(`validate_dds_or_placeholder`), the DDS disk validator and the magenta placeholder
are BC1-only by construction, which is correct because only BC1 can be encoded.

Adding a format requires:

1. A kernel arm in each backend: ISPC, software and GPU.
2. A format-aware expected size for the read gate (`validate_dds_or_placeholder`)
   and the DDS disk validator. `dds::layout` and FUSE `st_size`
   (`DdsEncoder::expected_size`) already take the format.
3. A magenta placeholder in that format: one solid block of the format repeated
   for the whole chain (`solid_bc1_full_chain` in `fuse/placeholder.rs` is the
   BC1 one), no encoder needed.
4. Adding the format to `DdsFormat::is_supported`.
5. A user-facing switch: a config key and its validation.

## Compression Formats

### BC1 (DXT1)
- **Compression**: 4:1 (0.5 bytes per pixel)
- **Block Size**: 8 bytes per 4×4 pixels
- **Color**: Two RGB565 endpoints + 2-bit indices
- **Alpha**: 1-bit or none
- **Best For**: Opaque satellite imagery
- **Size**: 11,184,952 bytes for a 4096×4096 tile with its 13 levels (see
  [Mipmap Chain Structure](#mipmap-chain-structure))

## CLI Integration

The encoder has no command-line options. XEarthLayer always encodes BC1 with the full
mipmap chain; `texture.compressor` chooses the backend (`software`, `ispc`, `gpu` or
`auto`), and `run --compressor` for one session.
See `docs/configuration.md`.

## Figures

Each figure was measured on one machine, as the section it comes from says; they
are a reference, not a promise.

- **ISPC encode** of a 4096 tile through `DdsEncoder`, mip chain included, on one
  thread: about 32 ms on a Ryzen AI 9 HX 370 laptop (2026-11-24 and 2026-11-26),
  37.5 to 38.2 ms on a Ryzen 7 9800X3D desktop (2026-11-30); see
  `gpu-encoding-design.md`, "Performance". The mip chain alone takes 11 to 13 ms
  on the desktop (see [Mipmap Downsample](#mipmap-downsample)).
- **GPU encode**: `gpu-encoding-design.md`, "Performance".
- **Assembly** of the 256 chunks into the 4096×4096 image: about 31 ms on a tile
  of 4:2:0 JPEG chunks (`job-executor-design.md`, `BuildAndCacheDdsTask`).

## Technical Details

### Mipmap Chain Structure
A 4096×4096 tile carries the full chain, 13 levels down to 1×1:
- Level 0: 4096×4096 (8,388,608 bytes BC1)
- Level 1: 2048×2048 (2,097,152 bytes BC1)
- Level 2: 1024×1024 (524,288 bytes BC1)
- Levels 3 to 10: 512×512 down to 4×4 (174,760 bytes together)
- Levels 11 and 12: 2×2 and 1×1, one 8-byte block each (edge-padded to 4×4 before encoding)
- **Total**: 11,184,824 bytes + 128 byte header = 11,184,952 bytes (`EXPECTED_DDS_SIZE`)

### Mipmap Downsample
`MipmapGenerator::downsample_box_2x` (`dds/mipmap.rs`) builds each level from
the one above with a 2×2 box filter in linear light, on raw RGBA bytes (#389).
R, G and B are sRGB-encoded, so each value is taken to 16-bit linear light
through a 256-entry table (IEC 61966-2-1, rounded to nearest, held as u32 so
the four add with no conversion) and the four are added. The sum `s` indexes a
262,144-entry (256 KiB) table that holds the sRGB byte of its mean rounded
half to even, `(s + 1 + ((s >> 2) & 1)) >> 2` (#394), looked up in the
65,536-entry table of the nearest sRGB byte per 16-bit linear value: one load
for the rounding and the encode. Both are derived from the two shared tables
(`the_filter_tables_are_the_shared_tables_widened_and_folded` checks every
sum), which the GPU shader reads unchanged. Alpha is coverage, not light: the
mean of its stored values, rounded the same way. An odd last row or column of the source is
dropped.

**Why linear light**: averaging the stored sRGB
values loses light wherever neighbours differ. Black beside white gave 128,
about a fifth of the light, where half the light is 188. Measured on Apple
imagery (five ZL12 tiles, levels 2 to 4), towns came out 1.5 percentage points
of luminance darker, coast 1.4, mountains 1.2 and farmland 1.0; at level 4 a
town was 21% darker than in linear light. Uniform areas such as forest, fields
and water barely change. Distant terrain is shown from these levels, so it
grew darker and flatter towards the horizon.

Linear light is held in 16 bits because near black one sRGB step is only about
20 of 65,535 linear steps. The quantisation costs at most one step against an
exact average in f64 (`downsample_is_within_one_step_of_the_exact_light_average`);
every byte round-trips through both tables, so a uniform colour keeps its value
at every level.

**Why half to even:** each level is built from the one above, so a bias in the
rounding accumulates down the chain. Truncating `s / 4`, as the encoder did
before #394, lost three eighths of a step per level; rounding half up gains an
eighth. `every_level_keeps_the_source_light_within_half_a_step` holds the mean
light of every level of a 4096 chain within half a step of the source's. A
sum of four whites (or of 1020 for alpha) averages to white, so opaque stays
opaque.

The whole 4096×4096 chain takes 12.91 to 13.08 ms in place on one core
(release build, Ryzen 7 9800X3D, `time_the_4096_mip_chain`, glibc's default
malloc; the table below), against 4.7 ms for the stored-value average and
37.5 to 38.2 ms for the
ISPC encode of the tile (see Figures). The chunk-row build calls it a chunk row at a time
(`downsample_box_2x_into`) down to level 6 and builds levels 7 to 12 through
`MipmapStream`; a whole-image encode (`DdsEncoder::encode`, which takes a GPU
tile that falls back to ISPC) uses `MipmapStream` for the whole chain.

**Levels in place:** `MipmapStream` lends one level at a time
(`next_level`, no longer an `Iterator`) and builds each over the start of the
previous level's buffer (`MipmapGenerator::downsample_box_2x_in_place`, the
same bytes as `downsample_box_2x`, one row routine, `downsample_row`, behind
both). The buffer is truncated, not shrunk, so it is held to the end of the
chain: the chain holds level 0's buffer, not level 0 and level 1, and no
level gets a buffer of its own (each step copies its first two source rows,
32 KiB for a 4096 level). The reason is the allocator. On glibc XEarthLayer
sets `M_MMAP_THRESHOLD` to 1 MiB unless the environment overrides it (#227), so the buffers of levels 1 to 3
(16, 4 and 1 MiB) were each a fresh mapping faulting in its pages. `time_the_4096_mip_chain` on a noise tile, median of 21 runs, two runs per
cell, same machine, one thread:

| malloc | allocating | in place |
|--------|-----------:|---------:|
| glibc default | 13.30 to 13.32 ms | 12.91 to 13.08 ms |
| `MALLOC_MMAP_THRESHOLD_=1048576` (XEarthLayer's default on glibc) | 16.78 to 16.81 ms | 12.90 to 12.93 ms |

On six real tiles (Apple imagery, the same filter in a benchmark outside
this repository) in place, with the threshold set, the chain takes 12.05 to
12.44 ms; allocating it took 14.90 to 15.42 ms with the folded table and
16.38 to 17.38 ms with the two shared tables of #467. With
glibc's default malloc the in-place chain on the same tiles takes 12.09 to
12.51 ms. Run the test with the variable set to see the gain over allocating.
Figures of one machine are a reference, not a promise.

Before the folded table (the two shared tables, `quarter_half_to_even` per
channel) the in-place chain took 14.87 to 15.11 ms on the noise tile with
either malloc setting, and 13.01 to 13.56 ms on the six real tiles.

**Opaque blocks skip the alpha mean:** when the alpha of all four texels is
255, `downsample_row` writes 255 without averaging. The mean of four 255s is
255, so the bytes are the same, and every tile assembled from JPEG chunks is
opaque throughout. `time_the_4096_mip_chain` times a second tile for it, the
noise tile made opaque: in place 12.10 to 12.21 ms with the threshold set
(12.19 ms with glibc's default) against 12.88 ms without the skip; the noise
tile itself, whose alpha is random, is unchanged (12.76 to 12.94 ms). On the
six real tiles in the benchmark outside this repository it took the chain
from 12.05 to 12.44 ms to 11.05 to 11.61 ms. The check reads each row's two
texels as one 64-bit word; written byte by byte it gained nothing on the
opaque tile and cost 0.3 ms on the noise tile.

**Measured and not built:**

- Copying uniform 2×2 blocks instead of averaging them: on land tiles fewer
  than 2% of the blocks are uniform and the check costs about 10% there; only
  water tiles gain (54 to 80% uniform blocks; 13.3 to 7.4 ms on the one with
  80%).
- A smaller encode table: 13% slower in an earlier measurement.

The GPU worker builds its levels on the GPU with the same filter and the same
two tables (`MipmapGenerator::FILTER`, `dds/gpu_mips.rs`), byte for byte, so
the CPU chain's cost is not paid there.
Night lighting does not: its levels are averaged by `lit_chain` (see
`night-lighting-design.md`), which averages each level from the f32 light of
the whole level above and uses a 2.2
gamma, and whose bytes are versioned with the generator.

Tiles already in the DDS disk cache keep the levels they were encoded with
until the cache's GC replaces them. Deleting the DDS tier
(`{cache_dir}/{provider}/dds/`) while XEarthLayer is stopped has them rebuilt
as they are next needed, from the chunk cache, downloading only chunks it no
longer holds (the chunk tier has its own budget); `cache
clear` deletes the chunk tier too.

### Compression Algorithm

Each backend has its own BC1 kernel; the file around the blocks is the same.

- **ISPC** (`IspcCompressor`, the default): Intel's ISPC Texture Compressor
  kernel, through `intel_tex_2::bc1::compress_blocks_into`, writing straight into
  the level's slice.
- **GPU** (`texture.compressor = gpu` or `auto`): the worker's `Bc1Kernel`,
  `block_compression`'s port of the ISPC kernel or XEarthLayer's own, whichever
  the GPU's start trial found faster (see `gpu-encoding-design.md`, "The BC1
  kernel").
- **Software** (`SoftwareCompressor`, only with `texture.compressor = software`):
  `dds::bc1::Bc1Encoder`, one block at a time.
  - **Endpoint selection**: the bounding box of the block's colours (min and max
    per channel), each corner truncated to RGB565 (5-6-5 bits), the larger value
    first so the block is in four-colour mode. Equal endpoints are three-colour
    mode with every index 0.
  - **Index generation**: each texel takes the palette entry nearest it, the
    channel differences weighted 3, 6 and 1 before squaring
    (`color_distance_squared`), chosen against the colours a D3D-exact decoder
    shows (`dds::bc1::palette`, #448), not an approximation of them.
- **Mipmap filtering**, for every backend: a 2×2 box in linear light (see
  [Mipmap Downsample](#mipmap-downsample)); the GPU builds the same levels byte
  for byte.

### File Format Compliance
- Microsoft DirectDraw Surface specification
- Compatible with X-Plane texture system
- Readable by standard DDS tools (GIMP, Paint.NET, ImageMagick)

## Verifying a tile

No command writes a DDS file. To look at one, read a tile through the mount
while `xearthlayer run` is running. Its name is in the package's terrain
files: `grep BASE_TEX "<Custom Scenery>/zzXEL_ortho/terrain/<name>.ter"` gives
`../textures/<row>_<col>_<map><zoom>.dds`, such as `94800_47888_BI18.dds`, so the
tile is `<Custom Scenery>/zzXEL_ortho/textures/94800_47888_BI18.dds`. Reading it
generates it, as X-Plane's read does; listing it does not.

1. **Size**: `ls -l <tile>` shows 11184952 bytes (`EXPECTED_DDS_SIZE`), the size
   FUSE reports (`DdsEncoder::expected_size`).
2. **Header**: `head -c 128 <tile> | xxd` shows the magic `DDS ` at byte 0, the
   height and width (4096, the bytes `00 10 00 00`) at bytes 12 and 16, the level
   count (13, `0d 00 00 00`) at byte 28 and the FourCC `DXT1` at byte 84.
3. **Pixels**: copy the tile out of the mount and open the copy in a tool that
   reads DDS (GIMP, ImageMagick). A wholly magenta tile is the placeholder
   (`fuse/placeholder.rs`): the tile failed, or took longer than
   `generation.timeout`. It has the same size and header as a tile, so only the
   pixels tell it apart. Magenta squares in a tile are chunks that failed to
   download or to decode (#388).
