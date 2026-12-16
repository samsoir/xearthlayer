# Compute Scheduling Design

**Status**: Implemented (0.5.2)
**Created**: 2026-12-15 (approved and written into the repository)
**Issues**: #475 (phases 3 to 5), #464 (part 2), #477 (the compute library), #484, #486, #487

## Summary

XEarthLayer encodes each tile on one compute unit: the CPU, or one of the
GPUs the user selected. With `texture.compressor = auto` a scheduler decides,
tile by tile, which unit will finish it first, from figures it measures in the
running session: each GPU's latency for a lone tile and its period under a
backlog, and the CPU's time to compress a tile on one thread. A start trial
gives each GPU its first figures and picks its faster BC1 kernel. The
dashboard gains a Compute pane with one line per unit XEarthLayer uses, each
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
- **`L`**: a GPU's latency for a lone tile: the process time of tiles begun
  with no other in flight.
- **`P`**: a GPU's period under backlog: the time between completions while
  its worker had more work.
- **`C`**: the CPU's time to compress one tile on one thread (decode is left
  out: both routes decode on the CPU).
- **`ahead`**: what a GPU must finish before a new tile: tiles routed to it
  and not yet taken, tiles in flight, and at most one prefetch tile (the worker
  never preempts).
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
does. A started unit's index is its place among the units started, so a GPU
`auto` left out leaves no gap.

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

As implemented: the estimates (`RunningEstimate`) move a fifth of the way to
each sample, 89% of a step after ten tiles. `L` is taken from tiles begun
with nothing in flight, `P` from a finish that followed another while the
worker had more work (an idle worker has no backlog, so the wait for work is
never a period), and `C` from each CPU tile's compress time, summed over its
threads. While `C` has no figure, a demand tile goes to a GPU only when
nothing is ahead of it (see Routing). The CPU trial (`xel-cpu-trial`) runs
only with `auto` and a GPU; one that times nothing seeds nothing and logs a
warning, and `C` then comes from the CPU's first tiles. A GPU's trial times
each BC1 kernel; a kernel whose trial tile fails in time is left out with a
warning and the GPU carries on with the others. The GPU fails only when every
kernel fails, the trial panics or times no tile, or a tile runs past the
deadline; after a panic or a late tile its device is leaked, never dropped. The start trial
runs with `gpu` too, to choose the kernel; there, tiles that arrive during
the trial wait for it (the queue-age valve bounds the wait), where `auto`
sends them to the CPU.

## Routing

One pure function from the scheduler's state to a decision, tested state by
state.

