# Compute Scheduling Design

**Status**: Implemented (0.5.2), with the GPU identity and frame-rate governor extensions
**Created**: 2026-12-15 (approved and written into the repository)
**Issues**: #475 (phases 3 to 5), #464 (part 2), #477 (the compute library), #484, #486, #487

## Summary

XEarthLayer encodes each tile on one compute unit: the CPU, or one of the
GPUs the user selected. With `texture.compressor = auto` a scheduler decides,
tile by tile, which unit will finish it first, from figures it measures in the
running session: each GPU's latency for a lone tile and its period under a
backlog, and the CPU's time to compress a tile on one thread. A start trial
gives each GPU its first figures and picks its faster BC1 kernel. The
dashboard gains a Processors pane with one line per unit XEarthLayer uses, each
with its load split by lane. `texture.compressor = gpu` becomes a forced mode
(every tile to a GPU) for comparison, and `ispc` stays the default.

## Motivation

- **Forced `gpu` on a small integrated GPU halves a scene load.** On the same
  KSFO scene with empty caches, `gpu` on a Radeon iGPU served 497 tiles in the
  first minute against 958 with `ispc`: every demand tile queued behind the GPU
  while most cores were idle.
- **A fixed queue length suits no GPU.** #502 gave the demand channel one
  slot, handing the next tile to ISPC when it is taken. In calibration bursts
  of 32 that tripled the iGPU's throughput (74 to 231 tiles/s), but on an
  RTX 5090 it moved 89 of 96 tiles to the CPU for no gain (260 against 250
  tiles/s): the 5090 finishes a lone tile in 4 ms, the CPU in 30 ms.
- **The fastest BC1 kernel depends on the driver.** On one 2-CU iGPU the
  `block_compression` kernel took 22.6 ms with Mesa 25.0.7 and 5.1 ms with
  26.2.4, against 11.6 and 10.1 ms for XEarthLayer's own (#484). No default is
  right everywhere.
- **Only one GPU can be used.** A machine with an iGPU beside the GPU X-Plane
  renders with, or with two discrete GPUs, cannot spread the work.

## Terms

- **Compute unit**: what encodes a tile. One **CPU unit** (the lanes' CPU
  pools: ISPC, or the software encoder) and one **GPU unit** per adapter the
  user selected for XEarthLayer.
- **Lane**: demand (tiles X-Plane is waiting for) or prefetch.
- **`L`**: a GPU's latency for a lone tile: the worker's process time of
  tiles begun with no other in flight.
- **`H`**: a GPU's hand-off time: the caller's time before the worker has the
  tile, from its upload slot granted to its request taken (the write of level
  0 and the hand-off). `L` leaves it out and the CPU route has no such step.
- **`P`**: a GPU's period under backlog: the time between completions while
  its worker had more work.
- **`C`**: the CPU's time to compress one tile on one thread. Decode is left
  out of both sides: both routes decode on the CPU, a chunk row at a time on
  the tile's thread and the helpers lent to it.
- **`ahead`**: what a GPU must finish before a new tile: the tiles in flight,
  the demand tiles routed to it and not yet taken, and for a prefetch tile the
  prefetch tiles routed to it too. A demand tile waits for no prefetch tile
  but the one in flight (the worker never preempts). At the send, only the
  tiles decided before this one count among the waiting.
- **Start trial**: a short measurement each GPU worker runs before its first
  tile.

## Compute units

- One **CPU unit**: the lanes' CPU pools as today. Every tile is decoded on
  the CPU whatever unit encodes it. A demand tile routed to the CPU is built a
  chunk row at a time and may borrow idle CPU permits for helper threads
  ([Chunk-Row Build](chunk-row-build-design.md)).
- One **GPU unit** per adapter `gpu.devices` selects (see Configuration). The
  GPU X-Plane renders with, `gpu.xplane_device`, is never one of them unless
  `gpu.devices` names it: during a flight it is close to fully busy. Each GPU
  unit has its own worker (`GpuWorkerHandle`), its own demand and prefetch
  channels (#421) and its own `SharedGpuHealth` (#420). A GPU that fails
  leaves the schedule; the other units carry on.

As implemented: in a list, `integrated` and `discrete` take the first GPU of
that kind that is not, and may not be, X-Plane's, and `auto` never takes a
software rasteriser. With `gpu`, when `gpu.devices` selects no GPU but
X-Plane's (a 0.5.1 `gpu_device = discrete` on a PC whose one discrete GPU is
assumed to be X-Plane's), the plan falls back on X-Plane's GPU with #203's
warning, so a 0.5.1 file keeps encoding on the GPU it chose; `auto` never
does. A started unit carries no number: its place in the registry's list of
units started is its number, so a GPU `auto` left out leaves no gap.

As implemented, the units are held in three parts, and the dependency between
them points one way:

- `dds::units::ComputeUnits`, the registry: the GPU units started, in
  `gpu.devices` order; the `Scheduler` it makes over their health and load,
  so GPU `n` of the scheduler is unit `n` of the registry by construction;
  and each GPU's name on the Processors pane. A tile routed to a GPU reaches
  its channel through `ComputeUnits::channel`, and a prefetch tile waits its
  turn to be assembled through `ComputeUnits::wait_to_assemble`.
  `ComputeUnits::cpu_only` is the session of `ispc` and `software`. Every
  `DdsEncoder` the service builds is given the registry and its lane
  (`DdsEncoder::with_scheduler`).
- A GPU unit (`GpuUnit`, in `dds::gpu_channel` beside `start_gpu_unit`): its
  adapter, its two channels (`GpuEncoderChannels`) and its load
  (`GpuUnitLoad`); its health is the one its channels share with its worker.
- `dds::compute`, the scheduler: of each GPU it holds a `ScheduledGpu`, its
  health and its load, and nothing else. It names none of the channels'
  types (no channel, request, upload slot, worker or adapter); its only
  imports from the rest of `dds` are the tile's lane (`GpuLane`, in
  `dds::lane`, below every module that names it) and a GPU's health
  (`dds::gpu_health::SharedGpuHealth`). The unit's side (`gpu_channel`,
  `gpu_upload`, `units`) names compute's load and routing types, and what
  joins the two is stated there: the registry, the way from a ticket to its
  channel, and the routing record of a tile by how its channel ended it
  (`TileEnd::outcome`).

