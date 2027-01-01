# Chunk-Row Build Design

**Status**: Implemented (0.5.2)
**Created**: 2026-12-15
**Issues**: #449 (the chunk-row build), #450 (borrowed CPU permits); part of #475

## Summary

A 4096 x 4096 tile's DDS file is built one chunk row at a time. Each of the
tile's 16 rows of chunks is decoded, compressed into its place in level 0,
downsampled and compressed into its place in level 1, and so on down to
level 6; levels 7 to 12 are then built from the 64 x 64 level 6. The tile
never exists as one 4096 x 4096 image on the CPU path, so a build holds
about 16 MiB instead of the 64 MiB canvas plus the file, and the chunks'
JPEG bytes are freed a chunk row at a time. On the demand lane, a build may
borrow up to four idle CPU permits for helper threads that take chunk rows
from the same build, so a lone tile X-Plane is waiting for is built on
several cores. The DDS files are byte for byte the ones the whole-image
encode makes.

## Motivation

Until 0.5.2 a tile was built in two steps. `BuildAndCacheDdsTask` decoded its
256 chunks onto a 4096 x 4096 RGBA canvas (64 MiB), then `DdsEncoder`
compressed the canvas level by level through `MipmapStream`, building each
level in the canvas's own buffer, into the 11,184,952-byte DDS file. Two
costs follow from the canvas:

- **Memory.** Every build in flight holds the canvas and the file, about
  75 MiB, from the start of assembly to the end of the encode, beside the
  tile's JPEG bytes. During a scene load with dozens of builds in flight
  this is most of XEarthLayer's working memory (`encodes_active` x 64 MiB in
  `memory-telemetry.md`).
