# Preflight Check Design

**Status**: Implemented
**Created**: 2026-09-07
**Issue**: #265

## Overview

Preflight is the ordered set of prerequisites XEarthLayer verifies before a
command does any work: the configuration exists and parses, packages are
installed, X-Plane's Custom Scenery directory can be found, macFUSE is present,
no other instance is already running.

It is a registry, not a sequence of conditionals. Each prerequisite is a named
value implementing one trait, registered in order, executed before command
dispatch. What it produces is not merely a pass or fail: the checks
progressively fill a **bootstrap context** holding the validated inputs the
command then launches from.

### Problem Statement

Before this framework, seven prerequisites were written inline at the top of
`commands/run.rs`. Three problems followed from that.

**The order was load-bearing and nothing recorded it.** The configuration
upgrade warning has to run after the first-run check, because it reads the
configuration file. The packages check has to run after configuration load,
because it consumes a configuration value. Neither constraint was written down
and no test protected either. The only way to discover one was to break it.

**Placement was wrong, and invisibly so.** `commands/run.rs` and
`commands/setup/wizard.rs` each answered the question "does this installation
exist" independently, both by testing whether the configuration file is
present. A prerequisite living inside `run` therefore governed only `run`. The
setup wizard, reached by a user whose installation was in a state `run`
rejected, would see the same state and conclude the user was new, then offer to
overwrite a working configuration.

**Every new prerequisite was another conditional in the same function.** Three
distinct outcome shapes already existed there, none of them named: act
silently, warn and continue, stop with an error. Two prerequisites that plainly
should have existed did not, because adding one meant growing a function that
was already doing too much. A missing macFUSE surfaced as an
opaque mount failure, and nothing at all prevented a second instance from
mounting the same paths.

### Goals

- Prerequisites are declared, named and individually testable.
- Execution order is explicit and asserted, not implicit in the shape of a
  function.
- One place answers "does this installation exist", for every command.
- The whole set can be inspected without side effects, so a diagnostic can
  report what would fail and why.
- Adding a prerequisite is a registration, not a new branch in `run`.

### Non-Goals