## Measurement

Figures come from the running session, so they include X-Plane's load,
thermals and the driver in use. Nothing is cached between sessions (this
departs on purpose from #475's section 2, which proposed a stored
calibration).

- For each GPU unit, `L` and `P` are running estimates that follow a change
  within about ten tiles.
- For the CPU unit, `C` is a running estimate from the compress time of tiles
  built on the CPU (one thread's share: helpers do not lower it).
- **Start trial**: before a GPU worker takes its first tile it encodes a
  synthetic 4096 chain a few times with each BC1 kernel (`Bc1Kernel`), keeps
  the faster (#484), logs the medians at info and reports them in
  `xearthlayer diagnostics`. The trial seeds `L`, and `P = L` (conservative;
  corrected as tiles complete). `C` is seeded the same way on one ISPC thread.
  Until its trial is done a GPU is "starting" and the CPU serves its share: the
  mount never waits for a trial.
- The trial is one library, a `dds` calibration module built from today's
  `tests/gpu_calibration.rs` and `tests/support/gpu_bench.rs`. The
  `xearthlayer benchmark` command calls it later for its report. #477 is closed
  by this library; its command line, wizard and report parts belong with the
  benchmark work.

As implemented: the estimates (`RunningEstimate`) take their first sample as
it is and move a fifth of the way to each later one, 89% of a step after ten
tiles, and each keeps the time of its last sample or seed. `L` is taken from
tiles begun with nothing in flight, `P` from a finish that followed another
while the worker had more work (an idle worker has no backlog, so the wait
for work is never a period), and `C` from each CPU tile's compress time,
summed over its threads. `H` is taken only from a demand tile whose slot was
granted as it asked and whose request reached an idle worker
(`samples_handoff`; the worker records it through
`GpuUnitLoad::record_handoff`); prefetch tiles never sample it, and it counts
as zero until its first sample. `L` and `H` are built with
`RunningEstimate::lowered_at_once_after(LATENCY_STALE_AFTER)` (30 s): a sample
that comes 30 s or more after the last sample or seed makes the figure the
lower of that sample and the ordinary average, so one sample undoes a figure
too high, while a higher late sample is averaged like any other. `P` and `C`
average every sample. While `C` has no figure, a demand tile goes to a GPU
only when nothing is ahead of it (see Routing). The CPU trial (`xel-cpu-trial`) runs
only with `auto` and a GPU; one that times nothing seeds nothing and logs a
warning, and `C` then comes from the CPU's first tiles. A GPU's trial times
each BC1 kernel; a kernel whose trial tile fails in time is left out with a
warning and the GPU carries on with the others. The GPU fails only when every
kernel fails, the trial panics or times no tile, or a tile runs past the
deadline; after a panic or a late tile its device is leaked, never dropped. The start trial
runs with `gpu` too, to choose the kernel; there, tiles that arrive during
the trial wait for an upload slot, which the worker publishes once the trial
is done, where `auto` sends them to the CPU. The queue-age valve does not cut
that wait short: it is applied when a slot is granted, so a demand tile that
waited past the deadline is handed to the CPU at the first grant after the
trial, without writing its level 0.

## Routing

One pure function from the scheduler's state to a decision, tested state by
state.

- **A demand tile, with `auto`**: for each healthy GPU whose trial is done,
  the expected finish is `L + H + P x ahead`. The soonest GPU takes the tile if
  its expected finish beats `C`; otherwise the CPU does, on the CPU permit the
  build task already holds. `C` is one thread's figure even though a CPU build
  may borrow helpers (decided 2026-12-15): the GPU takes a tile whenever it is
  comparable, and leaves X-Plane its cores, since XEarthLayer's idle permits
  are not necessarily idle cores while the simulator runs.
  While `C` has no figure yet (the CPU's trial has not finished, or failed),
  a demand tile goes to the soonest GPU only when nothing is ahead of it, and
  to the CPU otherwise, which gives `C` its first figure: a scene load at the
  start of a session never queues on one GPU.
- **A stale `L` or `H`** (decided 2026-12-25): both are sampled only by that
  GPU's own tiles, so a figure too high keeps demand tiles away and is never
  corrected while no prefetch tile runs there (a scene load, `--no-prefetch`)
  for `L`, or ever for `H`, which prefetch tiles never sample. When either
  has had no sample for `LATENCY_STALE_AFTER` (30 s), an `auto` demand tile
  that would otherwise go to the CPU goes to that GPU, if it is healthy and
  ready with nothing ahead of it, as while `C` is unknown; its sample may
  lower the figure at once (see Measurement). Nothing ahead means one such
  tile at a time. An `H` that has never had a sample is not stale.
- **The decision is made before the tile is assembled**, and reserves its
  place, so concurrent decisions see one another. The CPU route is the
  chunk-row build, with no 4096 x 4096 image; the GPU route assembles the
  image the GPU needs, a chunk row at a time with the same helpers the CPU
  route would have. If at the send the GPU's expected finish no longer beats
  `C`, the image is encoded on the CPU, byte for byte what `ispc` makes.
- **A prefetch tile**: the soonest ready GPU, whatever its expected finish
  (prefetch stays on the GPU under `auto`: the CPU is X-Plane's). The prefetch
  lane's CPU pool encodes only when no GPU is ready (every GPU starting or
  failed).
- **#420's queue-age valve stays** as the backstop for a GPU that stalls.
- **One routing record per encoded tile**: unit, lane, and outcome (GPU; CPU
  because sooner; CPU after a failure or the valve). A tile whose job is
  cancelled before any encode (while it waits its turn to be assembled or
  for a slot, or queued and never taken) records nothing. The Processors
  pane's counters read these records; the `GPU encode sample` line counts
  the same ends on the channel (`TileEnd::outcome`, on the channel's side,
  is the one statement of how the two correspond).

This replaces #502's one-slot demand channel in `auto` (#464's part 2).

As implemented: the decision and the check at the send take one lock
(`Scheduler::decide`), so each decision sees the reservations made before
it. A reservation is a place in an ordered set per unit and lane, under a
small lock, numbered in the order of the decisions (`Reservation::sequence`).
At the decision `ahead` for a demand tile is the demand tiles waiting plus
the tiles in flight; for a prefetch tile, all tiles waiting plus those in
flight. The check at the send (`still_sooner`) judges only an `auto` demand
tile (`checked_at_the_send`) and counts only the tiles waiting that were
decided before it (`GpuUnitLoad::waiting_before`) plus the tiles in flight:
each tile decided after it counted this one when it was decided, so the
first tiles of a burst are not judged against the whole burst. It reads the
waiting count before the in-flight count, so a tile the worker takes between
the two reads is counted twice rather than missed. Since #529 the worker
publishes a tile in flight before the processor's `begin` (so a begin that
never returns is timed by the stuck rule) and drops its reservation after
it: for the length of a begin the tile is counted both waiting and in
flight, one tile too many ahead for any decision or check made meanwhile.
That errs the way the check already does, against the GPU, by one tile, for
the begin's length (a copy and a submission). It keeps a tile sent to
sample a stale `L` or `H` while that still holds. A tile the check moves to
the CPU is recorded as `(Gpu(n), lane, CpuSooner)` and counted as `rerouted`
on that GPU's sample line, by the channel (`moved_at_the_send`). A tile sent
to a GPU never waits for room in a channel: a unit's channels hold one
request per upload slot, and a caller waits for the slot, which is part of
the tile's wait for the GPU. Under `gpu`, while no GPU has finished its
trial, tiles go to the first healthy GPU and wait for its trial.

## Level 0 copied by the caller (#486)

The caller copies its level 0 into a free upload slot on its own thread,
under the CPU permit it holds; the worker only records and submits. The
caller keeps its image, for a hand-back. A slot is claimed and released with
the tile's resource set (#425's `free_set`), and #421's ordering is kept.

As implemented (`dds::gpu_upload`): a slot is one of the worker's two
resource sets, and both sets are made, and published as slots, after the
start trial and before the first tile. A freed slot goes to the oldest demand
caller first, then to the oldest prefetch caller. The slot table enforces
ownership: a slot is free, claimed by a caller (being written, or secured by
the worker), sealed and sent with its request, or taken over by the worker
with the tile, and publishing one a caller holds is a debug assertion.
Prefetch writes one tile ahead, and demand sees none of it (decided
2026-12-25):

- **Prefetch waits for demand.** A prefetch caller claims a slot only while
  no slot is held for a prefetch tile the worker has not begun, the unit has
  no demand tile at all (a demand caller waiting, or a slot claimed, sent or
  taken over for demand), and no void claim is still in a queued request. So
  the next prefetch tile is written while the one before is on the GPU, and
  the worker begins it the moment that one finishes.
- **The written slot is on loan.** A demand caller that finds no free slot
  gets the slot of the prefetch tile written ahead: at once, without the
  worker, when that tile is sealed and sent (its queued request's claim is
  then void); before its write when the write has not started (the claim is
  recalled); at the end of the write otherwise (its seal is refused). The
  prefetch tile yields: the worker answers its request `Yielded` as soon as it
  is between tiles, and its caller claims again, keeping its reservation and
  its canvas. A yielded tile is neither a fallback nor a failure; it is
  counted `yielded`. The queued request of a prefetch caller that left (its
  job cancelled, its future dropped) frees its slot the same way
  (`SentSlot::caller_left`).
- **The worker holds.** While a demand tile is coming (its caller waits for a
  slot, or holds one the worker has not begun) the worker begins no prefetch
  tile, and it is woken when that ends, also when the demand tile never comes.
  The slots publish what the worker needs (`UploadSlots::lanes`, a
  `LaneState`: a demand tile coming, a queued prefetch request void).

The prefetch tile in flight is never touched, so a demand tile waits behind
one prefetch tile at most, and through a run of demand tiles both slots are
demand's. The queue-age valve is applied at the grant: a demand caller whose
wait for a slot is already past the worker's deadline is answered
`WaitedOut` when its turn comes, and its tile goes to the CPU before it
writes 64 MiB (the worker gives its rule and clock with
`UploadSlots::judge_waits`). A slot whose mapped buffer cannot be written
fails that GPU (the tile goes to the CPU). Once the GPU has failed no set is
published again, and republishing never waits: a set whose map has not
answered is made again, and a set that cannot be made again fails the GPU.
The slots close at every end of the worker, and a worker that unwinds fails
its GPU.

The claim, the write, the seal, the send and the claim again after a yield
are one operation of the GPU's channel, `GpuEncoderChannel::send_tile`,
which also owns the tile's place in the queue depth, the cancel rule and the
lane's counters (see [GPU Encoding](gpu-encoding-design.md)).

**Prefetch tiles assembled ahead (#532, decided 2026-12-25).** A prefetch
tile waits for demand however long, and an assembled tile holds a 64 MiB
canvas while it waits. So a prefetch tile routed to a GPU waits its turn
before it is assembled (`ComputeUnits::wait_to_assemble`): at most
`PREFETCH_ASSEMBLY_AHEAD` (4) prefetch tiles per GPU are being assembled or
hold a canvas the worker has not begun; the others hold their JPEG chunks
only. The place is kept in the tile's reservation, so it goes back when the
worker has the tile in flight or the tile ends otherwise, and a yielded tile
keeps it. With the tile in flight a unit holds at most five prefetch
canvases (320 MiB). Four is counted back from the worker: one tile written
ahead, one assembled for the slot the next finish frees, and two in assembly
(about 30 ms on an idle core against a tile every 16 ms on the GPUs
measured, 60 x 0.030 = 1.8). On a fast GPU this bound, not the slots, is the
prefetch lane's ceiling: at most about 111 tiles a second (4 / 0.036 s, a
place held at least for an assembly and a write), nearer 90 to 100 in
practice. Demand takes no place and waits for none. A tile waiting its turn
ends unassembled on its job's cancel, is stopped by the executor's shutdown,
and goes to the CPU route (the chunk-row build) when its GPU fails meanwhile,
recorded as that GPU's fallback.

## Configuration

- `texture.compressor`: `ispc` (the default, unchanged), `software`, `gpu`
  and `auto`. `auto` schedules across the CPU and every GPU `gpu.devices`
  selects. It stays in `[texture]`: it chooses how tiles are encoded, not how a
  GPU is set up, and a user of `ispc` never needs the `[gpu]` section.
- A **`[gpu]` section** holds the GPU settings:

  ```ini
  [gpu]
  # The GPU X-Plane renders with. XEarthLayer never encodes on it unless
  # `devices` names it.
  xplane_device = NVIDIA GeForce RTX 5090
  # The GPUs XEarthLayer encodes on with compressor = gpu or auto: auto
  # (every GPU except X-Plane's), or a comma-separated list.
  devices = auto
  ```

  - `gpu.xplane_device` takes the matching rules of the old
    `texture.gpu_device` (`integrated`, `discrete`, or part of the adapter's
    name); the wizard writes the full name, or a `pci:` address for a name
    another GPU shares. Left empty (the default),
    XEarthLayer assumes X-Plane renders on the discrete GPU when there is
    exactly one, and on the integrated GPU when there is no discrete GPU.
    With several discrete GPUs it cannot tell, so `auto` uses none of them and
    logs one line saying to run `xearthlayer config gpu` or set
    `xplane_device`.
  - `gpu.devices` is `auto` (the default: every GPU except X-Plane's) or a
    comma-separated list of entries with the same matching rules. In a list,
    `integrated` and `discrete` never match X-Plane's GPU; naming it
    explicitly is allowed, for comparison, with #203's warning. Two entries
    that resolve to one adapter are refused by the `gpu-selection` preflight
    check (the adapters are known only by enumerating them); the same text
    twice is refused when the file is read.
  - The `gpu-selection` check logs one line naming X-Plane's GPU and the GPUs
    XEarthLayer encodes on.
- **Migration:** `texture.gpu_device` is retired and its value moves to
  `gpu.devices`; 0.5.1's default, `integrated`, arrives as `auto` (see GPU
  identity below), and any other value arrives unchanged. The upgrader's folds move
  only particular values, so a moved-key rule is added: the parser reads the
  old key into the new one unless the new one is set, and `config upgrade`
  writes it so.
- **On macOS the `[gpu]` section is neither written nor read.** A Mac has one
  GPU, and X-Plane renders with it: `config init`, the wizard and
  `config upgrade` do not add the section, a 0.5.1 file's
  `texture.gpu_device` is dropped there, `auto` encodes on the CPU, and `gpu`
  (a comparison mode) uses that one GPU with #203's warning.
- **`gpu` forces the GPU**: every tile to a GPU (the soonest ready one), the
  CPU only after a failure or the valve, and no check at the send: a tile
  waits for an upload slot as long as the GPU takes, kept for comparison. The
  CHANGELOG says that the overflow to the CPU lives in `auto`.
  When `gpu.devices` selects no GPU but X-Plane's (a machine with one GPU, or a
  0.5.1 file whose `discrete` is the card X-Plane renders with), `gpu` encodes
  on X-Plane's GPU with #203's warning, as 0.5.1 does: it is an explicit
  opt-in (decided 2026-12-15). `auto` never encodes on X-Plane's GPU unless
  `gpu.devices` names it.