- **A demand tile, with `auto`**: for each healthy GPU whose trial is done,
  the expected finish is `L + P x ahead`. The soonest GPU takes the tile if
  its expected finish beats `C`; otherwise the CPU does, on the CPU permit the
  build task already holds. `C` is one thread's figure even though a CPU build
  may borrow helpers (decided 2026-12-15): the GPU takes a tile whenever it is
  comparable, and leaves X-Plane its cores, since XEarthLayer's idle permits
  are not necessarily idle cores while the simulator runs.
  While `C` has no figure yet (the CPU's trial has not finished, or failed),
  a demand tile goes to the soonest GPU only when nothing is ahead of it, and
  to the CPU otherwise, which gives `C` its first figure: a scene load at the
  start of a session never queues on one GPU.
- **The decision is made before the tile is assembled**, and reserves its
  place (an atomic count per unit), so concurrent decisions see one another
  and a send never waits with `auto`. The CPU route is the chunk-row build,
  with no 4096 x 4096 image; the GPU route assembles the image the GPU needs.
  If at the send the GPU's expected finish no longer beats `C`, the image is
  encoded on the CPU, byte for byte what `ispc` makes.
- **A prefetch tile**: the soonest healthy GPU, waiting for that unit's
  prefetch channel. The prefetch lane's CPU pool encodes only when no GPU is
  healthy.
- **#420's queue-age valve stays** as the backstop for a GPU that stalls.
- **One routing record per encoded tile**: unit, lane, and outcome (GPU; CPU
  because sooner; CPU after a failure or the valve). A tile whose job is
  cancelled before any encode (during the slot wait, or queued and never
  taken) records nothing. The Compute pane's counters and the `GPU encode
  sample` line read these records.

This replaces #502's one-slot demand channel in `auto` (#464's part 2).

As implemented: the decision and the check at the send take one lock
(`Scheduler::decide`), so each decision sees the reservations made before
it. `ahead` for a demand tile is the demand tiles waiting plus the tiles in
flight; for a prefetch tile, all tiles waiting plus those in flight. A tile
the check at the send moves to the CPU is recorded as `(Gpu(n), lane,
CpuSooner)` and counted as `rerouted` on that GPU's sample line. The channel
send never waits with `auto` (a full channel hands the tile back as `GPU
busy`); the claim of an upload slot may wait, and that wait is part of the
tile's wait for the GPU. Under `gpu`, while no GPU has finished its trial,
tiles go to the first healthy GPU and wait for its trial.

## Level 0 copied by the caller (#486)

The caller copies its level 0 into a free upload slot on its own thread,
under the CPU permit it holds; the worker only records and submits. The
caller keeps its image, for a hand-back. A slot is claimed and released with
the tile's resource set (#425's `free_set`), and #421's ordering is kept.

As implemented (`dds::gpu_upload`): a slot is one of the worker's two
resource sets, and both sets are made, and published as slots, before the
first tile. At most one slot is held for prefetch, and a freed slot goes to
the oldest demand caller first. The wait for a slot is the tile's wait for
the GPU, which the queue-age valve judges from the claim. The slot table
enforces ownership: a slot is free, claimed by a caller, or taken over by
the worker with the tile, and publishing one a caller holds is a debug
assertion. A slot whose mapped buffer cannot be written fails that GPU (the
tile goes to the CPU). Once the GPU has failed no set is published again,
and republishing never waits: a set whose map has not answered is made
again, and a set that cannot be made again fails the GPU. The slots close at
every end of the worker, and a worker that unwinds fails its GPU.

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
    name); the wizard writes the full name. Left empty (the default),
    XEarthLayer assumes X-Plane renders on the discrete GPU when there is
    exactly one, and on the integrated GPU when there is no discrete GPU.
    With several discrete GPUs it cannot tell, so `auto` uses none of them and
    logs one line saying to set `xplane_device` or run the wizard.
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
  `gpu.devices` (a 0.5.1 file with `gpu_device = integrated` reads as
  `devices = integrated` and selects the same GPU). The upgrader's folds move
  only particular values, so a moved-key rule is added: the parser reads the
  old key into the new one unless the new one is set, and `config upgrade`
  writes it so.
- **On macOS the `[gpu]` section is neither written nor read.** A Mac has one
  GPU, and X-Plane renders with it: `config init`, the wizard and
  `config upgrade` do not add the section, a 0.5.1 file's
  `texture.gpu_device` is dropped there, `auto` encodes on the CPU, and `gpu`
  (a comparison mode) uses that one GPU with #203's warning.
- **`gpu` forces the GPU**: every tile to a GPU (the soonest listed one), the
  CPU only after a failure or the valve, and the demand channel back to
  `WhenFull::Wait` and `CHANNEL_CAPACITY`: the behaviour before #502, kept for
  comparison. The CHANGELOG says that the overflow to the CPU lives in `auto`.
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
(a `MovedKey { from, to }`). An empty old value moves nothing (`gpu.devices`
stays `auto`), and `config upgrade` reports each move as
`texture.gpu_device = <value> is now gpu.devices = <value>`. On macOS the
`[gpu]` keys do not apply (`ConfigKey::applies_on`), so `config list` omits
them and `config set` refuses them with a message. `gpu.xplane_device` holds
one GPU and is refused with a comma. A name selects the adapter named
exactly (ignoring case) before the first whose name contains it, so
`RTX 4070` is not taken for an `RTX 4070 Ti`. The wizard asks the X-Plane
question only with two or more real GPUs (a software rasteriser is not one
here); it saves `gpu.xplane_device` only when the name reads back to the
GPU the user chose, is shared by no other real GPU and holds no comma, and
otherwise leaves it empty and says why (several discrete GPUs then mean
`auto` uses none of them). It writes a `gpu.devices` list only when the list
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
- Both are registered last, after `no-running-instance`, so a refused second
  instance never waits for an enumeration.
- **The service builds what the plan names.** It receives the adapters and
  the plan through `OrchestratorConfig` and never enumerates or selects.
  Creating a GPU's device and starting its worker is construction, not a
  check: when it fails, `gpu` stops the run, and `auto` leaves that GPU out
  with a warning and carries on with the other units (the CPU when none is
  left).
- The start trial is not a preflight check: it is a measurement each worker
  takes after the mount.

As implemented: the checks live in `xearthlayer-cli/src/preflight/gpu.rs`
(`GpuDetect`, `GpuSelect`), the rules in `xearthlayer::system`
(`GpuInventory`, `plan_gpus`, `UnitPlan`). The adapters travel as a
`GpuInventory` (each adapter described and openable) and the plan as a
`UnitPlan`, both in the bootstrap context and then in `ServiceConfig`
(`gpu_inventory`, `gpu_plan`). `gpu-selection` plans in `inspect` (the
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

A **Compute** pane between Scenery System and Input/Output, as tall as the
units it shows plus two lines. It shows only the units XEarthLayer uses: the
CPU line always (it decodes every tile, and with `ispc` it is the only line),
and the GPUs XEarthLayer selected and started this session; never the GPU
that renders X-Plane or other adapters in the machine. A GPU that failed this
session keeps its line, in red, with the reason.

```text
┌ Compute ─────────────────────────────────────────────────────────────┐
│ CPU    32 thr      ██▓▓░░░░░░  38% ▂▃▅▇▅▃  dem 12/s  pre  0/s  wait 0 │
│ GPU 1  Radeon 890M ████▓▓▓░░░  71% ▃▅▇▇▆▅  dem 28/s  pre 64/s  wait 1 │
│ GPU 2  RTX 5070    failed: device lost (Unknown), tiles on CPU        │
└──────────────────────────────────────────────────────────────────────┘
```

- The meter is split by lane, in two colours (demand, prefetch). The CPU's
  load is CPU permits in use over capacity, both lanes, borrowed permits
  included. A GPU's load is the share of the window with tiles in flight,
  split by lane by tile time.
- The sparkline is 12 cells of one second, as the Prefetch pane's.
- `dem` and `pre`: tiles encoded per second on that unit, by lane. `wait`:
  tiles routed to that unit and not yet taken.
- A GPU shows "starting" while its trial runs. The kernel chosen is not on the
  line (it is logged at info and shown by `xearthlayer diagnostics`).
- The Status pane keeps one summary line: `Encoding  auto: CPU + 2 GPUs` (or
  `ispc`, `gpu: Radeon 890M`, ...), with #203's warning for a shared GPU.
- The data reaches the dashboard as a `ComputeSnapshot` through
  `ServiceOrchestrator`, read every tick. The `GPU encode sample` log line
  gains `device`.

As implemented: the CPU's `wait` is always 0, as a CPU tile is built under
the permit its task holds. The Status pane's Encoding line counts failed
GPUs (`1 of 2 GPUs failed`, or `tiles on CPU` when none is left), whose
reasons are on their Compute lines. The `GPU encode sample` line also gains
`rerouted`.

## Failure

A GPU that fails (#420's rules: a caught panic, a device lost, three misses
in a row, a worker gone) leaves the schedule for the session, with its
Compute line in red. Its queued tiles come back to their callers and are
encoded on the CPU; later tiles are routed among the units still healthy.
Because routing happens before assembly, a tile routed to the CPU after a
failure takes the chunk-row build, not a 4096 x 4096 image.

A planned GPU that cannot be started (its device or its worker) stops a `gpu`
run, after the GPUs already started are stopped and their workers joined;
under `auto` it is left out with a warning.

## Testing

- Routing is a pure function, tested state by state.
- The start trial and the scheduling are driven through the real worker loop
  with fake processors (#419): no GPU and no timers.
- Bytes: a tile is what its unit alone makes. Tiles from the CPU are
  identical to `ispc`'s; tiles from a GPU to that kernel's reference.
- Preflight: when each GPU check applies (command, compressor, platform),
  what stops the run and what warns, and the registry's order.
- Configuration: the new values, lists of GPUs, and configurations written by
  0.5.1. The wizard's new steps. The dashboard's mapping: the units shown, a
  failed GPU's line, a GPU starting.
- Flights before the PR: a scene load at EDDK and a cruise, on an iGPU (RADV,
  Mesa 26.2.4) and an RTX 5090, each with `ispc`, `gpu` and `auto`: FUSE
  p50 and p95, XEarthLayer's CPU, X-Plane's frame time, and the share of tiles
  per unit.

## Out of scope

- A rate cap on a GPU, for the CPU slowdown a shared-memory iGPU causes (#475
  measured 30 to 40% on one iGPU and 4.7 to 12% on another): only if flights
  show a frame-time cost.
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