- **Not a dependency graph.** No topological sort, no reordering, no declared
  edges between checks. See [Operating Principles](#operating-principles).
- **Not service construction.** Preflight produces validated inputs.
  `service::builder`, `service::runtime_builder` and `ServiceOrchestrator`
  still own construction and consume those inputs.
- **Not a plugin system.** The extension points exist (see
  [Extension Points](#extension-points)) but nothing discovers or loads
  third-party checks today.

## Architecture

### Module Structure

The framework is generic and lives in the library. The concrete checks live in
the CLI, because what counts as a prerequisite is a property of the command
line tool rather than of the engine.

```
xearthlayer/src/preflight/
    check.rs      Preflight<C> trait
    types.rs      Status, Remedy<C>, PreflightError, RunOutcome
    runner.rs     Runner<C>, the execution engine
    context.rs    BootstrapContext

xearthlayer-cli/src/preflight/
    mod.rs        build_registry, enforce, check names, error mapping
    config.rs     FirstRun, LoadConfig, ConfigUpgradeWarning
    paths.rs      PackagesInstalled, ResolveCustomScenery, CustomSceneryExists
    system.rs     LogStartup, FdLimit, AirportIcao, MacFuseAvailable,
                  MountVolumeOwnership, NoRunningInstance
    migrate.rs    LayoutMigration, ConfirmLayout
    proposal.rs   The migration's decision table and guidance (pure)
    xworld.rs     XWorldProDetect, XWorldProOrder, XWorldProSetup,
                  ConfirmOrder (#213)
    gpu.rs        GpuDetect, GpuSelect (#475, #487)
    governor.rs   PrefetchGovernorCheck (#475)
```

The trait is public and unsealed in the library crate. A trait declared in a
binary crate cannot be implemented from anywhere else, and for the same reason
the framework owns its error type rather than naming `CliError`.

### The Trait

```rust
pub trait Preflight<C>: Send + Sync {
    fn name(&self) -> Cow<'static, str>;
    fn applies(&self, ctx: &C) -> bool { true }
    fn inspect(&self, ctx: &C) -> Status;
    fn remediate(&self, ctx: &mut C) -> Result<Remedy<C>, PreflightError> { ... }
}
```

Generic over the context it operates on. Check families working on different
contexts get their own registries rather than sharing one object every check
must fit. `Cow<'static, str>` for the name rather than `&'static str`, so a
check constructed at runtime can name itself.

### Outcome Types

```rust
pub enum Status {
    Satisfied,
    Warning(String),
    Unsatisfied { reason: String, remediable: bool, hint: Option<String> },
}
```

The three shapes that already existed in `run.rs`, now named. `Warning` reports
and continues. `Unsatisfied` with `remediable: false` stops the run.
`Unsatisfied` with `remediable: true` invites `remediate`.

`Remedy<C>` carries an optional message and a list of further checks to
register. `PreflightError` reports a remediation failure and can carry the
underlying error, so a caller can downcast and rebuild a richer error than a
message string.

### The Bootstrap Context

```rust
pub struct BootstrapContext {
    command: Cow<'static, str>,
    airport: Option<String>,
    requested_compressor: Option<CompressorKind>,
    config: Option<ConfigFile>,
    install_location: Option<PathBuf>,
    custom_scenery_path: Option<PathBuf>,
    gpu_inventory: Option<GpuInventory>,
    gpu_plan: Option<UnitPlan>,
    prefetch_flags: (bool, bool),
    governor: Option<GovernorChoice>,
    // and the X-World Pro detection, the order answer, the startup warnings
}
```

`compressor()` is the session's compressor: `run --compressor` first, then
`texture.compressor`. The GPU checks and `run` both read it, so the flag cannot
select an encoder that preflight did not prepare.

`prefetch_off()` says why prefetch does not run this session (`--no-prefetch`,
`--no-cache`, then `prefetch.enabled`), which `run` and the `prefetch-governor`
check both read; `governor()` is a choice, never a governor: the orchestrator
builds it.

A concrete struct with accessors, not a type-keyed store. That choice is
deliberate: a concrete struct states the pipeline's whole contract in one
definition, the compiler enumerates every reader, and an unfilled field is
greppable. A dynamic bag hides all three.

Every contributed field is `Option` until its check has run. It holds library
types only: a `clap` dependency here would make the context unusable outside
the binary, which is exactly the coupling the generic trait exists to avoid.

## Operating Principles

These are the rules the design rests on. Breaking one does not merely make the
code less tidy, it removes a property something else depends on.

### 1. Registration order is execution order

There is no dependency graph, no reordering and no declared edges. The registry
is a `Vec` walked front to back.

Most checks only contribute, so their order is genuinely free. A few must read
a value an earlier check contributed, and that is a real constraint the
framework does not remove. What it does is make the failure legible: see
principle 4.

The order is asserted by test (`registration_order_reproduces_what_run_did_inline`).
It was load-bearing and undocumented before; now it is load-bearing and stated.

### 2. Inspection is pure

`inspect` must have no side effects. This is the contract the whole design
rests on, because `Runner::report` calls `inspect` and nothing else. A check
that mutates during inspection would change a user's installation as a side
effect of their asking for a diagnostic.

Logging is permitted, since it changes nothing the program depends on.
Anything else is not.

A test registers a check that panics if remediated and runs the registry in
report mode, so the contract is covered rather than merely documented.

### 3. Remediation is verified

After `remediate` returns, the runner calls `inspect` again. Since inspection
is pure, that second read costs nothing.

Two things follow. A remediation that claims success without fixing anything is
caught rather than believed. And a single check can *resolve* a value during
remediation and then *judge* it, which is how `PackagesInstalled` resolves the
install location and then rejects it when the directory does not exist.

One attempt, then a verdict. There is no retry loop, so a check that cannot fix
itself cannot spin.

### 4. Checks never call one another; absence is named

A check reads what it needs from the context and contributes what it owns. It
never invokes another check and declares nothing about one.

When a check reads a value that is absent, it must return
`Status::Unsatisfied` naming that value, never unwrap it:

```rust
fn inspect(&self, ctx: &BootstrapContext) -> Status {
    if ctx.config().is_none() {
        return Status::unsatisfied("configuration has not been loaded");
    }
    ...
}
```

This is what makes principle 1 safe without a dependency graph. A misordered
registry produces `packages-installed: configuration has not been loaded`
rather than a panic three steps downstream, and the message names both the
check and the thing it lacked.

An earlier draft of this design added `requires()` and `provides()`
declarations validated at registry construction. They were dropped: they were a
dependency graph wearing a lighter coat, and they reintroduced exactly the
inter-check coupling the trait exists to avoid. The residual risk, that a
misordering is caught on first execution rather than at construction, is closed
by the completeness test.

### 5. The context carries inputs, not services

Resolved paths, the loaded configuration, detected hardware. Not constructed
services. Preflight establishes preconditions; it does not start XEarthLayer.

The line matters because `service::builder`, `service::runtime_builder` and
`ServiceOrchestrator` already own construction. A context that carried
constructed services would make preflight responsible for startup, and the two
would drift into doing the same job.

### 6. Platform exclusion is runtime, not `#[cfg]`

`MacFuseAvailable` compiles on every platform and is excluded off macOS through
`applies()`:

```rust
fn applies(&self, ctx: &BootstrapContext) -> bool {
    cfg!(target_os = "macos") && ctx.command() == "run"
}
```

`cfg!` is an expression evaluating to a constant. `#[cfg]` is an item attribute
that removes code from compilation entirely, and code removed from compilation
is never type checked on the other platform, which is how a macOS path rots
unnoticed until someone builds on a Mac. Here Linux compiles the check and runs
its tests, and the platform assertion follows the target so the test is
meaningful on both.

Prefer this wherever the cost is a branch rather than a genuinely absent API.

### 7. Prefer injection over ambient state

Every check that touches the environment takes its source as a constructor
parameter: `LayoutMigration::automatic` (the legacy directory and the target
layout), `FirstRun::with_paths`, `LoadConfig::with_path`,
`ResolveCustomScenery::with_detector`, `FdLimit::with_limits`,
`XWorldProOrder::new` (a `ConfirmOrder` and the accepted-order file),
`MacFuseAvailable::with_probe`, `MountVolumeOwnership::with_probe`,
`NoRunningInstance::with_liveness` and `GpuDetect::new` (the detector).

No test reads a real `$HOME`, probes for a real X-Plane installation, or
depends on which PIDs happen to exist on the machine running it. Two of these
were added specifically to remove races: `FdLimit` reading the real process
limit would race every other test that raises it, and the liveness predicate
would otherwise depend on PID reuse.

## The Registry

`build_registry()` in `xearthlayer-cli/src/preflight/mod.rs`. Order reproduces
what `run.rs` did inline, and the first four entries carry the ordering
constraints described above.

The "Applies to" column is each check's `applies()`.

| # | Check | Applies to | Purpose |
|---|-------|------------|---------|
| 1 | `layout-migration` | Every command except `migrate` | Moves a pre-0.5.0 installation onto the platform-native layout (copies `config.ini`, pins the rest); first, because `first-run` reads the configuration at the resolver's path |
| 2 | `first-run` | `run` | No configuration and no packages means a fresh install; packages count in the default packages directory and in the pre-0.5.0 one |
| 3 | `load-config` | `run` | Loads the configuration, contributes it |
| 4 | `log-startup` | `run` | Writes the version banner to the log |
| 5 | `fd-limit` | `run` | Raises the soft file descriptor limit to the hard limit; best effort, never fatal |
| 6 | `config-upgrade` | `run` | Warns when settings are missing or deprecated |
| 7 | `packages-installed` | `run` | Resolves the install location (`ConfigFile::packages_dir`, as the package commands do), requires it exists |
| 8 | `resolve-custom-scenery` | `run` | Resolves X-Plane's Custom Scenery path |
| 9 | `custom-scenery-exists` | `run` | Requires that path to exist |
| 10 | `xworld-pro-detect` | `run` | Contributes the X-World Pro detection to the context when `packages.xworld_pro` is on; with it off, hints when X-World Pro is installed |
| 11 | `xworld-pro-order` | `run` with `packages.xworld_pro` on | Every enabled XEL entry that will load must come after every enabled X-World Pro layer that resolves (the topmost XEL entry and the lowest layer are named); reads the detection |
| 12 | `xworld-pro-setup` | `run` with `packages.xworld_pro` on | Warnings only (ortho library, mesh variants, install links, broken entries); reads the detection |
| 13 | `airport-icao` | `run` with `--airport` | Validates `--airport` |
| 14 | `macfuse-available` | `run`, macOS only | Requires macFUSE |
| 15 | `mount-volume-ownership` | `run`, macOS only | Refuses a Custom Scenery drive that ignores ownership, where fskitd cannot mount (#369) |
| 16 | `no-running-instance` | `run` | Refuses a second concurrent instance |
| 17 | `gpu-detect` | `run` when the session's compressor is `gpu` or `auto` (on macOS only `gpu`); `setup` and `config gpu` except on macOS; `diagnostics` | Enumerates the GPU adapters once and contributes them (`GpuInventory`) (#475) |
| 18 | `gpu-selection` | `run` with `gpu` or `auto` | Plans X-Plane's GPU and the GPUs XEarthLayer encodes on (`UnitPlan`), contributes it and logs the startup line; stops the run on what cannot run, warns on the rest (#475, #487) |
| 19 | `prefetch-governor` | `run` while prefetch runs (`BootstrapContext::prefetch_off()` is `None`) | Chooses the prefetch governor (`GovernorChoice::FrameRate`) and contributes it; never warns, a frame rate not yet arrived being the governor's normal state (#475) |

Two positions are themselves load-bearing.

**`log-startup` is fourth.** It is an action rather than a test, and it is in the
registry because its position is what matters: after the configuration loads,
and before anything that can reject the run. A failed startup is exactly when a
support log needs to record which build produced it. Moving it behind the
checks that can fail loses the banner from every failed run, which is what
happened during development and was caught only by diffing against a binary
built from the previous commit.

**`no-running-instance` follows every check of the installation, and only the
GPU checks and the governor's choice follow it.** The lock is claimed only for a
run whose installation is ready. The GPU checks come after it so that a second
instance is refused before it waits for an enumeration (which can take 30
seconds on a host with several GPUs); a run they stop leaves its lock, as every
run does, and the next start clears it as stale. The governor's choice comes
last: it waits for nothing and matters only to a run that goes ahead.

### X-World Pro checks (#213)

The three `xworld-pro-*` checks (user guide: `docs/x-world-pro.md`) live in
`xearthlayer-cli/src/preflight/xworld.rs`; the detection and the rules behind
them are in `xearthlayer/src/xworld_pro/` (`detect`, `packs`, `coverage`,
`findings`). Detection reads `scenery_packs.ini` and resolves each X-World Pro
folder with `std::fs::metadata`, so copied and symlinked folders are alike.

`xworld-pro-detect` is the only one that contributes: its `remediate` stores a
`xearthlayer::xworld_pro::Detection` in `BootstrapContext`, and with the setting on, `inspect`
returns `Unsatisfied` (remediable) until it is there; with it off it returns the
hint `Warning` or `Satisfied` and never contributes. The other two read it
and return `Unsatisfied` naming it when absent. The overlay build later reads
the same coverage through `OrchestratorConfig.xworld_pro`, so the continents
the user is told about are the ones left out. Startup and the `packages`
commands share one rule, `xworld_pro::overlay_plan` (`Remove`, `Except`, `All`).

`xworld-pro-order` takes an injected `ConfirmOrder` (the pattern of
`migrate.rs`). A violation is a remediable `Unsatisfied`; `remediate` asks the
confirmer for `Stop`, `Continue` or `ContinueUnasked`. Both continues record
the answer in the context so re-inspection returns `Warning`; `Continue`, a
choice the user made, is also remembered as a SHA-256 of `scenery_packs.ini`
in `paths::xworld_order_accepted_file()`, and a later inspection whose file
matches returns `Warning` without asking. `AskUserOrder` asks only when stdin
and stderr are both terminals (`can_ask`), draws the problem and the keys on
stderr, and reads one key (`s`, Escape or Ctrl+C stop, `c` continues); with no
terminal, or under `cfg!(test)`, it answers `ContinueUnasked`, so no test or
script blocks (#326). `xworld-pro-setup` never fails a run.

The CLI's reporter prints each warning to stderr, logs it at WARN with the
check's name, and keeps it in `BootstrapContext::startup_warnings`. `run`'s
dashboard replaces the screen the warnings were printed on, so the Status pane
shows their count and points at the log.

### GPU checks (#475, #487)

The two checks live in `xearthlayer-cli/src/preflight/gpu.rs`; the rules
behind them are in `xearthlayer::system` (`GpuInventory`, `plan_gpus`,
`EncoderPolicy::plan_units`, `UnitPlan`). The design is in
[Compute Scheduling](compute-scheduling-design.md#preflight).

`gpu-detect`'s detector is injected through `RegistryEnv::detect_gpus`
(`detect_with_spinner` for real: a spinner on stderr, only on a terminal, while
wgpu enumerates), so no test enumerates. `inspect` never enumerates;
`remediate` does, once, and contributes the `GpuInventory`. Because `setup`
(not on macOS) and `diagnostics` enumerate in preflight, the spinner shows
before the wizard's banner, even if the user then cancels. `gpu-detect` also
applies to `xearthlayer config gpu` (not on macOS), whose questions read the
inventory; `config gpu` refuses a running `run` after it, and checks again
just before it saves.

`gpu-selection` plans in `inspect` to judge the settings (the policy is pure).
Under `gpu` it refuses (`Unsatisfied`, not remediable) an entry of
`gpu.devices` that matches no adapter or no GPU at all; under either
compressor it refuses two entries that resolve to one adapter. A refusal's
hint names `xearthlayer config gpu` (`SELECTION_HINT`). Otherwise it is
`Unsatisfied`, remediable, until the plan is contributed; `remediate`
contributes it and logs the startup line at info, naming X-Plane's GPU and the
GPUs XEarthLayer encodes on. Once contributed, everything the plan warns about
(entries skipped as X-Plane's, several discrete GPUs with `gpu.xplane_device`
unset, #203's warning per GPU, `auto` with no GPU left or with an entry that
matches nothing) is one `Warning`, a line each, so `startup_warnings` counts the
check once. A missing inventory is `Unsatisfied`, naming `gpu-detect`. On macOS
with `auto` nothing is enumerated, and `gpu-selection` plans the CPU alone with
no adapters.

The readers: `run` pairs the inventory and the plan in one `SessionGpus`
(`with_session_gpus`) and passes it to `ServiceConfig::gpus` inside
`OrchestratorConfig`; `SessionGpus::new` refuses a plan that names an adapter
the inventory does not hold, and a plan naming a GPU with no inventory stops
the run saying `gpu-detect` did not run (`GPU_DETECT_DID_NOT_RUN`). The
service opens the planned GPUs and never enumerates or selects; the setup wizard's GPU
step and `xearthlayer diagnostics` read the inventory. Creating a GPU's device
and starting its worker is construction, not a check: a failure stops `gpu`,
and `auto` warns and leaves that GPU out. The start trial is a measurement,
not a check: each GPU's worker runs it on its own thread before its first tile,
from the moment the service starts while the ortho mount is being built (under
`auto` the CPU encodes meanwhile; under `gpu` tiles wait for it). A run that `gpu-selection` refuses leaves its
instance lock like any finished run, cleared as stale (by its PID) on the next
start.

### Prefetch governor check (#475)

The check lives in `xearthlayer-cli/src/preflight/governor.rs`, the governors
in `xearthlayer::prefetch::governor`. `applies` reads `prefetch_off()`, so
`--no-prefetch`, `--no-cache` and `prefetch.enabled = false` all skip it, and
it applies to a `run` whose configuration is not yet loaded so that `inspect`
can name it. `inspect` names a missing configuration (not remediable), else is
`Unsatisfied`, remediable, until a governor is chosen; `remediate` contributes
`GovernorChoice::FrameRate`. `run` passes the choice in
`OrchestratorConfig::governor` (`apply_session`), and
`ServiceOrchestrator::start_prefetch` builds the governor and its driver only
when prefetch starts. A frame rate that has not arrived (X-Plane not started,
the Web API off) is the governor's waiting state, so the check never warns.
The design is in
[Compute Scheduling](compute-scheduling-design.md#frame-rate-governor-extension-decided-2026-12-16).

### Execution

`preflight::enforce` runs before command dispatch in `main()`, so `run` and
`setup` receive the same answer about whether the installation exists.

`configure_allocator()` is the documented exception. It must precede all
allocation and thread creation, so it cannot be a registry entry executed after
argument parsing. It stays as the first statement of `main()`.

## Adding a Check

### 1. Name it

Add a constant to `preflight::names`. Constants rather than literals because
`to_cli_error` dispatches on them, and a duplicate name would silently reroute
one check's error to another. A test asserts they are unique.

### 2. Write the check

```rust
pub struct SomethingRequired {
    probe: PathBuf,
}

impl Preflight<BootstrapContext> for SomethingRequired {
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(names::SOMETHING_REQUIRED)
    }

    fn applies(&self, ctx: &BootstrapContext) -> bool {
        ctx.command() == "run"
    }

    fn inspect(&self, ctx: &BootstrapContext) -> Status {
        let Some(config) = ctx.config() else {
            return Status::unsatisfied("configuration has not been loaded");
        };
        if self.probe.exists() {
            Status::Satisfied
        } else {
            Status::unsatisfied(format!("{} is missing", self.probe.display()))
                .with_hint("Run 'xearthlayer init' to create it.")
        }
    }
}
```

Take any environment source as a constructor parameter, per principle 7. If the
check is test-only in its injected form, gate that constructor with
`#[cfg(test)]`: the project lints with warnings denied, so an unused
constructor fails the build.

### 3. Decide whether it remediates

Implement `remediate` only if the check can fix the problem or contribute a
value. Return `Status::unsatisfied(...).remediable()` from `inspect` to invite
it. Remember principle 3: after remediation the check is inspected again and
must then be satisfied, or the run stops.

Return `PreflightError` from `remediate` only for a genuine failure to act. If
the failure has a richer error type the CLI should render, attach it with
`.with_source(e)` and add an arm to `remediation_to_cli_error`.

### 4. Register it

Add it to `build_registry_with`, in the position its ordering constraints
require, and update the expected order in
`registration_order_reproduces_what_run_did_inline`. That test failing is the
intended prompt to think about position.

If the check reads the environment, add its source to `RegistryEnv` rather than
taking it from a default. The struct exists so that a test fabricating an
environment is told by the compiler everything it has to fabricate. A check
excluded on the test machine's platform is the case to watch: it will not run
through the registry there, so assert its satisfied path directly as well.
`the_fabricated_environment_satisfies_the_macos_only_check_too` is that
assertion for macFUSE.

### 5. Map its failure

By default an unsatisfied check becomes `CliError::Config` with the reason and
hint. Add an arm to `to_cli_error` only if it needs a different variant.

### 6. Test it

Against a fabricated context, never a real environment:

- satisfied and unsatisfied paths
- `applies` for the commands it should and should not govern
- if it reads a contributed value, that it **names** the value when absent
  rather than panicking
- if it remediates, that inspection is satisfied afterwards

## Extension Points

### Registrations from a remedy

`Remedy<C>` carries `register: Vec<Box<dyn Preflight<C>>>`. The runner walks the
registry by index rather than by iterator, so entries appended during execution
are picked up at the tail.

Nothing uses this yet. It exists so that a future plugin discovery check can
contribute further checks without the registry knowing plugins exist. Appending
at the tail is what keeps execution a straight line: nothing is ever spliced in
ahead of a check that has not run, and because system checks register first,
anything a discovery check contributes necessarily runs after all of them.

### New context types

`Preflight<C>` is generic and `Runner<C>` is one registry per context type.
A different family of startup work, operating on a different accumulating
context, gets its own `Runner` rather than being forced into
`BootstrapContext`.

### What is deliberately absent

Plugin discovery, dynamic loading, ABI stability, trait versioning, priority
overrides and cross-stage dependencies. Deregistration exists only as removal by
name, for tests.

## Error Mapping

`to_cli_error` dispatches on the check name. This is a deliberate temporary
seam and the one piece of the design that is not principled.

Two errors are not plain messages. `CliError::NeedsSetup` prints a welcome and
**exits 0**, because a fresh installation is not a failure.
`CliError::NoPackages` renders installation guidance built from the resolved
install location. Neither survives a generic "reason plus optional hint"
rendering, and both had to be preserved exactly while the framework was
introduced.

It disappears once those two messages are free to change, at which point every
check maps uniformly.

## Testing Strategy

Three tests carry more weight than the rest.

**Completeness.** `the_bootstrap_pipeline_fills_every_context_field` runs the
whole registry over a fabricated environment and asserts no `BootstrapContext`
field is still `None`. This proves the pipeline actually produces a launchable
context, and it fails if a field is added with no check to fill it. It is what
replaced the `requires`/`provides` declarations described in principle 4.

**Order.** `registration_order_reproduces_what_run_did_inline` pins the
sequence. Adding a check makes it fail, which is the point.

**Applicability.** `setup_does_not_inherit_runs_prerequisites` asserts that no
`run` prerequisite applies to `setup`, since `setup` exists to create the state
those checks require.

### What tests cannot see

The suite has no visibility into terminal output. When changing anything a user
reads, build a binary from the base commit and diff the scenarios directly.
That is what caught the `log-startup` regression, which 66 passing tests did
not.

## Related

- `docs/dev/design-principles.md`: SOLID and TDD expectations
- `docs/dev/job-executor-design.md`: the job and task traits, a comparable
  trait-plus-registry design at a different layer
- `docs/macos.md`: the macFUSE installation and approval flow that
  `macfuse-available` points users at