- `run --compressor=<auto|ispc|gpu|software>` for one session.
- The setup wizard asks which GPU renders X-Plane and saves it as
  `gpu.xplane_device`, then offers the others for XEarthLayer as a multiple
  choice (`auto` when every other GPU is chosen). On macOS there is no GPU
  question.
- `EncoderPolicy`: `auto` with no usable GPU runs on the CPU and says so. The
  warning for a GPU shared with the simulator (#203) is given per selected
  GPU.
- The new values are validated when the configuration is read and by
  `config set`; a configuration written by 0.5.1 loads unchanged.

As implemented: the moved-key rule is `MOVED_KEYS` in `config/upgrade.rs`
(a `MovedKey { from, to, renamed, into_list }`, `renamed` listing the old
values that arrive as another: `integrated` as `auto`). An empty old value
moves nothing (`gpu.devices` stays `auto`), and `config upgrade` reports each
move as `texture.gpu_device = <old value> is now gpu.devices = <new value>`,
for example `texture.gpu_device = Integrated is now gpu.devices = auto`, and
suggests `xearthlayer config gpu`. `into_list` says the old key held one
entry of what the new one lists: an old value holding a comma (a GPU name
such as llvmpipe's) would arrive as several entries, and the configuration is
read before any enumeration, so no `pci:` address can replace it; it is
dropped, `gpu.devices` keeps its default, and `config upgrade` reports the
drop. On macOS the `[gpu]` keys do not apply (`ConfigKey::applies_on`), so
`config list` omits them and `config get` and `config set` refuse them with
a message. `gpu.xplane_device` holds
one GPU and is refused with a comma. A name matches the adapters named
exactly (ignoring case) before those whose name contains it, so `RTX 4070`
is not taken for an `RTX 4070 Ti`. The wizard asks the X-Plane
question only with two or more real GPUs (a software rasteriser is not one
here); it saves `gpu.xplane_device` by the GPU's full name when that reads
back to the GPU the user chose alone and holds no comma, else by its `pci:`
address when the driver reports one, and otherwise (two GPUs of one name
and no address) leaves it empty and says why (several discrete GPUs then
mean `auto` uses none of them). `xearthlayer config gpu` asks the same
question. It writes a `gpu.devices` list only when the list
reads back to exactly the GPUs chosen.

## Preflight

The GPU checks are preflight checks, with XEarthLayer's other startup checks
([Preflight Checks](preflight-design.md)), not code in the service (decided
2026-12-15): one registry holds every check XEarthLayer makes before it runs.

- **`gpu-detect`** enumerates the adapters once and contributes them to the
  bootstrap context, which carries detected hardware. It applies to `run`
  when the session's compressor (`texture.compressor`, or `run --compressor`)
  is `gpu` or `auto` (on macOS only `gpu`: `auto` encodes on the CPU there),
  to `setup` except on macOS (the wizard's GPU questions), and to
  `diagnostics`. Nothing else enumerates: the service, the wizard and
  `diagnostics` read the context.
- **`gpu-selection`** applies to `run` with `gpu` or `auto`. From the
  configuration and the adapters it plans X-Plane's GPU and the GPUs
  XEarthLayer encodes on, contributes the plan, and logs the startup line.
  The run stops on: under `gpu`, an entry that matches no adapter, or no GPU
  at all; two entries that resolve to one adapter. It warns, and the run
  continues, on: an entry left out because it selects X-Plane's GPU; several
  discrete GPUs with `gpu.xplane_device` unset; #203's warning for a GPU
  shared with the simulator; under `auto`, an entry that matches no adapter,
  or no GPU left (it encodes on the CPU). Warnings take the preflight route:
  stderr, the log at WARN with the check's name, and the Status pane's count
  of startup warnings.
- Both are registered after `no-running-instance`, so a refused second
  instance never waits for an enumeration; only `prefetch-governor` comes
  after them.
- **The service builds what the plan names.** It receives the adapters and
  the plan in its configuration and never enumerates or selects.
  Creating a GPU's device and starting its worker is construction, not a
  check: when it fails, `gpu` stops the run, and `auto` leaves that GPU out
  with a warning and carries on with the other units (the CPU when none is
  left).
- The start trial is not a preflight check: it is a measurement each worker
  takes from the service's start, while the mount is built.

As implemented: the checks live in `xearthlayer-cli/src/preflight/gpu.rs`
(`GpuDetect`, `GpuSelect`), the rules in `xearthlayer::system`
(`GpuInventory`, `plan_gpus`, `UnitPlan`). The adapters travel as a
`GpuInventory` (each adapter described and openable) and the plan as a
`UnitPlan`, both in the bootstrap context, and then together in
`ServiceConfig::gpus` as one `SessionGpus`: `SessionGpus::new` refuses a plan
that names an adapter the inventory does not hold, so the builder never
looks one up in vain (`run.rs` `with_session_gpus` pairs them; a plan that
names a GPU with no inventory is refused as `GPU_DETECT_DID_NOT_RUN`, and a
plan of no GPU needs none). `gpu-selection` plans in `inspect` (the
policy is pure) and contributes in `remediate`, which logs the startup line;
everything the plan warns about is one preflight warning, a line each, so
the Status pane counts it once. On macOS with `auto` neither check
enumerates: the plan is the CPU alone, made with no adapters, and its
startup line names no GPU. The builder needs the adapters only when the plan
names a GPU. `run --compressor` reaches the checks through
`BootstrapContext::compressor`, the one place the session's compressor is
decided. `setup` (not on macOS) and `diagnostics` enumerate in preflight, so
the detection spinner shows before the wizard's banner, even if the user
then cancels. A run that `gpu-selection` refuses leaves its instance lock
like any finished run, cleared as stale on the next start.

## Dashboard

A **Processors** pane between Scenery System and Input/Output, as tall as the
units it shows plus two lines. It shows only the units XEarthLayer uses: the
CPU line always (it decodes every tile, and with `ispc` it is the only line),
and the GPUs XEarthLayer selected and started this session; never the GPU
that renders X-Plane or other adapters in the machine. A GPU that failed this
session keeps its line, in red, with the reason.

```text
┌ Processors ──────────────────────────────────────────────────────────┐
│ CPU    32 thr      ██▓▓░░░░░░  38% ▂▃▅▇▅▃  dem 12/s  pre  0/s  wait 0 │
│ GPU 1  Radeon 890M ████▓▓▓░░░  71% ▃▅▇▇▆▅  dem 28/s  pre 64/s  wait 1 │
│ GPU 2  RTX 5070    failed: device lost (Unknown)                      │
└──────────────────────────────────────────────────────────────────────┘
```

- The meter is split by lane, in two colours (demand, prefetch). The CPU's
  load is CPU permits in use over capacity, both lanes, borrowed permits
  included. A GPU's load is the share of the window with tiles in flight,
  split by lane by tile time.
- The sparkline is 12 cells of one second.
- `dem` and `pre`: tiles encoded per second on that unit, by lane. `wait`:
  tiles routed to that unit and not yet taken.
- A GPU shows `starting: measuring this GPU` while its trial runs, and a
  failed GPU adds `tiles on CPU` to its reason only when no GPU is left. The kernel chosen is not on the
  line (it is logged at info and shown by `xearthlayer diagnostics`).
- The Status pane keeps one summary line: `Encoding  auto: CPU + 2 GPUs` (or
  `ispc`, `gpu: Radeon 890M`, ...), with #203's warning for a shared GPU.
- The data reaches the dashboard as a `ComputeSnapshot` through
  `ServiceOrchestrator`, read every tick. As implemented, the registry makes
  it (`ComputeUnits::snapshot`, which calls `ComputeSnapshot::of` with the
  scheduler and the names it holds), so a tick never formats a name. The `GPU encode sample` log line
  gains `device`.

As implemented: the CPU's `wait` is always 0, as a CPU tile is built under
the permit its task holds. The Status pane's Encoding line counts failed
GPUs (`1 of 2 GPUs failed`, or `tiles on CPU` when none is left), whose
reasons are on their Processors lines. The `GPU encode sample` line also gains
`lane`, `rerouted` and `yielded` (see [GPU Encoding](gpu-encoding-design.md)).

## Failure

A GPU that fails (#420's rules: a caught panic, a device lost, three misses
in a row, a worker gone) leaves the schedule for the session, with its
Processors line in red. Its queued tiles come back to their callers and are
encoded on the CPU; later tiles are routed among the units still healthy.
Because routing happens before assembly, a tile routed to the CPU after a
failure takes the chunk-row build, not a 4096 x 4096 image.

A tile the GPU took and failed, whether or not the failure fails the GPU,
has lost its canvas to the processor: its channel ends it
`TileEnd::Rebuild`, and the encode port builds it again from the chunks it
kept before assembling the canvas (#531), the chunk-row build's bytes. It
is recorded `CpuFallback` against that GPU, as a tile handed back is, and
its compress time is a sample of `C`.

A GPU stuck in a driver call never returns a tile for the worker's rules to
judge (#529). The stuck rule lives here, beside the load it reads, and names
no channel, request, slot, worker or adapter type: the unit's load records
when its oldest tile in flight became the oldest, on the worker's clock
(`GpuUnitLoad::with_clock`, `oldest_in_flight_since`), `is_stuck` says
whether that tile has run `STUCK_AFTER` (6 s, three times the 2 s tile
deadline, inside the default 10 s generation timeout), and
`ScheduledGpu::fail_if_stuck` fails the GPU as stuck
(`SharedGpuHealth::fail_stuck`). Every decision and check at the send
applies it before reading the GPU's health (`Scheduler::views`), so a stuck
GPU is never chosen again, and so do the dashboard's snapshot and each
unit's watch thread (`gpu_channel::WATCH_EVERY`), so it is found with no
tile arriving. The callers waiting for it leave through the channel's
stuck latch (see the GPU encoding design, "A GPU stuck in a driver
call").

The rule is stricter than the worker's three misses in a row, which a tile
in time resets: one tile in flight past 6 s fails the GPU for the session,
even one that would have finished, because from outside the worker a call
that will return cannot be told from one that never will. A GPU wrongly
failed costs the session's GPU encoding, every tile still encoded on the
CPU; a stuck GPU kept costs magenta tiles. The demand tiles behind a late
tile do not wait for the 6 s: each leaves for the CPU once its own wait is
past the 2 s deadline behind a tile in flight past it
(`HangRule::behind_a_late_tile`, the queue-age valve on the caller's side),
which fails nothing.

A planned GPU that cannot be started (its device or its worker) stops a `gpu`
run, after the GPUs already started are stopped and their workers joined;
under `auto` it is left out with a warning.

## GPU identity (extension, decided 2026-12-16)

After the first implementation's review: X-Plane's GPU must never be a guess
at one adapter, and identical GPUs are common.

- **X-Plane's GPU is the set of adapters the setting could mean.** A setting
  that selects exactly one adapter (a name no other adapter shares, a `pci:`
  address, a keyword with one adapter of that kind) names X-Plane's GPU. A
  keyword with several adapters of its kind, a name part that several names
  contain, or a name several adapters share means all of them. Left empty:
  the one discrete GPU; with no discrete GPU, the integrated GPU; with several
  discrete GPUs, all of them; with neither, the only real adapter (a lone
  virtual GPU is not taken unnamed). `auto`, and `integrated` or `discrete` in
  `gpu.devices`, leave out every adapter in the set; naming one of them
  explicitly still selects it, with #203's warning.
- **One physical GPU, one adapter.** `gpu-detect` merges adapters that report
  the same vendor, device and PCI address (one card seen by two Vulkan
  drivers, such as amdvlk and RADV), keeping the first. Adapters with no PCI
  address are kept as reported.
- **A `pci:` selector** for `gpu.xplane_device` and `gpu.devices` entries:
  `pci:0000:01:00.0`, the address wgpu reports (`device_pci_bus_id`, from the
  Vulkan driver), or `pci:01:00.0` as `lspci` prints it (domain `0000`).
  It tells identical GPUs apart. `xearthlayer diagnostics` lists each
  adapter's address; the startup line and the Processors pane show it only to
  tell two adapters of one name apart. A `pci:` selector that matches nothing
  is treated as a name that matches nothing.
- **The wizard** writes `pci:` for a GPU whose name another real adapter
  shares, when the driver reports an address; without one it keeps leaving
  `xplane_device` empty and says why.
- **`xearthlayer config gpu`**: a command that lists the real GPUs (name,
  kind, PCI address) from the `gpu-detect` check, asks which one X-Plane
  renders with, offers the others to XEarthLayer, and saves `gpu.xplane_device`,
  `gpu.devices` and, when GPUs are chosen, `texture.compressor = auto`, with the
  wizard's read-back guard. Without a terminal it prints the GPUs and the
  current settings. On macOS there is nothing to choose. It is refused while
  `run` is active. Every hint that today says to set `gpu.xplane_device` or
  run the wizard names this command.
- **Migration:** 0.5.1's default `texture.gpu_device = integrated` (in almost
  every 0.5.1 file) moves to `gpu.devices = auto`; any other value moves
  unchanged. `config upgrade` says so and suggests `xearthlayer config gpu`.

As implemented: X-Plane's GPU is `XplaneGpu` (`Known`, one adapter;
`OneOf`, several; `NotFound`, none), with `may_be` as membership, built by
`xplane_gpu` from `matching_adapters`, which gives every adapter a selector
matches: the adapter at a `pci:` address, every adapter of a keyword's kind,
every adapter named exactly so (ignoring case), else every adapter whose name
contains the text. A `gpu.xplane_device` that matches only a software
rasteriser matches nothing. Assumed with neither a discrete nor an integrated
GPU, the set is every real adapter, so with two virtual GPUs `auto` uses
neither. Two integrated GPUs and no discrete one are both X-Plane's until one
is named (0.5.1's `integrated` took the first). A `gpu.devices` entry that
matches several adapters (`resolve_gpus`) takes the first match outside
X-Plane's set, and X-Plane's GPU, warned, only when every match is in it.
`gpu` still falls back on X-Plane's GPU, warned, when `gpu.devices` selects no
other (`XplaneGpu::fallback`). `GpuInventory::from_adapters` keeps one adapter
per vendor, device and PCI address, logging each one dropped at debug.
`pci:` selectors are checked by `check_gpu_selector` when the configuration is
read and by `config set`. A name another adapter shares is written as
`pci:<address>` by `GpuAdapter::config_value`, and so is a name holding a
comma. `distinct_name` adds the full address to the startup line (`NVIDIA
GeForce RTX 4090 (0000:01:00.0)`); `pane_names` names each unit on the
Processors pane against every real adapter of the machine, in at most
`PANE_NAME_CHARS` (16) characters: the bus and device (`RTX 4090 01:00`), the
function only when it is not 0 or is needed, `#1`, `#2` without an address,
and the model cut so the suffix survives (`RTX 4070… 01:00`). The names are
made once, by the registry of compute units when it is built
(`ComputeUnits::new`, or `with_adapters` with every real adapter of the
machine, which the service passes), and the Status pane's
Encoding line reads them from the Compute snapshot (`EncoderStatus::of`, for
example `gpu: Radeon iGPU + RTX 5090`). `xearthlayer config gpu`
(`xearthlayer-cli/src/commands/config_gpu.rs`) shares the wizard's question
(`commands::gpu_choice`), which starts on the GPU the configuration already
names; it saves through the configuration keys, sets `auto` only when the user
accepts it, and sets `ispc` when no GPU is chosen while the compressor was
`gpu` or `auto` (`gpu.devices` cannot say "none"). "Not sure" saves nothing
(`Nothing changed.`). `gpu-detect` applies to it except on macOS, so a refusal
for a running `run` comes after the enumeration, and `running_instance` is
checked again just before the save. The migration's rename is
`MovedKey::renamed` (`integrated` arrives as `auto`).

## Frame-rate governor (extension, decided 2026-12-16)

Prefetch costs X-Plane frames whatever encodes the tiles: every prefetch tile
is downloaded, decoded and assembled on the CPU, and with a GPU its level 0 is
copied into the GPU's buffer, which on an integrated GPU competes with X-Plane
for memory bandwidth. With the admission gate open, prefetch has cost up to
10 fps even with every tile on the integrated GPU. A governor limits the rate
prefetch tiles enter the prefetch lane when, and only when, the sim drops
below 30 fps.

- **Scope.** The prefetch lane, in every mode (`ispc`, `gpu`, `auto`). Demand
  tiles, the tiles X-Plane is waiting for, are never limited. Under `gpu` and
  `auto` prefetch already goes to the GPU whatever the expected finish, so the
  GPU carries all the prefetch encoding it can before anything is limited.
- **An interface.** `prefetch::governor` is a self-contained module: the trait
  `PrefetchGovernor` (`observe(&Observation) -> Limit`, `status() ->
  GovernorStatus`, `name()`), object safe, so a governor can be chosen at
  startup and others brought later. An `Observation` (non-exhaustive, so
  signals can be added) carries the time, the frame rate and whether it can be
  trusted, and the prefetch tiles admitted since the last one. A `Limit` is
  `Open` or a number of tiles per second. A governor sees nothing else and
  touches nothing else.
- **Optional, chosen in preflight.** The prefetch lane takes an optional
  governor; without one, nothing changes from today. The `prefetch-governor`
  preflight check, registered last, applies to `run` when prefetch is on and
  contributes the choice (`FrameRate`, the only one in this iteration); the
  service builds it. A frame rate that has not arrived (X-Plane not started,
  the Web API off) is the governor's normal waiting state, not a warning.
- **The driver** (in the module) reads the sim state every 500 ms, builds the
  `Observation` (trusted only when the Web API is connected and X-Plane is not
  paused, in replay or loading scenery), asks the governor and publishes the
  `Limit` and the status. The prefetch executor admits a queued tile job only
  with a token from a bucket refilled at the limit; cache GC jobs pass; a new
  limit wakes the executor.
- **`FrameRateGovernor`**, the one implementation:
  - Its reference is the session's high-water mark: the highest prefetch
    admission rate over any full 10 s window measured while open, kept for the
    session (a pause, a scene load or a reopen does not forget it). The
    window slides: observations older than 10 s are dropped, then the leading
    ones that admitted nothing, so a window begins at an admission and a
    burst after an idle spell is not averaged with the idle time. Before one
    full window has been measured it does not cut (decided 2026-12-16: a
    reference taken from a trickle, after cached cruise or a pause, would put
    the floor near zero while the aircraft flies into uncached terrain). The
    mark counts every admitted tile job, those that end at the cached-tile
    probe included: the unit the token bucket spends.
  - Below the threshold in use for 2 s without a break: it engages at half
    the reference. While limiting, each further 2 s below without a break,
    and 2 s since the last change, it cuts to half the rate prefetch actually
    ran at since that change, never above the limit in force and never below
    10% of the reference (the floor). A cut that lowers nothing still sets the
    raise clock back.
  - The raise clock: each observation at or above the threshold adds the time
    since the observation before it, at most 1 s (`RAISE_CREDIT_CAP`, two
    driver periods, so a stalled driver does not raise in one step); one below
    adds nothing. With 10 s on the clock the limit rises by 10% of the
    reference; reaching the reference opens it. A dip costs its own length,
    not the whole 10 s: a frame rate alternating 29 and 30 fps from engaged
    opens after 100 s.
  - The threshold in use is 30 fps, until the limit shows it does not help
    (decided 2026-12-25): a simulator that stays below 30 fps with prefetch at
    the floor (VR, heavy scenery) runs at its own rate. After 30 s at the
    floor (`FLOOR_HOLD`; the floor is reached 8 s after the frame rate falls),
    on the first observation below the threshold, the mean of the frame rates
    below it seen there is taken as X-Plane's own rate, and the threshold
    becomes 0.9 of it (`OWN_RATE_MARGIN`), lowered by a quarter at most
    (`FLOOR_HOLD_STEP`), so a stall costs one step (30 to 22.5 fps) and a
    slower simulator is reached over two or three holds (30, 22.5, 16.9,
    12.7). A steady 25 fps gives an own rate of 25 and a threshold of 22.5.
    The own rate is forgotten after 30 fps or more for 10 s without a break.
  - An untrusted or missing frame rate opens it at once and clears the
    window; the mark and the own rate are kept.
  - Fixed constants, no settings: `FRAME_RATE_THRESHOLD` 30 fps, `CUT_AFTER`
    2 s, `RAISE_EVERY` 10 s, `REFERENCE_WINDOW` 10 s, halving, `RAISE_STEP`
    10%, `FLOOR` 10%, `FLOOR_HOLD` 30 s, `OWN_RATE_MARGIN` 0.9,
    `FLOOR_HOLD_STEP` 0.75. Accepted limits: within a session the own rate
    only goes down unless X-Plane holds 30 fps for 10 s; recurring dips can
    lower it, a bounded step each; and each visit above 30 fps for 10 s costs
    a descent of about two minutes when the frame rate falls again.
- **Display.** When a governor is loaded, the Processors pane draws a governor
  column beside its unit lines, from `GovernorStatus` (`light`, `limit`,
  `share`, `note`): whether it reads a frame rate and how much it limits,
  plus its note. `GovernorStatus::is_limiting` (light yellow or red) is the
  one statement of limiting, read by the column and `PrefetchState`. Its title is
  the governor's name, capitalised (`Frame Rate Governor`), and the line
  below it reads `waiting for X-Plane`, `active, open` or `active, limiting
  25%`. The column starts where the third column of the Scenery System and
  Caches panes does, its text one cell inside as theirs is; when that would
  cut a unit line it starts right after the longest one, and when even that
  leaves it less than 25 columns it keeps 25 at the right edge. It does not repeat the frame rate, which the
  Status pane shows. The column leads with a traffic light,
  `GovernorStatus`'s light, which every governor reports and the column
  draws as the coloured dot the Prefetch line's state has, in either
  symbol set (an emoji light stood out beside the other panes' lights):
  - grey: disabled, no signal input (X-Plane not started, paused, in replay
    or loading scenery, or the Web API off);
  - green: active, not limiting;
  - yellow: limiting;
  - red: limiting at its maximum (`FrameRateGovernor`: at the floor, 10% of
    the reference). The Prefetch line's state gains `Throttled (frame rate)`
  after `Paused (demand)`.
- **Log.** INFO when it engages (`Prefetch governor engaged: X-Plane below
  {threshold} fps, prefetch limited`), at each cut that lowers the limit
  (`still below {threshold} fps, prefetch limited further`), when it opens
  again (`X-Plane at {threshold} fps or more, prefetch open again`, or `no
  frame rate to trust, prefetch open again`), when a floor hold takes
  X-Plane's own rate (`X-Plane stays short of frames with prefetch at its
  floor, the frame rate there is taken as its own`) and when it forgets it
  (`X-Plane holds 30 fps or more, its own rate is forgotten`), each with the
  frame rate, the threshold in use, the limit and the reference as they
  apply; DEBUG at each step up (`Prefetch governor: raised`); the 60 s
  prefetch sample carries its state and limit.

As implemented: the rate applies to jobs of the tile-generation group
(`TokenBucket` in `executor::admission_rate`); the bucket holds at most one
second of the rate (at least one token), starts with none when a rate is set
from open, so a cut takes hold at once, and only a positive, finite rate
limits. A tile job held for a token takes no group permit, and one held for
a permit spends no token (the token is looked at before the permit and taken
after it). The executor wakes on a rate change or at the instant the next
token is due (`TokenBucket::due`), and only while a tile job waits for one.
`AdmissionControl` sends only a change, and counts admitted tile jobs
(`JobCounts::admitted_tiles`), which the driver reads each tick. The
reference is the session's high-water mark, as above; untrusted ticks clear
the measuring window, so a prewarm before X-Plane starts and the bursts of a
scene load do not set it. Prewarm (`run --airport`) goes through the prefetch
lane, so it is governed like prefetch. The driver opens the lane when it ends.
Whether prefetch runs is `BootstrapContext::prefetch_off`, read by `run`
(through `apply_session`) and by the `prefetch-governor` check; the service
orchestrator builds the governor and its driver in `start_prefetch`, only when
prefetch starts. `PrefetchState::Throttled` is decided by the governor's
light (yellow or red) and comes before `Holding (takeoff)`. The `Prefetch
sample` carries `governor` (`none`, `waiting`, `open`, `limiting` or
`maximum`) and `governor_limit` (0 while open).

## Testing

- Routing is a pure function, tested state by state.
- The scheduler's clock is an input: its tests decide at a given instant
  (`decide_at`, `still_sooner_at`, figures sampled with `record_at` and
  `seed_at`) or on a clock they move (`Scheduler::with_clock`, through
  `ComputeUnits::with_clock` in tests); production reads `Instant::now`
  once per decision and once per check at the send.
- The encode port without a worker: one GPU unit on `gpu_lanes` with
  published upload slots, the test taking each request off the queues and
  answering it beside the encode on its own thread (`futures::join!`, an
  inline blocking executor). The port's own mappings are pure functions
  (`after_turn`, `after_gpu`), as are the service's start-failure policy
  (`start_each`) and whether the CPU trial is wanted (`wants_cpu_trial`).
- The start trial and the scheduling are also driven through the real
  worker loop with fake processors (#419): no GPU and no timers. Those tests
  start worker and watch threads, so they are system tests, run by
  `make system-tests` and ignored otherwise.
- Bytes: a tile is what its unit alone makes. Tiles from the CPU are
  identical to `ispc`'s; tiles from a GPU to that kernel's reference.
- Preflight: when each GPU check applies (command, compressor, platform),
  what stops the run and what warns, and the registry's order.
- Configuration: the new values, lists of GPUs, and configurations written by
  0.5.1. The wizard's new steps. The dashboard's mapping: the units shown, a
  failed GPU's line, a GPU starting.
- GPU identity: every shape of X-Plane's GPU (a keyword or name meaning
  several adapters, identical names with and without PCI addresses, one card
  seen twice, a lone virtual adapter, `pci:` with and without the domain),
  `config gpu` through its pure functions, and the migration fold.
- The governor: `FrameRateGovernor` tick by tick on a fake clock (engaging,
  halving to the floor, stepping up with the raise clock and its cap, dips,
  reopening, the floor hold and the own rate, every untrusted case, nothing
  while open at 30 fps or more); the executor's token bucket and admission
  (tile jobs wait, GC jobs pass, a new limit or a token due wakes it, a job
  held for a token holds no permit), without sleeps; the preflight check;
  the governor column drawn only with a governor.
- Upload slots and the send: the slot table's rules (prefetch written ahead,
  the loan to demand, the hold, the valve at the grant) and
  `GpuEncoderChannel::send_tile` through the real worker loop with fake
  processors; the prefetch assembly bound; the hardware suites start a GPU
  unit as the service does.
- The hardware suites are ignored tests (`cargo test -- --ignored`). Each
  skips only when it finds no adapter to run on, and fails when the adapter
  it found cannot be opened or its unit does not start (a failed start trial,
  a unit not ready in time), so a suite never passes with nothing run.
- Flights before the PR: a scene load at EDDK and a cruise, on an iGPU (RADV,
  Mesa 26.2.4) and an RTX 5090, each with `ispc`, `gpu` and `auto`: FUSE
  p50 and p95, XEarthLayer's CPU, X-Plane's frame time, and the share of tiles
  per unit.

## Out of scope

- A rate cap on a GPU itself: the frame-rate governor limits prefetch, the
  work whose cost the sim feels; demand is never limited.
- Decoding chunk rows straight into a GPU upload slot: it would drop the
  4096 x 4096 image on the GPU route, but a hand-back needs that image.
- Running a build's unstarted helpers detached, so a finished tile never waits
  for a blocking thread to run a helper that finds no row (noted in the
  chunk-row build's review).

## Related

- [Chunk-Row Build](chunk-row-build-design.md): the CPU route
- [GPU Encoding](gpu-encoding-design.md): the GPU worker, channels, health,
  the BC1 kernels
- [DDS Implementation](dds-implementation.md): the encoder
- [Job Executor Design](job-executor-design.md): lanes, resource pools