- **Latency of a lone tile.** The canvas is filled, then compressed, on one
  thread under the task's one CPU permit: 67 to 92 ms for a tile X-Plane is
  waiting for (#450's benchmark, decode being the largest stage), while in
  cruise most of the CPU pool is idle. The canvas is one buffer written by
  one thread, so the work cannot be shared without splitting it.

Measured (release, `chunk_row_build_timing` on 256 distinct textured JPEG
chunks, 32 hardware threads, X-Plane not running): a lone tile takes 143.00
ms as a whole-image encode and 140.44, 71.47, 54.25 and 37.30 ms as a
chunk-row build with 0, 1, 2 and 4 helpers; with every thread building tiles
back to back, the whole-image encode makes 114.5 tiles/s and the chunk-row
build 126.0. The test's textured chunks are slower to decode than the
real tiles of #450's benchmark, so the absolute times are higher, the ratios
are what carry over. The build peak is 16.33 MiB against 74.70 MiB
(`tests/chunk_row_build_memory.rs`, release).

Both go away if the tile is built in pieces that are independent of one
another and each land in a fixed place in the file.

## Terms

- **Chunk**: one 256 x 256 image of the tile, downloaded as JPEG (or PNG).
  A tile is 16 x 16 chunks (`coord::CHUNKS_PER_TILE_SIDE`,
  `coord::CHUNK_PIXELS`).
- **Chunk row**: one row of the tile's chunks, 4096 x 256 pixels at level 0.
  "Chunk row 3 at level 2" is that row downsampled twice, 1024 x 64. Issues
  #449 and #450 call it a band. Not to be confused with a tile row
  (`TileCoord::row`, a row of tiles on the map) or with a pixel row of a
  chunk (`chunk_image::CHUNK_PIXEL_ROW_BYTES`).
- **Chunk-row build**: building a tile's DDS one chunk row at a time.
- **Whole-image encode**: the path it replaces on the CPU: the tile
  assembled as one image (`dds::assemble_canvas`), then
  `DdsEncoder::encode`. It stays as the reference the chunk-row build is
  tested against; the GPU route still needs the whole image, which it
  assembles a chunk row at a time (`CanvasAssembly`).
- **Owner**: the thread that runs a build, under the build task's own CPU
  permit. It writes into the DDS file.
- **Helper**: a thread lent to a build under a borrowed CPU permit (#450).

## Geometry

A DDS level stores its 4 x 4 blocks row by row. A chunk row at level `k` is
`(4096 >> k)` x `(256 >> k)` pixels, a whole number of block rows for every
`k` up to 6, so its blocks are one contiguous slice of level `k`, at offset
`chunk_row x level_len(4096 >> k, 256 >> k)` from the level's start. This is
why the tile is split into rows and not columns: a column's blocks would be
scattered across every block row of every level.

| Level | Chunk row | BC1 bytes per chunk row | Level |
|---|---|---|---|
| 0 | 4096 x 256 | 524,288 | 4096 x 4096 |
| 1 | 2048 x 128 | 131,072 | 2048 x 2048 |
| 2 | 1024 x 64 | 32,768 | 1024 x 1024 |
| 3 | 512 x 32 | 8,192 | 512 x 512 |
| 4 | 256 x 16 | 2,048 | 256 x 256 |
| 5 | 128 x 8 | 512 | 128 x 128 |
| 6 | 64 x 4 | 128 | 64 x 64 |

At level 6 a chunk row is one row of blocks. At level 7 it would be 32 x 2,
half a block row, so levels 7 to 12 (32 x 32 down to 1 x 1) are built from
the 64 x 64 level 6, gathered from the 16 chunk rows, exactly as the
whole-image chain builds them. `dds::CHUNK_ROW_LEVELS` (7) is the number of
levels built a chunk row at a time.

```text
  ChunkRowSource           level 0 (4096x4096)     level 1          ...  level 6 (64x64)
  fill(chunk_row) --+      +------------------+    +--------+            +--+
                    |      | chunk row 0      |    | row 0  |            |0 |
                    +----> | chunk row 1      |    | row 1  |            |1 |
   4096 x 256 RGBA         | ...              |    | ...    |            |..|  --> levels 7..12
   per chunk row           | chunk row 15     |    | row 15 |            |15|      (32x32 .. 1x1)
                           +------------------+    +--------+            +--+
   each chunk row: fill, compress into level 0's slice, downsample,
   compress into level 1's slice, ... down to level 6
```

### Why the bytes are identical

- The 2x2 box filter (`MipmapGenerator::downsample_box_2x`, linear light,
  #394, #467) computes output row `y` of level `k` from rows `2y` and `2y + 1`
  of level `k - 1`. A chunk row's height is even at levels 0 to 5, so no
  pair of source rows straddles two chunk rows. The chunk-row build calls
  the same row function on the same pixels (`downsample_box_2x_into`, the
  allocating form's bytes into a reused buffer).
- BC1 compresses each 4 x 4 block from its own 16 texels. A chunk row's
  height is a multiple of 4 at levels 0 to 6, so no block straddles two
  chunk rows, and none of these levels needs padding.
- Each level is compressed with the same compressor (`ImageCompressor`,
  through `compress_level_into`) in the same block order; levels 7 to 12 go
  through the same `compress_chain_into` as before, padding included for
  2 x 2 and 1 x 1.

So the file is the whole-image encode's file whatever the compressor, the
order in which chunk rows are built, or the number of helpers.

## Components

### `dds::chunk_row`

`dds` defines the source and never sees chunk or executor types:

```rust
pub trait ChunkRowSource: Send + Sync {
    /// Writes chunk row `chunk_row` (0 to 15, top to bottom) into `pixels`:
    /// 4096 x 256 RGBA texels, row-major, every byte written. Called once
    /// for each chunk row of a build, from any thread.
    fn fill(&self, chunk_row: u32, pixels: &mut [u8]);

    /// From here on, keeps what the chunk rows are filled from, so a second
    /// build can fill them again (#531): called before a tile is assembled
    /// for a GPU. The default does nothing.
    fn keep_for_rebuild(&self) {}
}
```

- `DdsEncoder::chunk_row_build(source, stop) -> Result<ChunkRowBuild,
  DdsError>` starts a build with the encoder's CPU compressor. It checks the
  format and level count, and allocates the file with its header, before
  any chunk row is filled.
- `ChunkRowBuild::helper()` makes a `ChunkRowHelper` (`Send + 'static`),
  made before the build runs.
- `ChunkRowBuild::run()` (blocking) is the owner: it takes chunk rows from a
  shared counter until none is left, builds each straight into the file,
  then places the rows its helpers built, then builds levels 7 to 12. It
  answers `Ok(ChunkRowOutcome::Built(BuiltTile { dds, fill, compress }))`,
  `Ok(ChunkRowOutcome::Stopped)`, or the compressor's error (also a
  helper's, or a helper gone with a chunk row unbuilt).
- `ChunkRowHelper::run()` (blocking) takes chunk rows from the same counter
  and builds each into a buffer of its own (a blocking closure is
  `'static`, so it cannot borrow the owner's file), sending each finished
  row, with its level 6 pixels, to the owner over a channel. The owner
  copies it into place, about 0.7 MB a row.
- `dds::assemble_canvas(source)` fills a 4096 x 4096 image from a source on
  the calling thread: the reference for tests, and the image the GPU route
  encodes.
- `CanvasAssembly` (#475) makes that image with helpers, for the GPU route:
  the owner and each `CanvasHelper` take chunk rows from the same hand-out as
  the build (`RowsToTake`: a row counter and the stop token) and decode each
  into its own part of one canvas, cut into its 16 chunk rows before any is
  filled and joined again when all are, without copying a pixel. It answers
  `CanvasOutcome::Assembled(AssembledCanvas { image, fill })`, byte for byte
  `assemble_canvas`'s, or `CanvasOutcome::Stopped`.

Each thread holds one chunk row at each of levels 0 to 6 (5,592,064 bytes),
allocated once and reused for every chunk row it takes (`RowScratch`).

The owner drains the finished rows its helpers have sent (`try_recv`) after
each chunk row it builds itself, and waits for the rest only when no chunk
row is left to take. A helper therefore holds about one finished row until
the owner takes it, and the owner sees a helper's error, or a closed
channel, within one chunk row. The stop token is passed explicitly in
`TileBuild::stop`; `dds` never reads the task context.

### `tasks::TileChunks`

The build task's chunks as a `ChunkRowSource`. It groups the downloaded
chunk bodies by chunk row; `fill` takes a row's bodies, decodes each with
`chunk_image::decode_into` into place, and drops them, so a tile's JPEG
bytes are freed a chunk row at a time. A chunk that failed to download is
magenta; one that arrived but is not a usable image is magenta and recorded
as rejected (#388). `TileChunks::rejected()` lists rejects row-major, the
order the whole-tile assembly found them in, whatever order the chunk rows
were filled in, so the chunk cache discards and the tile's completeness are
what they were.

### The encode port

The executor's encode port (`TextureEncoderAsync`) gains one method and one
query:

```rust
pub struct TileBuild {
    pub source: Arc<dyn ChunkRowSource>,
    pub helpers: Vec<ResourcePermit>, // lent CPU permits, one helper each
    pub stop: CancellationToken,      // the executor's shutdown token
}

fn encode_tile<X: BlockingExecutor>(self: &Arc<Self>, tile: TileBuild,
    cancel: &CancellationToken, blocking: &X)
    -> impl Future<Output = Result<Result<EncodedTile, TextureEncodeError>, ExecutorError>>;

fn uses_build_helpers(&self) -> bool; // default false
```

`EncodedTile` carries the file and the time spent decoding and encoding,
each summed over every thread that worked on the tile.

- The default `encode_tile` assembles the whole image on the blocking
  executor and hands it to `encode`, releasing any helpers at once. Every
  encoder that implements only `encode_blocking` keeps working unchanged.
- `DdsEncoder` with a scheduler, which every encoder the service builds
  has (the `ispc` and `software` ones on a scheduler with no GPU), asks it
  for the tile's unit first (`Scheduler::decide`, #475). The CPU route is
  the chunk-row build below. On the GPU route a prefetch tile first waits
  its turn to be assembled (at most four per GPU, holding only its JPEG
  chunks meanwhile); then the canvas is assembled with `CanvasAssembly`, the
  owner and one helper per lent permit driven together as the build's are,
  and the lent permits go back as soon as it is assembled, before the wait
  for an upload slot. The GPU's channel then claims a slot, writes level 0
  into it under the task's CPU permit and sends it (#486); the GPU builds its
  own mip chain from level 0, and an image it hands back, a slot refused, a
  write that fails, or a tile the CPU is by then expected to finish sooner is
  encoded on the CPU from the canvas (`DdsEncoder::encode`), the same bytes.
  A tile the GPU took and failed, or holds in a stuck worker (#529), is built
  again by the chunk-row build from the chunks kept for it (#531; see Memory).
  See [Compute Scheduling](compute-scheduling-design.md).
  `uses_build_helpers` is true for every `DdsEncoder`.
- `DdsEncoder` without a scheduler runs the
  chunk-row build: the owner on one blocking thread under the task's CPU
  permit, one helper per lent permit on threads of their own. The blocking executor starts a closure
  only when its future is first polled, so the owner and its helpers are
  driven together (`futures::join!`). `join!` also waits for a helper
  closure that has not started yet, so on a saturated blocking pool a
  finished tile can wait for a thread to run a helper that then finds no
  row left; the wait is bounded by the blocking pool's headroom, as one
  thread per CPU permit is already counted. `uses_build_helpers` is true.

### The build task

`BuildAndCacheDdsTask` takes its chunks out of the download task's output
(#444), wraps them in `TileChunks`, borrows helpers on the demand lane, and
calls `encode_tile`. After the build it discards rejected chunks from the
chunk cache, decides whether the tile is whole (`TileChunks::is_whole`:
every chunk the provider has imagery for downloaded and none rejected, #541),
and caches a whole tile.

## Borrowed CPU permits (#450)

- **Who borrows.** Only the demand lane's builds, up to
  `DEMAND_BUILD_HELPERS` (4) helpers, and only when the encoder uses them.
  In #450's measurement (Ryzen AI 9 HX 370), ISPC level 0 of a tile split
  into chunk rows took 21.4, 13.6, 8.7 and 6.8 ms on 1, 2, 4 and 8 threads:
  the gain flattens after four, and the copy of the helpers' rows and
  levels 7 to 12 stay on the owner. Measured on the textured test corpus:
  140.44 ms with no helper, 71.47, 54.25 and 37.30 ms with 1, 2 and 4, 3.8
  times faster than the owner alone and than the whole-image encode's
  143.00 ms. With every thread building tiles at once and no helper,
  the chunk-row build makes 126.0 tiles/s against the whole-image encode's
  114.5: it is not slower with every thread busy. Borrowing lends only
  permits idle at that moment, so a busy lane lends nothing; the saturated
  run does not measure the cost to tasks queued during a loan. The prefetch
  lane's factory lends none: prefetch is throughput work, and its tiles do
  not have X-Plane waiting.
- **How.** At the start of the build the task calls
  `TaskContext::try_borrow_cpu(4)`, which takes idle permits from its lane's
  CPU pool with `try_acquire`. It never waits, so a busy lane lends nothing
  and a build borrows only permits idle at that moment. It never takes more
  than the pool holds.
- **Accounting.** A borrowed permit is a real permit: the dashboard counts
  it as CPU in use, and the tokio blocking pool, capped at one thread per
  CPU and disk permit plus headroom (#227), has a thread for it.
- **Lifetime.** Each helper owns its permit and drops it when it finds no
  chunk row left, so permits return as the build winds down, before the
  owner's copy and levels 7 to 12. The owner drains the rows finished
  helpers have sent after each chunk row of its own (`try_recv`) and waits
  for the rest only when it has none left to build, so a helper holds about
  one finished row until the owner takes it, and a helper's error stops the
  owner within one row. Returning a permit does not wake the
  executor's dispatch loop; the build task's own completion, milliseconds
  later, does. A task already queued is not delayed by a loan, but a CPU task
  queued after it, or one whose permit is borrowed in the moment between a
  task finishing and the dispatcher handling it, may wait for a lent permit,
  at most until the borrowing build ends.
- **Memory.** A helper holds its own chunk row buffers (5.33 MiB) and one
  finished row (0.67 MiB) until the owner takes it.

## Cancellation

| Event | What happens |
|---|---|
| Job cancelled before the build starts | Not built; the task returns `Cancelled`. Nothing is paid for yet. |
| Job cancelled during the build (FUSE timeout, error policy) | The build finishes. A whole tile (`TileChunks::is_whole`, #541) is cached, then the task returns `Cancelled` (#385). |
| Executor shutdown during the build | The owner and every helper stop between chunk rows, finishing the row in hand. Nothing is cached; the task returns `Cancelled`. |
| GPU route, job cancelled before the GPU starts the tile | Not encoded (#422): a prefetch tile waiting its turn is never assembled, and a tile waiting for a slot or queued ends there. |
| GPU route, executor shutdown during the canvas assembly | The owner and every helper stop between chunk rows; nothing is sent or cached. |

The build task no longer checks the job's cancel between assembly and
encode: a build is about 70 ms against a 10 s generation timeout, and a
finished tile is worth caching. The executor cancels its shutdown token
before any job's token, so a build can stop for a shutdown while the job's
token is not yet cancelled; the task reads both (`is_cancelled()` or
`is_shutting_down()`) to report `Cancelled` rather than a failed encode.

## Errors

- A compressor error, on the owner or a helper, fails the build and the
  task (`Encoding failed: ...`).
- A helper that panics drops its end of the channel. The owner, waiting for
  that helper's rows, sees the channel close with a row missing and fails
  the build; it never waits forever. The panic is logged.
- A source never fails: an unusable chunk is magenta.

## Metrics

- `assembly_completed`: the time spent filling chunk rows (decoding),
  summed over every thread.
- `EncodeCompleted`'s duration: the time spent downsampling and compressing,
  summed over every thread.
- `encodes_active` counts builds, from the start of the build to its end,
  however it ends (`EncodeGuard`, #385).

Both totals are CPU time, not wall time: with helpers they can exceed the
build's elapsed time.

## Memory

| Held during a build | Whole-image encode | Chunk-row build |
|---|---|---|
| DDS file | 10.67 MiB | 10.67 MiB |
| Canvas | 64 MiB | none |
| Chunk rows, levels 0 to 6 | none | 5.33 MiB per thread |
| 64 x 64 level 6 | none | 16 KiB |
| Chunk JPEG bytes | until assembly ends | freed a chunk row at a time |

Measured with a counting allocator on the build's thread
(`tests/chunk_row_build_memory.rs`, 0 helpers): the chunk-row build peaks at
16.33 MiB (the 10.67 MiB file, 5.33 MiB of chunk rows and the 64 x 64
level 6 image with scratch), the whole-image encode (`DdsEncoder::encode` of
`assemble_canvas`) at 74.70 MiB (the 64 MiB canvas and the file), in debug
and release alike. The test's source holds no JPEG bytes, so neither figure
includes them: a real build also holds its tile's downloaded chunk bodies,
freed a chunk row at a time (not measured here). Each helper adds its
5.33 MiB and a finished row while lent.

On the GPU route the canvas is still built, as the GPU's input: 64 MiB
from its assembly until the tile ends (kept for a hand-back). Its chunks'
JPEG bytes are kept with it, not freed a chunk row at a time
(`ChunkRowSource::keep_for_rebuild`), so a tile the GPU fails is built
again by the chunk-row build (#531): about 1.6 MiB a tile, measured on a
real Apple Maps chunk cache. At most four
prefetch canvases per GPU wait for the worker (see
[Compute Scheduling](compute-scheduling-design.md#level-0-copied-by-the-caller-486)).

## Testing

- **Bytes**: the chunk-row build against the whole-image encode, byte for
  byte: synthetic sources with ISPC and the software compressor, full and
  shorter chains (2 x 2 and 1 x 1 included); the chunk corpus of #390 with
  failed downloads and rejected chunks; an all-magenta tile; 0, 1, 2 and 4
  helpers, with rows built by helpers before, after and alongside the
  owner.
- **Rejects**: identical list and order, whatever order chunk rows are
  filled in; completeness unchanged.
- **Memory**: a counting allocator measures a build's peak on its thread:
  at most 20 MiB, against at least 64 MiB for the whole-image encode.
- **Borrowing**: never more than asked or than the pool holds idle, never
  waiting, with the pool idle, contended and full; permits returned after
  the build; only the demand lane lends.
- **Cancellation and errors**: a stop between chunk rows on the owner and
  on helpers; a shutdown returns `Cancelled` and caches nothing; a job
  cancel still caches a complete tile; a panicking helper fails the build
  without hanging.
- **Timing** (ignored test, release): a lone tile's build with 0, 1, 2 and
  4 helpers against the whole-image encode, and tiles per second with every
  thread building, which must not fall.

## Out of scope

- Decoding chunk rows straight into the GPU's upload slot: the GPU route
  assembles the canvas, then writes it into the slot (#486), because a
  hand-back needs the image.
- Choosing between the CPU and a GPU per tile: the compute scheduler
  (#475, [Compute Scheduling](compute-scheduling-design.md)), which hands
  every tile it routes to the CPU to this build.
- Helpers on the prefetch lane.

## Related

- [DDS Implementation](dds-implementation.md): the encoder, the mip filter,
  DDS geometry
- [GPU Encoding](gpu-encoding-design.md): the GPU path
- [Job Executor Design](job-executor-design.md): resource pools, task
  context
- [Memory Telemetry](memory-telemetry.md): reading `encodes_active`
