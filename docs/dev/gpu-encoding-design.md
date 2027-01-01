# GPU-Accelerated DDS Encoding

This document describes XEarthLayer's GPU encoding pipeline for offloading BC1 DDS texture compression to a GPU via wgpu compute shaders.

## Motivation

CPU saturation (100% across all logical cores) at DSF boundaries during DDS texture encoding causes micro-stutters in X-Plane. The ISPC SIMD encoder improved throughput ~10x over the pure-Rust encoder, but CPU contention between XEarthLayer and X-Plane remains the bottleneck at DSF boundaries.

Many systems have an idle integrated GPU (e.g., AMD Radeon on Ryzen processors) that can handle DDS encoding, freeing CPU cores entirely. The primary benefit is **CPU freedom** -- encoding no longer competes with X-Plane for CPU time.

## Feature Gate

> **Note:** The `gpu-encode` feature flag was removed in v0.4.2. GPU encoding is now compiled unconditionally into every XEarthLayer binary. Select it at runtime via `texture.compressor = gpu` or `auto`; no special build flags are required.

The worker runs one of two BC1 kernels, a `Bc1Kernel`: `BlockCompression`, the `block_compression` crate's BC1 (the ISPC kernel ported to WGSL), or `FitRefine`, XEarthLayer's own compute shader `dds/gpu_bc1.wgsl` (#484, see "The BC1 kernel"). Both stay because neither wins on every driver: each GPU's start trial keeps the faster (#475).

## Configuration

The compressor in `[texture]`, the GPUs in `[gpu]` (#487):

```ini
[texture]
compressor = ispc    # software | ispc | gpu | auto

[gpu]
xplane_device =      # the GPU X-Plane renders with; empty: assumed
devices = auto       # or a comma-separated list
```

- `compressor` (default: `ispc`) selects the backend. `auto` sends each tile
  to the unit expected to finish it first, the CPU or one of the GPUs (see
  [Compute Scheduling](compute-scheduling-design.md)). `gpu` sends every tile
  to a GPU, the CPU taking one only after a GPU failure, through the queue-age
  valve, for a demand tile waiting behind a late one (#529), or to build again
  a tile the GPU failed (#531). Each GPU `gpu.devices` selects is a unit with its own worker,
  channels and health.
- `xplane_device` (default: empty) is the GPU X-Plane renders with:
  `integrated` or `discrete` (`wgpu::AdapterInfo::device_type`), a `pci:`
  address, or a name, matched case-insensitively against
  `AdapterInfo::name`, the exact name before every name that contains it.
  Empty, it is assumed: the discrete GPUs, else the integrated GPUs, else
  every real adapter.
- `devices` (default: `auto`) is every GPU but X-Plane's, or a
  comma-separated list with the same matching rules. A list never selects
  X-Plane's GPU through `integrated` or `discrete`; naming it selects it,
  with #203's warning. `gpu` falls back on X-Plane's GPU, warned, when the
  list selects no other.
- `texture.gpu_device` moved to `gpu.devices` in 0.5.2 (`MOVED_KEYS`): the
  parser reads the old setting as the new one, and `config upgrade` moves
  it. An old value holding a comma cannot be one entry of a list, so it is
  dropped and `gpu.devices` keeps its default.
- A Mac has no `[gpu]` section: its one GPU renders X-Plane. `auto` encodes
  on the CPU there, and `gpu` on that one GPU, with #203's warning.

**GPU identity (#487).** X-Plane's GPU is the set of adapters
`xplane_device` could mean (`XplaneGpu`), never a guess at one: a keyword
with two GPUs of its kind, or a name two GPUs share, means both, and `auto`
leaves each alone. A `gpu.devices` entry that matches several adapters takes
the first outside that set. A `pci:` selector names one adapter by its PCI
address, `pci:0000:01:00.0` as wgpu reports it or `pci:01:00.0` as `lspci`
prints it; both forms are checked when the configuration is read and by
`config set`. `gpu-detect` keeps one adapter per card (vendor, device and PCI
address), so a card two Vulkan drivers report (amdvlk and RADV) is one
adapter. `xearthlayer config gpu` asks the wizard's GPU question and saves the
answer; the wizard and `config gpu` write `pci:` for a GPU whose name another
GPU shares. See
[Compute Scheduling](compute-scheduling-design.md#gpu-identity-extension-decided-2026-12-16).

### Error Behaviour

The GPU settings are checked at startup by the `gpu-detect` and
`gpu-selection` preflight checks ([Preflight Checks](preflight-design.md)),
before anything is mounted:
1. An entry of `gpu.devices` that matches no GPU stops `gpu` (listing the
   adapters); `auto` logs it and carries on.
2. Under `gpu`, no GPU at all stops the run.
3. Two entries that resolve to one adapter stop the run.

A planned GPU whose device or worker cannot be started stops `gpu`; `auto`
leaves it out with a warning.

A GPU that fails once XEarthLayer is running is not fatal: for the rest of
the session no tile goes to it, its tiles go to the GPUs still healthy or to
the CPU, and every tile it still holds is encoded on the CPU with ISPC (#420).
See [Failure and Fallback](#failure-and-fallback-420).

## Architecture

### Encoder and GPU Channel

The CPU backends share one trait:

```rust
/// Single-level compression (CPU backends)
pub trait ImageCompressor: Send + Sync {
    fn compress(&self, image: &RgbaImage, format: DdsFormat) -> Result<Vec<u8>, DdsError>;
    // In place, into a slice of exactly the level's length (#393); the
    // default compresses and copies
    fn compress_into(&self, image: &RgbaImage, format: DdsFormat, out: &mut [u8])
        -> Result<(), DdsError>;
    fn name(&self) -> &str;
}
```

`SoftwareCompressor` and `IspcCompressor` implement it. A GPU is not a
compressor behind a trait: a tile routed to a GPU goes through that unit's
channel, `GpuEncoderChannel`, in one operation:

```rust
impl GpuEncoderChannel {
    // Claim an upload slot, write level 0 through `blocking`, seal, send,
    // await, and claim again for a tile that yielded its slot (#486)
    pub async fn send_tile<B: BlockingWork>(
        &self,
        tile: TileForGpu, // image, format, mipmap_count, output, reservation, in_depth
        cancel: &CancellationToken,
        blocking: &B,     // the caller's blocking executor, under its CPU permit
    ) -> Result<Result<TileEnd, DdsError>, B::Error>;
}

/// How a tile handed to a GPU ended
pub enum TileEnd {
    Encoded(Vec<u8>),                      // the file it was given, every level filled
    Cpu { image: RgbaImage, why: CpuWhy }, // the CPU encodes it: Sooner (moved at the send)
                                           // or HandedBack(reason) (#420)
    Cancelled,                             // the job was cancelled before the GPU started it (#422)
    Rebuild { why: String },               // the GPU took it and lost its image: built again from its chunks (#531)
    CancelledAfterStart { why: String },   // the same, its job cancelled by then: not built again (#531)
}
```

`send_tile` owns what a tile is counted as, once: its place in the queue
depth (from its first wait on the GPU to its end), the cancel rule (a job
cancelled before the GPU starts its tile ends the tile wherever it waits; a
tile the GPU does not take is the CPU's unless its job is cancelled by then)
and the lane's counters. A `TileEnd::Cpu` is encoded by the caller with
ISPC, which the service names explicitly, so the bytes are exactly those
`texture.compressor = ispc` writes.

The `format` parameter is the extension point for future formats. Only BC1 is implemented: every backend rejects any other format with `DdsError::UnsupportedFormat`, and `GpuEncoderChannel` does so before the request is sent to the worker, so the worker maps BC1 only. See [Supported formats](dds-implementation.md#supported-formats).

`DdsEncoder` holds the CPU compressor and, in the service, the scheduler and
its lane (#445, #475):

```rust
pub struct DdsEncoder {
    format: DdsFormat,
    mipmap_count: Option<usize>,
    cpu: Arc<dyn ImageCompressor>,                // always set; encodes what a GPU does not take
    scheduled: Option<(Arc<ComputeUnits>, GpuLane)>, // the session's compute units and this encoder's lane
}
```

- `encode`: the whole encode on the calling thread with `cpu`, through the
  fused `MipmapStream` loop (borrow each level, compress it into its slice of
  the file, build the next over it)
- `chunk_row_build`: the CPU route, a chunk row at a time
- `encode_on_gpu(channel, ticket, ...)`: the check at the send, then
  `send_tile` on the channel the caller passes, the one the registry gives
  for the ticket (`ComputeUnits::channel`); it gives the tile its level count
  and its exactly sized file, and checks the file the GPU returns

`DdsEncoder` is also the executor's encode port: `TextureEncoderAsync` is implemented on it in `executor/adapters/dds_encoder.rs` (#446). With a scheduler, `encode_tile` asks it where the tile goes: the CPU route is the chunk-row build, and the GPU route (a prefetch tile first waiting its turn, `ComputeUnits::wait_to_assemble`) assembles the canvas with the lent helpers and calls `encode_on_gpu` with the ticket's channel, encoding a `TileEnd::Cpu` with `encode` on the task's blocking executor. See [Encoder layers](dds-implementation.md#encoder-layers).

### Channel-Based GPU Worker

Rather than wrapping the GPU compressor in a `Mutex` (which serializes all GPU work), a dedicated worker thread receives requests via an `mpsc` channel:

```
                                             for each GPU unit:
demand lane   BuildAndCacheDds ──► demand channel (one per slot)   ──┐
                                                                     ├─► its GPU worker (thread xel-gpu-encoder)
prefetch lane BuildAndCacheDds ──► prefetch channel (one per slot) ──┘   demand first
```

**One worker per GPU unit (#475).** Each GPU `gpu.devices` selects has its
own worker, channels, upload slots and health. Each channel holds one
request per upload slot (`UploadSlots::count`, two): a request is sent
holding its slot, so a send never finds its channel full, and a caller's
wait is for a slot, not for room in a channel. A send that did find one
full would hand the tile back as `the GPU's channel was full`
(`CHANNEL_FULL`), a defensive path, counted `fallback`, the health
untouched. Channels without slots (the tests' processors) hold
`CHANNEL_CAPACITY` (32) requests, which their senders wait on.

**Two lanes, one GPU (#421).** Each executor lane has its own encoder and,
on each unit, its own channel (`GpuEncoderChannels`, `gpu_lanes`); the
scheduler's ticket gives an encoder the channel of its own lane. The worker
takes from the demand channel whenever it is free and from the prefetch
channel only when the demand channel is empty and no demand tile is coming
(`next_take`, a pure function of the two queues' states and the slots'
`LaneState`: while a demand caller waits for a slot or holds one the worker
has not begun, it holds rather than begin a prefetch tile). The tile in
progress is never preempted, so a demand tile waits behind at most one
prefetch tile.
The queue-age valve and the hand-back behind a late tile apply to the demand
lane only (`GpuLane::has_deadline`); hand-back after a GPU failure and the drain
cover both. See the adaptive prefetch design, "What the lanes share".

**Awaited, with the job's cancellation (#422).** `BuildAndCacheDdsTask` awaits
the GPU reply (`GpuEncoderChannel::send_tile`) instead of parking a blocking
thread in `blocking_send`/`blocking_recv`, so a tile waiting for the GPU holds
its CPU permit but no blocking-pool thread (the write of level 0 alone runs on
one). Each request carries its
job's cancellation token. Worker and caller race for a request through a claim
(`RequestClaim`, decided by `admit`): a tile not yet started when its job is
cancelled is skipped by the worker and its caller returns `Cancelled` at once;
a started tile is finished and cached, as #385 keeps whole tiles (never under
executor shutdown). An image handed back to the CPU is encoded with ISPC as
blocking work under the task's CPU permit; one handed back to a cancelled job is
not encoded and counts as cancelled. A caller that leaves a queued prefetch
request (its job cancelled, its future dropped) frees the request's slot at
once, and the worker takes the request only to drop it.

**Kept resources, output in place, no idle poll (#423).** The worker keeps its
GPU resources (textures, output and readback buffers) across tiles, keyed by size
and format, and discards them after any failed tile (`AfterTile`), so a late or
failed tile never poisons the next ones: a readback buffer left mid-map by a
timed-out poll made every later submit fail before this. `DdsEncoder` allocates
the DDS file once at its exact size and moves it through the request
(`GpuEncodeRequest::output`); the worker writes each level into its slice, so an
encoded tile is one allocation with no copy behind the header, as on the CPU path
since #393. When both channels are empty the worker blocks until a request, a
shutdown or a GPU failure (`SharedGpuHealth::failed()`) wakes it: there is no
poll interval. It runs on its own named thread (`WORKER_THREAD`,
`xel-gpu-encoder`) behind a `GpuWorkerHandle`, which the service stops at
shutdown; a stop ends the worker after the tile in progress.

**Message type:**

```rust
struct GpuEncodeRequest {
    image: RgbaImage,       // source image, moved (not cloned)
    format: DdsFormat,
    mipmap_count: usize,
    sent_at: Instant,       // the caller's slot claim (#486), or its send without slots: start of the queue wait
    output: Vec<u8>,        // the DDS file at its exact size, header written, levels to fill (#423)
    // plus the lane, the job's cancellation token and the claim (#421, #422),
    // and the oneshot the GpuEncodeReply (result and GpuTileTiming) comes back on
}
```

**The loop and the tile work are apart (#419).** The worker loop
(`run_worker_loop`, started on its own thread by `try_spawn_unit_worker`,
private to the module) runs the loop (receive, shutdown, `catch_unwind`, drain,
reply, timing) around any `TileProcessor`, whose one method encodes one tile
and fills the tile's stage times. `WgpuTileProcessor` (device, queue, the mip
and BC1 pipelines) is the production processor; the service starts the loop
with it for each GPU unit through `start_gpu_unit`, which gives the loop the
unit's load, its upload slots and its start trial. Default tests run
`run_worker_loop` on the test's own thread over queues they fill
beforehand, with processors that panic, fail or record their order on a clock
the test moves, so the loop's failure handling, shutdown and drain are tested
without a GPU and without a thread. Tests that start a worker on its own
thread (`spawn_tile_worker_with_clock`) and wait for it are system tests
(`make test-system`).

**One tile, one submission (#424).** The worker no longer builds mip levels on
the CPU or uploads them. For each tile it:
1. has level 0 in a persistently mapped upload buffer kept with the
   tile's resources (`write_level0`: one copy of 64 MiB for a 4096 tile, no
   per-call staging), padded to whole blocks as the CPU pads it; since #486
   the caller writes it there (see Level 0 from the caller);
2. records, in one command encoder: the copy of level 0 into its texture, one
   mip pass (`dds/gpu_mips.rs`, `gpu_mips.wgsl`) that writes every lower level
   into `Rgba8Unorm` write-only storage textures, one BC1 pass with the
   worker's `Bc1Kernel` (`dds/gpu_bc1.rs`: `block_compression` given every
   level, or `gpu_bc1.wgsl` with one dispatch per level; each level at its
   offset in the payload), the copy into the readback buffer and the timer resolve;
3. submits once, polls once, maps once and copies the payload into its slice
   of the DDS file (#423's in-place output).

The mip shader is byte-identical to `downsample_box_2x` at every level,
padding included (#394's round half to even, odd sizes truncated as on the
CPU), checked on both GPUs for 4096 tiles and odd and sub-block sizes. Its
filter follows the CPU chain's (`MipmapGenerator::FILTER`, `MipFilter`), so
the two paths change together: linear light since #467, with the CPU chain's
own tables; the stored-value filter it replaced stays as a tested shader
variant nothing wires. The shader's uniform buffers are
written through the queue, never mapped at creation, so rebuilding resources
on a destroyed device fails tiles (and #420 fails the GPU) rather than
panicking.

**Two tiles in flight (#425).** The worker drives a `PipelinedProcessor`
(`begin`, `finish`, `abandon`, `DEPTH`); every older `TileProcessor` is depth
1. `WgpuTileProcessor` has two resource sets (`free_set`: the first free one,
so serial work only ever builds one). While the GPU runs tile A, the worker
begins tile B (writes its level 0, records and submits it), then finishes A.
`next_begin` decides, as a pure function of the depth, the lanes of the
tiles begun, the two queues and whether a demand tile is coming: it begins
another tile only if one is already queued (demand first), never past the
depth, **never two prefetch tiles at once**, and no prefetch tile while a
demand tile is coming, so a demand tile still waits behind at most one
prefetch tile (#421). With nothing queued, A is finished at once: a finished
tile is never held back. Prefetch bursts gain the overlap too: the next
prefetch tile's level 0 is written into the other slot while one is on the
GPU, and the worker begins it as soon as that one finishes.
Begun tiles keep their image (64 MiB each, at most two) until finished, so
#420's rules apply per tile in flight: each is judged by its own time,
from when it becomes the oldest tile in flight (`judged_from(taken,
ahead_finished)`, the later of when it was taken and when the tile ahead
finished), so the tile ahead's time never counts against it and a backlog of
in-time tiles stays in time, exactly as when tiles ran one at a time; a late tile hands back a demand tile begun behind it (and the
demand queue) but finishes a prefetch one; a GPU failure, a panic, or a device lost
from outside while tiles are begun hands back every tile not yet finishing,
with its image; a failed or abandoned tile discards only its own set
(`AfterTile`); a shutdown finishes every begun tile, then fails the queue.
`plan_tile` refuses a chain that does not fill its payload before any GPU
work.

**GPU resource reuse:** each resource set (level textures, mip storage
textures, the mapped upload buffer, output and readback buffers, the kernel
timer) is kept across tiles of the same size and format and dropped after a
failed tile (#423). For a 4096 tile a set is about 171 MiB (a 64 MiB upload
buffer, 85.3 MiB of level textures, two 10.67 MiB output and readback
buffers); both sets are about 341 MiB, kept for the session once created
(system memory on an integrated GPU), against about 107 MiB before #424. They
are deliberately not released when the worker goes idle: re-creating a set
costs about 11 ms, which cut bursts of two tiles from about 115 to about 71
tiles/s on both GPUs measured, and the memory is small beside a typical
session's. With upload slots (below) both sets are made before the first
tile.

**Level 0 from the caller (#486).** A service GPU unit's processor is built
`with_upload_slots`: `UploadSlots` (`dds/gpu_upload.rs`) has a slot per
resource set, its persistently mapped upload buffer. After the start trial
the worker makes both sets and publishes them, mapped (`publish_slots`).
A caller whose tile is routed to the GPU claims a slot (inside `send_tile`,
for the channel's own lane: demand first), writes level 0 into it on its own blocking
thread under its CPU permit (`SlotClaim::write`), seals it
(`SlotClaim::seal`) and sends the request with the claim. A prefetch caller
claims only while no slot is held for a prefetch tile not begun, the unit
has no demand tile and no void claim is queued: one prefetch tile written
ahead, no more, and demand sees none of it, because a demand caller that
finds no free slot takes that prefetch tile's slot (at once if it is sent,
before its write if the write has not started, at its seal otherwise). The
prefetch tile is then answered `Yielded` by the worker when it is between
tiles, or refused at its seal, and claims again, keeping its reservation and
its image; it is counted `yielded`. The worker takes the slot over with the
tile (`PipelinedProcessor::begin_written`, after `SlotClaim::secure`) and
publishes it again once the tile is finished and the buffer mapped again; a
set that is not mapped in time, or was dropped after a failed tile, is made
again, and one that cannot be made again fails the GPU. A claim dropped
unused (the tile went to the CPU, its job was cancelled) frees the slot at
once. Once the slots are out, `begin` without a slot is refused. The wait for
a slot is the tile's wait for the GPU: the queue-age valve judges it when the
caller's turn for a slot comes (`ClaimRefused::WaitedOut`, before it writes
64 MiB) and again when the worker takes its request. A slot that cannot be
written fails the GPU and the tile goes to the CPU. The slots close whenever
the worker ends, and a failed GPU publishes no slot again. The rules are in
[Compute Scheduling](compute-scheduling-design.md#level-0-copied-by-the-caller-486).

**A caller's write and a lost device.** A caller writes through a mapped
view of a wgpu buffer, and wgpu frees every buffer of a device that is lost
or destroyed, mapped or not, in the first poll or submit that finds the
device idle (wgpu-core 30, `Device::maintain`, `release_gpu_resources`): a
view handed out before that is left dangling, and a copy through it faults.
No caller is writing when that can happen, by three facts the code keeps:

- Once a unit serves, only its worker's thread calls its device. A device is
  lost only inside such a call (a driver error), and the device-lost
  callback fails the GPU before the call returns.
- After that the worker calls the device again only to finish a tile already
  in flight when another tile's begin lost it. Two tiles are then begun, so
  both slots are the worker's.
- XEarthLayer never calls `Device::destroy`, which marks a device lost
  without telling anyone until that poll.

So nothing but the worker may poll or submit on a unit's device, and nothing
may destroy one, while a caller can hold a slot. The hardware suite's
device-loss test does destroy its device from another thread, to see what a
dead device does to a burst; it keeps its callers from writing from the
destroy until the buffers are freed or the worker has ended
(`device_destroyed_mid_burst_ends_in_fallback_encodes`). Without that it
faulted two runs in six on an RTX 5090, in a caller's copy of level 0, and
never on a slower integrated GPU.

### Shared Resource Factory

`create_gpu_device(adapter, health)` creates a `wgpu::Device` and `wgpu::Queue` on an adapter the caller already holds and registers the device's lost callback and error handler; the service calls it on each planned GPU's `GpuInventory::handle`, so it never enumerates (#475), and the hardware test suites start a GPU unit the same way, choosing their adapter by the inventory's rules (`tests/support/gpu_adapter.rs`, `tests/support/gpu_unit.rs`). The worker builds its mip pipeline (`MipPipeline`) and its BC1 kernel (`Bc1Encoder`: `block_compression`'s `GpuBlockCompressor` or `Bc1Pipeline`, by `Bc1Kernel`) from them. The setup wizard and `xearthlayer diagnostics` read the adapters the `gpu-detect` preflight check enumerated.

### Hardening

- `map_async` errors propagated via `std::sync::mpsc` (not silently ignored)
- Worker panic recovery via `catch_unwind`: the tile in progress is lost to
  the GPU and built again on the CPU from its chunks (#531), the GPU turns
  Failed, and every queued image is handed back (see below)
- `device.set_device_lost_callback()` registered for device loss. wgpu never
  reports device loss to `on_uncaptured_error` (it returns early for
  `DeviceLost`), so that handler only logs validation and out-of-memory errors
- Structured tracing on buffer lifecycle and error paths

### Failure and Fallback (#420)

`SharedGpuHealth` (`dds/gpu_health.rs`) starts Healthy and turns Failed once,
for good, keeping the first reason. There is no respawn: once failed, the GPU
stays off for the session. It turns Failed on:

- **A panic** the worker loop caught.
- **A lost device**, reported by the device-lost callback with
  `DeviceLostReason::Unknown` (a driver reset or fault). `Destroyed` follows
  only an explicit `Device::destroy` and does not fail the health by itself.
- **Three misses in a row** (`HangRule`: `TILE_DEADLINE` 2 s,
  `MISSES_BEFORE_FAILED` 3). A miss is a tile that takes longer than the
  deadline from when it becomes the oldest tile in flight (`judged_from`),
  or a tile that fails before it. A
  tile that succeeds in time resets the count. Failed tiles count because a
  destroyed Vulkan device under wgpu 30 makes every later tile fail at once,
  with no panic and no stall; counting only slow tiles left such a GPU
  "healthy" with every tile failing. One failure alone changes nothing.
  Three out-of-memory failures in a row (a host short of VRAM) also turn it
  Failed, and ISPC is then the better encoder there anyway.
- **A worker gone without a shutdown:** a send the channel refuses while the
  worker's shutdown token is not cancelled.
- **A tile stuck in flight (#529):** the GPU's oldest tile in flight has run
  `STUCK_AFTER` (6 s), whether or not the worker ever comes back. See below.

The first failure logs one WARN, `GPU encoder failed, encoding on CPU (ISPC)
for the rest of the session`, with the reason. The dashboard's Processors pane
keeps the GPU's line, in red, with the reason, and the Status pane's Encoding
line counts the failed GPUs (#475).

From then on the scheduler routes no tile to that GPU: its tiles go to the
GPUs still healthy, or to the CPU, and a send that finds the GPU failed hands
the tile back without sending. Callers waiting for a slot are refused (the
slots close), prefetch tiles waiting their turn to be assembled take the CPU
route, and images already queued are **handed back** to their callers
(`TileEnd::Cpu`, `CpuWhy::HandedBack`) and encoded on ISPC, not failed: a GPU
failure costs at most the tile in progress, and tiles keep arriving.

**A tile the GPU fails is built again from its chunks (#531).** A tile the
GPU took and failed (an error from its submission, its readback or
validation, in time or late, or a panic in the worker) has lost its image:
the worker moved it into the processor's `finish`. Its channel ends it
`TileEnd::Rebuild { why }`, counted `fallback` (no longer `failed`) and
recorded `CpuFallback` against that GPU, and the encode port builds it again
on the CPU with the chunk-row build, so the file is byte for byte ISPC's and
X-Plane never gets the magenta placeholder for it. The GPU's health is judged
as before: the failure is one of `HangRule`'s misses, and the third in a row
still fails the GPU. The cancel rule is the one every tile the CPU takes over
follows: a job already cancelled is not built again (#385). Its tile ends
`TileEnd::CancelledAfterStart`, counted `cancelled`, and the port reports it
as not built again because its job was cancelled after the GPU took it,
never as skipped before it started. The executor's shutdown stops the build
between chunk rows. Only
a tile failed with the worker's shutdown (#464) and a reply the worker
dropped unanswered still fail.

What makes it cheap: before the canvas is assembled the encode port holds the
tile's chunks (`TileBuild::source`). It keeps a clone of that `Arc` and asks
the source to keep its bodies (`ChunkRowSource::keep_for_rebuild`;
`TileChunks` otherwise frees each chunk row's JPEG bytes as the row is
decoded), so the rebuild needs no second canvas and no download. The cost is
memory: a GPU tile's JPEG bytes are held from its assembly to its end
instead of being freed during the assembly. Measured on a real chunk cache
(20,000 Apple Maps chunks, mean 6.6 KB) that is about 1.6 MiB a tile; Bing
and GO2 chunks are of the same order. The tiles that hold them are the ones
that also hold a 64 MiB canvas: per GPU at most `PREFETCH_ASSEMBLY_AHEAD` (4)
prefetch tiles plus the one in flight, and the demand tiles on their way,
each under a demand CPU permit. So the chunks add about 2.5% to what those
tiles already hold, about 8 MiB per GPU for prefetch. A CPU tile is
unchanged: its chunks are still freed a chunk row at a time. The rebuild has
no helpers (the permits lent to the assembly went back once the canvas was
made): one thread, about 140 ms for a 4096 tile in release, well within the
FUSE timeout.

**The queue-age safety valve.** A demand tile that has waited longer than
the deadline for the GPU (from its first ask for an upload slot) is handed
back instead of processed (`HangRule::waited_out`): when its turn for a slot
comes, before it writes level 0, and when the worker takes its request. It
is not a miss and never fails the GPU. A slow but never-late GPU with a
backlog would otherwise make the last caller wait the backlog times the tile
time, past the FUSE timeout; with the valve no caller waits much longer than
the deadline plus one tile. `HangRule` is the one place the threshold lives.

**Draining.** At shutdown and after a failure the worker closes its queue,
then reads it with `blocking_recv` until no sender holds a slot (`drain()`,
#464; reported and first fixed by @mmaechtel in #459). `try_recv` missed a
request whose sender had reserved its slot just before the close, and that
caller waited forever with a blocking thread and a CPU permit. Every request
is answered exactly once: processed, handed back, or, at shutdown, failed
with `GPU worker shut down`.

**A GPU stuck in a driver call (#529).** Every rule above is applied by the
worker when the processor returns a tile. A driver call that never returns
(a fence never signalled, a poll that never completes) leaves the worker
inside it: the GPU stayed healthy, kept being chosen, and every caller
waiting for it, the stuck tile's, the requests queued behind it and the
callers waiting for an upload slot, waited until X-Plane gave up and showed
magenta. So the stuck rule is applied from outside the worker:

- The unit's load records when its oldest tile in flight became the oldest
  (`GpuUnitLoad::oldest_in_flight_since`, published by the worker in
  `set_in_flight`, from before the processor's `begin` so a begin that never
  returns counts too), on the worker's clock. It runs from the tile's begin
  or the finish of the tile ahead of it, as the deadline does.
- The rule is one statement in `dds::compute` (`is_stuck`, applied by
  `ScheduledGpu::fail_if_stuck`): stuck once that tile has run
  `STUCK_AFTER`, 6 s, three times `TILE_DEADLINE` (asserted where both
  live), 4 s inside the default 10 s generation timeout for the CPU build
  that follows (asserted on the default only: `generation.timeout` is a
  setting, and the FUSE deadline runs from the request, before the
  download, so a tile that downloaded slowly has less).
- It is stricter than `HangRule`, on purpose. Three misses in a row fail a
  GPU there, and a tile in time resets the count, so one 6 s stall in a
  GPU that then carried on used to cost one miss. Now one tile in flight
  past 6 s fails the GPU for the session, whether it would have finished
  or not: from outside the worker, a long call that will return cannot be
  told from one that never will. The costs are lopsided: a GPU wrongly
  failed costs the session's GPU encoding, with every tile still encoded
  on the CPU; a stuck GPU kept costs magenta tiles and every tile routed to
  it later. A working GPU takes tens of milliseconds a tile, so one tile
  three deadlines long is far outside it. The threshold is for the owner
  to revisit with field data.
- It is applied by every decision and check at the send (`Scheduler`), by
  the dashboard's snapshot, and by the unit's watch thread
  (`xel-gpu-watch`, every `WATCH_EVERY`, 250 ms), so a GPU no tile reaches
  any more is found too. The watch thread ends with the worker or once
  the GPU is stuck.
- The demand tiles behind a late tile do not wait for the 6 s. A demand
  caller whose request the worker has not begun, queued in the channel or
  waiting for an upload slot, leaves for the CPU once its own wait (from
  its first ask) is past `TILE_DEADLINE` while its GPU's oldest tile in
  flight has run `TILE_DEADLINE` or more (`HangRule::behind_a_late_tile`,
  the queue-age valve on the caller's side, made of `waited_out` and
  `is_late`). The watch thread wakes the unit's waiting callers every
  `WATCH_EVERY` while tiles are in flight (`GpuUnitLoad::wake_watchers`),
  and each looks again. A queued caller leaves as a cancel leaves
  (`Queued::leave`; a request the worker has begun meanwhile is waited
  for) and ends `TileEnd::Rebuild`; a caller waiting for a slot is
  refused (`SlotOutcome::WaitedOut`) and keeps its image. Each is counted
  `fallback`, as the worker's valve counts its hand-back, and the GPU is
  not failed. Prefetch has no deadline and waits.
- A stuck GPU is failed as #420's failures are (one WARN, the Processors
  line red with `GPU stuck: a tile in flight for ... ms`, nothing routed to
  it again), and its health's stuck latch (`SharedGpuHealth::fail_stuck`,
  `stuck()`, awaitable without a runtime, as the hardware suites call the
  channel under `pollster`) tells every caller still waiting to stop:
  - a caller whose request is in the channel or in flight leaves it
    (`Queued::leave`, so a request not yet begun is abandoned and a
    prefetch slot freed as a cancel frees it) and ends `TileEnd::Rebuild`:
    its image is the worker's, and it is built again from its chunks
    (#531);
  - a caller waiting for an upload slot is refused (it waits on any
    failure of the GPU, since a stuck worker never closes the slots) and
    keeps its image, `TileEnd::Cpu`;
  - a prefetch tile waiting its turn to be assembled takes the chunk-row
    build, as on any failure.
  Each is counted once, `fallback`, by the cancel rule: a job cancelled
  before the GPU began its tile ends `Cancelled`, one cancelled after ends
  `CancelledAfterStart` (not built again, and reported so), both counted
  `cancelled`.
- The worker, if its call ever returns, answers callers that have gone
  (the replies are dropped unread), hands back what is left in its queue,
  closes the slots and ends `LoopEnd::Stuck`, before any shutdown check;
  or, when the late tile is the third miss in a row, `finish_oldest` ends
  the loop first with `LoopEnd::Missed { hung: true }`. Either way the
  processor is leaked, as for a hang: `run_worker_loop` leaks it whenever
  the GPU is stuck, whatever ended the loop (`ending_of`), and
  `fail_stuck` marks the GPU stuck before it fails the health, so a worker
  that saw the failure as a lost device a moment before still leaks it. Slots, reservations and the queue
  depth come back to idle then; until then a stuck GPU holds its two upload
  slots and the canvases of the requests in them (at most two, 128 MiB),
  which is what a stuck driver call costs.
- A shutdown with a stuck worker is bounded by `GPU_WORKER_STOP` (5 s), as
  before: the handle leaves the thread to the process exit.

**A hung GPU is leaked, not dropped.** wgpu-core's `Queue::drop` waits for the
device to go idle with no timeout, and panics outside `catch_unwind` on an
error other than device loss. So when the GPU fails by a hang or a panic, the
worker leaks its processor (`std::mem::forget`) instead of dropping it, and
XEarthLayer can still exit. A clean shutdown, a lost device and tiles that
failed in time drop it normally; a GPU found stuck (#529) is leaked.

### Routing (#475)

The one-slot demand channel of #502 is gone. With `auto` the compute
scheduler (`dds::compute`) decides each tile's unit before the tile is
assembled, from each GPU's measured `L`, `H` and `P` and the CPU's `C`: a GPU
takes a demand tile when its expected finish, `L + H + P x ahead`, beats `C`,
and a prefetch tile whenever one is ready. With `gpu` every tile goes to a
GPU and waits for an upload slot. A GPU's channels hold one request per slot
in both modes. See [Compute Scheduling](compute-scheduling-design.md).

What #502 measured, which led to the routing:

Why #502 chose one slot. Its rule was GPU first: a demand tile went to the
GPU when the GPU could take it soon, and to a CPU core only when it would have
to queue. With the channel of 32 a burst queued behind the GPU while the cores
were idle. One demand request could wait for the worker, so the worker found
its next tile when one finished; further demand tiles went to ISPC for as long
as that slot was taken.

Measured on 2026-11-30 on a Ryzen 7 9800X3D (8 cores) with its 2-CU integrated
Radeon, loading a scene of 2,957 tiles with a warm chunk cache, XEarthLayer
not pinned to cores, one run per variant and chain, on a build that also had
#495 and #496's BC1 kernel:

| | `gpu`, channel of 32 | `gpu`, channel of 1 | `ispc` |
|---|---|---|---|
| FUSE latency p50 | 319 to 322 ms | 161 to 171 ms | 162 to 171 ms |
| Wait before the GPU p50 | about 200 ms | about 10 ms | - |
| Demand tiles the GPU took | all | 47 to 50% | none |

In a later run with a cold chunk cache (2026-12-02, XEarthLayer pinned to
four cores), where the downloads set the pace, the GPU took 95% of the demand
tiles.

In the calibration's bursts this iGPU finishes a tile every 31.5 ms with the
`block_compression` kernel (31.7 tiles/s) and every 20.6 ms with #496's
(48.5 tiles/s), against about 38 ms for one ISPC thread. A queueing model fed
with the #496 rate (rough: it meets the measurement only approximately) gave
much the same burst throughput for limits of two to four demand tiles on or
waiting for the GPU. The median wait before the GPU rose with the limit: 0 to
11 ms at three, 5 to 33 ms at four and 22 to 71 ms at six, where it can exceed
what an idle ISPC thread needs for the whole tile. In the model's cruise, with
demand at 1 to 5 tiles/s beside prefetch, a limit of three left 99.9 to 100%
of the demand tiles on the GPU.

### Stage Timing and Queue Depth (#419)

Each tile's `GpuTileTiming` comes back in its `GpuEncodeReply`:

| Stage | What it covers |
|---|---|
| `queue_wait` | From the caller's ask for an upload slot (#486; without slots, its send) to the worker taking the request: the wait for a slot and the caller's level-0 write included. An idle worker blocks on its channels and wakes for a request (#423): there is no poll interval |
| `upload` | Creating the tile's resources when needed, and writing level 0 into the mapped upload buffer (#424). With upload slots the caller writes level 0, so the copy no longer shows here |
| `gpu` | Recording, the submit and the poll for the whole tile: wall time, driver included. Under #425 the GPU work of a tile mostly runs while the worker uploads the next one, so `gpu` is near zero in bursts |
| `gpu_mips` | The mip pass alone, from GPU timestamp queries (#424). Under overlap `gpu_mips + gpu_kernel > gpu` is normal |
| `gpu_kernel` | The BC1 pass alone (one pass for every level since #424), from GPU timestamp queries (`dds/gpu_timestamps.rs`, #476). Present only where the adapter offers `TIMESTAMP_QUERY` with a usable timestamp period. The sample line gives `gpu_kernel_tiles` (how many of the window's tiles carried a kernel time) and `gpu_kernel = timestamps`, `unavailable` or `no tiles`; `unavailable` means no timestamp feature, an unusable period, the timer dropped after its buffer failed to map (warned once; it returns with the resources a failed tile rebuilds), or no usable ticks in the window |
| `readback` | Checking the readback's map and copying the mapped blocks into their place in the DDS file: the payload's one copy (#423) |
| `process` | The tile's latency on the worker, from taken to finished. Under a backlog it spans about two tile periods (finishing the tile ahead, beginning the next), so it is not a per-tile cost; `upload`, `gpu_mips`, `gpu_kernel` and `readback` are. The deadline is judged by the tile's own time (see Two tiles in flight) |
| total | On the caller, from the tile's first ask for an upload slot to the reply: its waits for a slot, its write of level 0 and any wait to claim a slot again after yielding one included |

They appear in three places:

- **The profile trace** (`run --profile`): spans `gpu_encode` (caller), `gpu_tile` (worker, with `gpu_kernel_us` and `gpu_mips_us`), and `gpu_buffers`, `gpu_upload`, `gpu_submit`, `gpu_poll` and `gpu_readback`. The debug line `GPU kernel time` gives `bc1_us` and `mips_us` per tile.
- **The debug log**: one `GPU encode: tile stages` line per tile. Since #423 the worker writes the levels into the DDS file in place, so there is no header assembly copy.
- **A `GPU encode sample` line every 60 s** at info, for any window that is not idle: a tile, a failure, a `fallback`, a `yielded` or `rerouted` tile, a cancel or a tile still waiting (`GpuSample::is_idle`). It gives p50, p95 and max per stage, tiles, `unsampled`, `failed` (requests that ended in an error: a tile failed with the worker's shutdown, #464, a reply dropped unanswered, or a caller's write that could not run), `fallback` (tiles the CPU encoded or built again instead. The GPU did not take them: it had failed or its worker was not running, the worker handed its queue back, an upload slot was refused or could not be written, a demand tile waited past the deadline for a slot, in the queue or behind a late tile (#529), or a prefetch tile's GPU failed while it waited its turn to be assembled. Or the GPU took them and lost them: a tile it failed, or held when found stuck, built again from its chunks (#531). Counted only when the CPU encode follows), `yielded` (prefetch tiles written ahead whose slot went to a demand tile, encoded on the GPU after all; no failure and no fallback), `rerouted` (demand tiles the check at the send moved to the CPU, #475), `cancelled`, `health` (`healthy` or `failed`), `overlapped` (tiles begun while another was in flight, #425) and the queue depth, now and the window's maximum (`depth_now`, `depth_max`). The service builder starts it, so a channel built in a test has no logger taking its samples. A window keeps at most 10,000 tiles (`WINDOW_CAP`) and counts the rest as `unsampled`.

Each lane of each GPU unit has its own `GpuEncodeStats` and its own `GPU encode sample` line, with a `device` field (the GPU's short name, #475), a `lane` field (`demand` or `prefetch`) and a `cancelled` count (#421, #422). The queue depth is the backlog: a tile is in it from its first wait on its GPU (a prefetch tile's wait for its turn to be assembled, else its first ask for an upload slot) to its end, however it ends, by a guard that drops on every path. So tiles waiting their turn, being assembled, waiting for a slot, queued or waiting to claim a slot again all count, which the channel's own count (never past the slot count) does not show; a caller that leaves on a cancel stops counting at once while its request may still be queued.

## Memory Optimization

### MipmapStream

`MipmapStream` lends one mipmap level at a time and builds each in the
buffer of the previous one, so no level after the first gets a buffer of
its own:

```rust
impl MipmapStream {
    pub fn new(image: RgbaImage, count: usize) -> Self;
    pub fn next_level(&mut self) -> Option<&RgbaImage>;
}
```

- Owns the source image; the first call lends it, each later call writes the
  next level over it (`MipmapGenerator::downsample_box_2x_in_place`)
- The level is valid until the next call; it is not an `Iterator`
- Memory footprint: the base image's buffer (~64 MB for a 4096 tile), held
  until the stream is dropped, plus a copy of two source rows per step

### GPU Path Zero-Clone

The image a tile is assembled into is moved, never cloned: `TileForGpu` owns it, the caller writes it into the upload slot and keeps it only for a hand-back, and the GPU builds the chain. The table is PR #122's, measured on the GPU path of that time (a trait taking an owned image, the chain built level by level on the worker), since deleted:

| Metric | Before | After |
|--------|--------|-------|
| `image.clone()` in channel send | 64 MB/level | 0 (moved) |
| Channel round-trips per tile | 5 | 1 |
| Oneshot channels per tile | 5 pairs | 1 pair |
| GPU buffers allocated per tile | 5 pairs | 1 (reused) |

### Profiling Results (PR #122)

**ISPC path (heaptrack, 2 GB memory cache):**

| Metric | Before | After | Delta |
|--------|--------|-------|-------|
| Peak heap | 8.55 GB | 6.06 GB | **-29%** |
| Peak RSS | 20.86 GB | 16.58 GB | **-21%** |
| Mipmap in peak consumers? | #1 at 3.76 GB | Gone | Eliminated |

**GPU path:**

| Metric | Before | After | Delta |
|--------|--------|-------|-------|
| Peak heap | 7.06 GB | 5.61 GB | **-21%** |
| Peak RSS | 19.75 GB | 11.15 GB | **-44%** |
| GPU clone in peak consumers? | #2 at 1.88 GB | Gone | Eliminated |
| Memory leaked | 23.14 MB | 6.71 MB | **-71%** |

## Performance

The measurements below are dated records. Each was made on the GPU path of its date, which the service no longer runs: before #424 the worker built the mip chain on the CPU, before #486 it wrote level 0 itself, and until 2026-12-25 the suites drove a whole-tile path (`MipmapCompressor`, `create_gpu_encoder_channels`) that has since been deleted. The hardware suites now start a GPU unit as the service does (upload slots, the scheduler), so figures they give from now on are not comparable with these. They are external tests (`make test-external`, a release build): each skips only when it finds no adapter to run on, and fails when the adapter it found cannot be opened or its unit does not start (a failed start trial, a unit not ready in time), so a suite never passes with nothing run.

Measured on 2026-11-24 with `tests/gpu_pipeline_stress.rs` (#419), on a quiet Framework 16 laptop (Ryzen AI 9 HX 370, 24 threads, on AC power) with an integrated Radeon 890M and the laptop RTX 5070. **These are reference figures from one laptop, not representative of most systems**: a desktop GPU, CPU or driver can rank the stages and the two paths differently. Use them to compare stages and changes on the same machine, and rerun the stress test on the hardware in question. The tile is a textured 4096×4096 image with its full 13-level chain, encoded to BC1 in a release build. "Lone" is 10 tiles, one at a time, after a warm-up. "Burst" is 15 tiles submitted at once, then 1 s idle, for 40 s. Times are p50 per tile in ms.

| Stage | Radeon 890M (integrated, RADV) lone | burst | RTX 5070 Laptop (discrete) lone | burst, first bursts |
|---|---|---|---|---|
| queue wait | 5.5 | 131 | 5.6 | 175 |
| CPU downsample | 6.9 | 6.4 | 7.1 | 6.4 |
| upload (buffers, textures, `write_texture`) | 4.3 | 4.3 | 8.2 | 8.2 |
| GPU (submit to poll, 13 levels) | 5.9 | 5.8 | 4.0 | 4.5 |
| readback (map, copy, `Vec` growth) | 1.3 | 0.9 | 1.4 | 1.0 |
| worker total | 18.5 | 17.9 | 20.7 | 20.6 |
| caller total | 24.3 | 149 | 26.5 | 199 |
| throughput | | 54 tiles/s | | 48–50 tiles/s |

ISPC on the same machine and tile, through `DdsEncoder` (`ispc_reference_on_the_same_tile`): 32 ms for a lone tile on one thread, and 167 tiles/s for a burst of 15 across 24 threads.

What the numbers show:

- **The single worker sets the GPU path's throughput.** Throughput is about 1 / worker total, about 55 tiles/s at best, a third of ISPC across all cores. Under a burst, a tile's latency is almost all queue wait, growing with its place in the queue.
- **A lone tile is only a little faster than ISPC on one thread:** about 25 ms against 32 ms. Of that, 5 to 6 ms was the idle worker's 10 ms poll (`try_recv` and sleep), removed by #423: an idle worker now blocks and wakes for a request.
- **The CPU downsample, which runs on the worker thread, is its largest stage on the integrated GPU.** Upload is not free there either (4.3 ms, shared memory); on the discrete GPU it is the largest stage (8.2 ms over PCIe).
- **On this laptop, the NVIDIA driver's power management cut the discrete GPU's rate by two thirds under bursty work.** After about 7 bursts with 1 s idle gaps, the driver moved the GPU from P0 (12,001 MHz memory, PCIe gen 4) to P5 and P8 (810 and 405 MHz memory, PCIe gen 1 to 2) at 38 °C. Upload rose to 31 ms and submit-to-poll to 21 ms, and throughput fell to 14 tiles/s, in two runs out of two. Bursts back to back stayed at about 45 tiles/s. Whether a desktop GPU or another driver does the same is not known; a GPU that renders nothing else between tiles would see this load pattern in flight.
- **Memory:** process RSS grew about 200 MB on the NVIDIA driver over a run, and between 3 and 110 MB on RADV.

The GPU figure is wall time from submit to poll, driver included. Header assembly in `DdsEncoder` is not in the table.

### Where the time goes (#476)

Measured on 2026-11-26 on the same laptop, quiet, on AC (Radeon 890M on RADV, Mesa 26.3.1; RTX 5070 Laptop on NVIDIA 620.73.04; release build), with the ignored tests `gpu_calibration`, `gpu_bc1_kernels` and `gpu_mip_prototype` (#476) on a synthetic 4096 tile and a real Apple imagery tile of San Francisco. **Reference figures from one laptop.** Times are p50 per 4096 tile in ms, in bursts back to back.

| Stage | 890M | RTX 5070 Laptop |
|---|---|---|
| downsample (CPU chain, on the worker) | 6.4 | 6.2 |
| upload (`write_texture`, CPU copy into wgpu staging) | 4.2 | 8.0 |
| gpu (submit to poll) | 5.5 | 3.4 |
| **gpu_kernel (BC1 passes, timestamps)** | **1.41** | **0.26** |
| readback | 0.48 | 0.50 |
| worker total | 17.0 | 18.4 |
| throughput | 56–58 tiles/s | 51–54 tiles/s |

ISPC on the same tile: 31.4 ms on one pinned thread, 184–197 tiles/s on all 24 threads.

- **The worker is bound by its own CPU work, not the GPU.** The BC1 kernel is about 8% of the worker's time on the 890M and 1.4% on the 5070. Most of `gpu` beyond the kernel is wgpu's staging-to-texture copy (2.9 ms and 1.6 ms timed alone); an empty submit and wait costs 0.02 ms.
- **The kernel is not the problem.** `block_compression`'s BC1 runs at 1.1 G blocks/s on the 890M and 5.8 G blocks/s on the 5070 (ISPC: 55 M blocks/s per thread). It matches a minimal GPU-native kernel within 3%, and its quality matches ISPC: within 0.07 dB PSNR on RADV, and 99.9% of blocks byte-identical on NVIDIA. A native kernel of equal quality (principal-axis fit plus one least-squares refit) was 10 to 25% slower. Mixing GPU and ISPC tiles in one area would not be visible numerically.
- **Mips on the GPU.** A compute shader averaging stored values with #394's rounding is byte-identical to `downsample_box_2x` at every level on both GPUs, for 4096 tiles and odd sizes (37×23, 1001×777, 4095×4097). It builds the chain in 1.4 ms (890M) and 0.26 ms (5070), against about 6 ms on one CPU thread. The linear-light filter of #467 costs almost nothing more on the GPU (+0 to 7%). Uploading level 0 only (64 MiB) instead of every level (85.33 MiB) saves about 1.5 ms (890M) and 2.8 ms (5070); the CPU copy into wgpu's staging runs at about 11 GB/s on NVIDIA.
- **Encoding on the GPU slows the CPU.** One ISPC thread ran 45 to 58% slower while either GPU encoded a steady stream (12% with the worker's CPU work alone and no GPU). It is the same on the discrete GPU, so not shared-memory contention on the iGPU; likely candidates are wgpu allocating, mapping and zeroing about 85 MiB of staging per tile, driver threads and memory bandwidth. The figure is sensitive to setup (+23% unpinned).
- **NVIDIA power states.** With 1 s idle gaps the 5070 sat in P4 for most of the run; throughput fell from 51 to 44 to 47 tiles/s, and `gpu` p95 rose to 10.3 ms while the kernel moved only from 0.26 to 0.33 ms: the cost is transfer and synchronisation, not compute.

### After #424 and #425

Measured on 2026-11-26 with `tests/gpu_calibration.rs` on the same laptop (release, synthetic 4096 tile, two runs each; Firefox at about 50% CPU throughout). **Reference figures from one laptop.**

| | 890M before | 890M #424 | 890M #425 | 5070 before | 5070 #424 | 5070 #425 |
|---|---|---|---|---|---|---|
| Demand bursts, tiles/s | 55.6–58.5 | 109.5–112.9 | 116.2–119.7 | 51.1–52.2 | 104.2–107.4 | 135.3–138.0 |
| Prefetch-lane bursts, tiles/s | same | same | 111.8–113.3 | same | same | 101.9–107.0 |
| Lone tile p50, ms | 16.9–17.3 | 8.9–9.1 | 8.6–9.1 | 18.4–19.3 | 9.2–9.3 | 9.3–9.6 |
| Upload p50, ms | 4.3 | 3.1 | 5.7 | 8.1 | 5.9 | 5.95 |
| Mip pass (timestamps), ms | (CPU 6.5) | 1.30 | 1.7 | (CPU 6.4) | 0.23 | 0.25 |
| BC1 kernel (timestamps), ms | 1.43 | 1.23 | 1.6 | 0.26 | 0.26 | 0.28 |

ISPC on the same tile: about 32 ms on one thread, about 190 tiles/s on all 24.

- **A demand tile is now served about 3.5 times faster on either GPU than by an ISPC thread**, and a GPU sustains 60 to 70% of all-core ISPC throughput without using the cores.
- **The CPU still pays for the GPU running.** At an equal GPU rate (30 tiles/s), a concurrent ISPC thread ran 30 to 40% slower before and after, although the worker's own CPU time per tile fell about four times (about 17 ms to 3.5 ms); a control doing the old worker's CPU work without a GPU costs 12 to 15%. The rest is the GPU running at all: shared memory bandwidth on the iGPU and the laptop's power and thermal budget. Uncapped, the slowdown rises with the GPU's doubled rate. (#475 answered it with the frame-rate governor, which limits prefetch while X-Plane is short of frames, not with a cap on the GPU.)
- **On the RTX 5070 the level-0 upload is now the limit** (see Future Considerations).

**What followed for phase 2 (#475), as planned before #424 and #425:**
- **#424:** generate the mip chain on the GPU, upload level 0 only, one submission per tile. Estimates: about 110 tiles/s on the 890M and 125 on the 5070.
- **A persistently mapped upload buffer** (or assembling chunks straight into it) joins or follows #424, since the staging copy then dominates on NVIDIA.
- **#425:** two tiles in flight bound a tile at the larger of its CPU side (about 3.5 to 6.5 ms) and GPU side. Estimates: about 180 tiles/s on the 890M and 160 on the 5070.
- **No kernel work** is warranted. That held for these two GPUs, where the kernel is 0.3 to 1.6 ms of a tile. On a small iGPU it was about two thirds of a tile: see "The BC1 kernel" (#484).

### The BC1 kernel (#484)

Measured on 2026-11-30 on a 2-CU iGPU (Ryzen 7 9800X3D, AMD Radeon Graphics, RADV RAPHAEL_MENDOCINO, Mesa 25.0.7), release, nothing else running. **Figures from one desktop.**

On that GPU `block_compression`'s BC1 took 22.6 ms of a 35 ms tile. It indexes a 64-float array in loops, a port of the CPU kernel's layout. `gpu_bc1.wgsl` holds the block's 16 texels as `vec3`s in loops of constant bound, which the drivers unroll, so they stay in registers: a principal-axis fit (covariance, three power iterations seeded with the bounding box's diagonal, or with the covariance's widest row when the diagonal is at right angles to the axis), the 4-colour index assignment, then one least-squares refit and a second assignment, kept only when the block's error falls. The error is a by-product of the assignment, so the check costs one more float, one more word and 0.3 ms per tile.

`tests/gpu_calibration.rs` and `tests/gpu_bc1_kernels.rs`, synthetic 4096 tile, before (`1571b09`) and after:

| | `block_compression` | `gpu_bc1.wgsl` |
|---|---|---|
| BC1 kernel (timestamps), ms | 22.63 | 11.62 |
| Lone tile p50, ms | 35.0 | 24.0 |
| Demand bursts, tiles/s | 31.7 | 48.5 |
| Prefetch-lane bursts, tiles/s | 28.0 | 40.7 |

ISPC in the three calibration runs made (before, and after with and without the seed's fallback): 37.5 to 38.2 ms for a lone tile on one thread, 204 to 206 tiles/s on all 16.

Quality is judged against ISPC by the PSNR of the whole chain, not by bytes (about half the blocks are ISPC's). Over 14 real ortho tiles, encoded by the real worker, the kernel was 0.02 to 0.18 dB above ISPC, 0.08 dB on average; on the synthetic tile 41.19 dB against 41.00 dB. `tests/gpu_bc1_quality.rs` holds a tile from the real worker to no more than 0.1 dB below ISPC.

Neither kernel wins on every driver. Measured later on the same iGPU with RADV on Mesa 26.2.4, `block_compression` took 5.11 ms against 10.08 ms for the native kernel; a lone tile took 16.6 ms against 21.6, and bursts ran at 73.6 tiles/s against 54.4. On the RTX 5090 (NVIDIA 615.71) the figures were 0.072 ms against 0.103 ms. The figures depend on the driver version, which is why the worker takes a `Bc1Kernel` (`Bc1Encoder` in `gpu_bc1.rs` holds the chosen kernel's state). Each GPU unit's start trial (`dds::calibration`, `gpu_channel::run_start_trial`) times both kernels on a synthetic 4096 tile and keeps the faster, logging each median at info (`GPU start trial`) and reported by `xearthlayer diagnostics`; `Bc1Kernel::default()` is the kernel a worker starts with. `block_compression` is a normal dependency again.

The variants measured (the test shader's, on the same 14 tiles, before the seed's fallback, which costs 0.06 ms):

| Kernel | Kernel, ms | Mean to ISPC, dB | Worst tile, dB |
|---|---|---|---|
| fit only | 6.0 | -1.04 | -1.25 |
| one refit, always kept | 11.3 | -0.02 | -0.28 |
| **one refit, kept when better (built)** | **11.6** | **+0.08** | **+0.02** |
| two refits, always kept | 16.6 | +0.20 | -0.32 |
| two refits, kept when better | 17.1 | +0.31 | +0.28 |

A refit that is always kept makes some blocks worse, which put 5 of the 14 tiles below ISPC. A second refit costs 5.5 ms for 0.2 dB.

- **On the iGPU the CPU pays more as the GPU encodes more.** One ISPC thread ran 9 to 12% slower (two runs: 37.7 to 41.0 ms and 37.5 to 41.9 ms) while the iGPU encoded about 48.5 tiles/s with the new kernel, and 1.4% slower at 31.2 tiles/s with the old one. Beside the RTX 4090 at 39.8 tiles/s it was not slowed (37.5 ms against 38.4 ms idle).
- **On an RTX 4090** (same desktop, NVIDIA 620.73, kernel benchmark and calibration run once): 0.49 ms against `block_compression`'s 0.73 ms for a real tile's chain, the new kernel's PSNR the same as on RADV to 0.01 dB, a lone tile in 6.7 ms.
- **Not measured here:** the Radeon 890M, the RTX 5070 and Metal. The prototype of this kernel was 10 to 25% slower than `block_compression` there, at 0.3 to 1.6 ms per tile. `gpu_bc1_kernels` measures both kernels side by side ("shipped BC1").

## Diagnostics

`xearthlayer diagnostics` lists the adapters the `gpu-detect` preflight check
enumerated, then, with `texture.compressor = gpu` or `auto`, runs the start
trial itself (`gpu_channel::trial_gpu`, by adapter) on the GPUs planned from
`[gpu]`, with one ISPC thread's time beside them (#475, #477):

```
## GPU Compute Adapters
  [0] NVIDIA GeForce RTX 5090 (Discrete, vulkan, pci 0000:01:00.0)
  [1] AMD Radeon Graphics (Integrated, vulkan, pci 0000:7a:00.0)

## Compute Start Trial
  X-Plane renders with NVIDIA GeForce RTX 5090 (assumed); XEarthLayer encodes on AMD Radeon Graphics
  CPU, one ISPC thread: 31.0 ms
  GPU 1 AMD Radeon Graphics: block_compression 16.0 ms, fit_refine 22.0 ms; kept block_compression
```

Each adapter shows its PCI address where the driver reports one (the address a
`pci:` selector names), and a card two drivers report is listed once.

Nothing is stored between sessions, so it measures again rather than reading
a running session's trial. The units a running session encodes on are on the
dashboard's Processors pane and in the log (the `gpu-selection` startup line and
`GPU start trial`).

## Service Wiring

`service/builder.rs::create_encoder()` parses `config.texture().compressor()` and returns `EncoderComponents { encoder, prefetch_encoder, backend, gpu_workers, units }` (#447, #475). Every compressor builds one encoder per lane (`lane_encoders`) on one registry of compute units (`ComputeUnits`, which holds the GPU units, the `Scheduler` made over their health and load, and the units' names on the dashboard):

- `"software"` and `"ispc"` -> `ComputeUnits::cpu_only()` with `SoftwareCompressor` or `IspcCompressor` (default), `EncoderBackend::Software` or `EncoderBackend::Ispc`, no GPU worker
- `"gpu"` and `"auto"` -> one unit per GPU of the plan the `gpu-selection` preflight check made on the adapters `gpu-detect` found (`ServiceConfig::gpus`, a `SessionGpus` holding the inventory and the plan together; the check logs the line naming X-Plane's GPU and XEarthLayer's, and the service never enumerates or selects). Each is opened with `create_gpu_device` on its `GpuInventory::handle`, given a `WgpuTileProcessor` `with_upload_slots`, and started by `start_gpu_unit` with its own health, channels (one request per slot), start trial and `GPU encode sample` logger per lane. A GPU that cannot be started stops `gpu` (the units already started are stopped and joined first) and is left out, warned, by `auto`. The units started go to `ComputeUnits::with_adapters` in `gpu.devices` order, with the detected adapters for their names. The scheduler routes `RouteMode::Forced` for `gpu` and `Auto` for `auto`; with `auto` and a GPU, a thread of its own (`xel-cpu-trial`) seeds the CPU's `C`. The CPU compressor is `IspcCompressor`, so a tile a GPU hands back is ISPC's bytes. `EncoderBackend::Scheduled { mode, gpus, note }` holds one `GpuUnitInfo { adapter, warning, health }` per GPU started and, when `auto` encodes on the CPU alone, why; `gpu_workers` holds one `GpuWorker` (the adapter and its `GpuWorkerHandle`) per GPU started, which the service stops at shutdown (`GpuWorker::stop`, waiting at most `GPU_WORKER_STOP`, 5 s)

The dashboard's Status pane reads the `EncoderBackend` through `ServiceOrchestrator::encoder_backend()`, each GPU's health inside it every tick, and the Processors pane reads `ServiceOrchestrator::compute_snapshot()` (a `ComputeSnapshot`, made by `ComputeUnits::snapshot`). The Processors pane's GPU names (`system::pane_names`) are made once, by `ComputeUnits` when it is built, against every real adapter of the machine, and the Status pane's Encoding line reads the same names from the snapshot. No task, executor or job code knows the backend: the build task encodes through the encode port on `DdsEncoder`.

## Key Files

| File | Purpose |
|------|---------|
| `dds/compressor.rs` | `ImageCompressor`, `SoftwareCompressor`, `IspcCompressor`, `create_gpu_device` |
| `dds/compute/` | Compute scheduling (#475): `Scheduler`, what it holds of each GPU (`ScheduledGpu`: health and load), routing (`route`, `still_sooner`), unit load (`GpuUnitLoad`, `CpuUnitLoad`), reservations, the prefetch assembly bound, `ComputeSnapshot`. It names no channel type: the unit's side names compute's |
| `dds/units.rs` | `ComputeUnits`, the registry of the session's units (#475): the GPU units in `gpu.devices` order, the scheduler made over them, their pane names, a ticket's channel, the prefetch wait to assemble, the snapshot |
| `dds/lane.rs` | `GpuLane` (demand, prefetch), below every module that names it |
| `dds/calibration.rs` | The compute library (#477): the synthetic trial tile, the start trial's figures (`TrialReport`), the CPU trial |
| `dds/gpu_upload.rs` | Upload slots (#486): `UploadSlots`, `SlotClaim`, the slot table's rules |
| `dds/gpu_channel.rs` | `GpuEncoderChannel` and `send_tile`, `HangRule` (#420), `TileEnd` (and its routing `outcome`), a GPU unit (`GpuUnit`, `UnitSpec`, `start_gpu_unit`), the worker loop, `TileProcessor`, `PipelinedProcessor` and `WgpuTileProcessor`, `GpuTileTiming`, the start trial |
| `dds/gpu_health.rs` | `SharedGpuHealth`, the stuck latch (#420, #529) |
| `dds/gpu_bc1.rs`, `dds/gpu_bc1.wgsl` | The worker's BC1 kernel (#484): pipeline, a bind group per level, one pass per tile |
| `dds/gpu_stats.rs` | `GpuEncodeStats`: stage windows, failures, queue depth, the `GPU encode sample` line |
| `tests/gpu_pipeline_stress.rs` | Ignored GPU benchmark: lone tiles and bursts on the production chain, with the ISPC reference |
| `dds/mipmap.rs` | `MipmapStream` (lends levels, built in place) |
| `dds/encoder.rs` | `DdsEncoder`: the `cpu` compressor, the compute units and lane, `encode_on_gpu` (#445, #475) |
| `dds/chunk_row.rs` | The chunk-row build (the CPU route) and `CanvasAssembly` (the GPU route's canvas) |
| `executor/adapters/dds_encoder.rs` | The executor's encode port, `TextureEncoderAsync`, on `DdsEncoder` (#446) |
| `service/builder.rs` | `create_encoder`: `EncoderComponents`, `EncoderBackend`, `GpuWorker` (#447, #475) |
| `config/keys.rs` | `TextureCompressor`, `GpuXplaneDevice`, `GpuDevices` config keys |

## Future Considerations

- **A rate cap on a GPU**, for the CPU slowdown a shared-memory iGPU causes, if flights show a frame-time cost the frame-rate governor does not cover
- **Upload placement on discrete GPUs**: wgpu places the mapped upload buffer in device-local (resizable BAR) memory, so the 64 MiB write crosses PCIe at about 11 GB/s on the laptop RTX 5070, about 6 ms per tile, which caps it near 140 tiles/s; wgpu offers no control of that placement
- **Mac Apple Silicon**: iGPU reports as `IntegratedGpu` but is the only GPU; works transparently via Metal backend
