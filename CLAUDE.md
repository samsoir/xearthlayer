# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

**XEarthLayer** is a Rust implementation inspired by AutoOrtho, providing on-demand satellite imagery streaming for X-Plane via a FUSE virtual filesystem. It downloads satellite imagery tiles as X-Plane requests them, eliminating the need for massive pre-downloaded scenery packages.

**Core Concept**: Creates a passthrough virtual filesystem that overlays real scenery files while generating DDS textures on-demand when X-Plane requests them.

**Current Status**: Functional and tested with X-Plane 12. Scene load times reduced from 4-5 minutes to ~30 seconds with parallel tile generation.

## Design Principles

**IMPORTANT**: This project follows SOLID principles and Test-Driven Development (TDD). See `docs/dev/design-principles.md` for details.

**All code must**:
- Be developed using TDD (write tests first)
- Follow SOLID principles (traits for abstraction, dependency injection)
- Be testable in isolation with mock support
- Maintain minimum 80% test coverage (target 90%+)

## Architecture

### Implemented Components

1. **FUSE Layer** (`xearthlayer/src/fuse/fuse3/`)
   - `Fuse3OrthoUnionFS` - The single FUSE mount: all ortho sources (patches + packages)
     merged into one union filesystem. The earlier `Fuse3PassthroughFS` and
     `Fuse3UnionFS` implementations were deleted in #233 once they became unreachable.
   - All FUSE operations run asynchronously on the Tokio runtime
   - Shared traits: `FileAttrBuilder`, `DdsRequestor` (SOLID: Interface Segregation)
   - Pattern matching for DDS files: `{row}_{col}_ZL{zoom}.dds`
   - macFUSE readout (#362, diagnostics and log only): the volume is looked up in the mount table (`system::macfuse_mounts_in`, the `fskit` flag on the `mount(8)` line), never asked of fuse3, so `xearthlayer diagnostics` gets the same answer from its own process. After mounting on macOS, `MountManager` waits up to 2 s for the volume and logs `macFUSE FSKit volume mounted` with the macFUSE version (`system::macfuse`, `CFBundleShortVersionString` from the bundle's `Info.plist`), warning when it is missing or lacks `fskit`. The mount folder name is `manager::ORTHO_MOUNT_FOLDER`. The macFUSE smoke tests assert FSKit through the same parser
   - The panic hook (`panic.rs`) reports and never unmounts (#418): it runs before anyone knows whether a panic will be caught, and nearly all are. A main-thread panic unmounts through `MountManager`'s drop as `run` unwinds; the dashboard's startup thread hands its panic to the main thread (`tui_app.rs` `wait_for_init`). See `docs/dev/fuse-filesystem.md` "Panics and the Mount"
   - Virtual DDS files open with `FOPEN_DIRECT_IO` on Linux so every read reaches the handler. macOS serves them through the kernel page cache (direct I/O crashes X-Plane's `mmap` texture loader under macFUSE), so the FUSE read counters under-report there; nothing functional depends on per-read visibility (#204). See `docs/dev/fuse-filesystem.md`

2. **Tile Generation** (`xearthlayer/src/jobs/`, `xearthlayer/src/tasks/`)
   - A tile is one `DdsGenerateJob` on an executor lane (item 8): `DownloadChunksTask` downloads its 256 chunks, then `BuildAndCacheDdsTask` wraps them as `TileChunks` (`tasks/tile_chunks.rs`, the chunks as chunk rows) and builds the DDS a chunk row at a time through the executor's encode port (`encode_tile` on `TextureEncoderAsync`, implemented on `DdsEncoder`, items 4 and 8, #449) and writes it to the cache tiers. Prefetch-lane jobs start with `CachedTileProbeTask`

3. **Download Orchestrator** (`xearthlayer/src/tasks/download_chunks.rs`, `xearthlayer/src/provider/`)
   - Parallel download of 256 chunks (16×16) per tile
   - Configurable concurrency, timeout, and retry logic
   - Failed chunks are not cached (retry on next request); see Cache System for tile-level rules
   - A usable chunk is a 256×256 image (`tasks/chunk_image.rs`, #388, the one statement of it): a 200 response whose header is not one (JPEG or PNG, the only decoders `image` is built with, #443) is a failed, retryable attempt and never cached (`check_header`, no pixel decode); at assembly a chunk that does not decode to one (`decode`) is painted magenta, counted in `TileChunks::rejected`, and discarded from the chunk disk tier through `DiskCache::discard`
   - Assembly decodes through `chunk_image::decode_into` (#390), a chunk row at a time into the build's buffer (`TileChunks::fill`, #449; no 4096 x 4096 canvas on the CPU route; the GPU route fills one a chunk row at a time with `CanvasAssembly`, `assemble_canvas` being the single-thread reference): a 3-component YCbCr or 1-component grayscale JPEG goes straight to `zune-jpeg` as RGBA into one reusable `ChunkPixels` per fill, and chunks and magenta are copied into the row by pixel row (`CHUNK_PIXEL_ROW_BYTES`). Everything else (PNG, RGB, CMYK and YCCK JPEGs, frames whose component count does not fit their colour space) and any JPEG zune does not convert whole (the last alpha of every row is cleared first and must read 255 after) goes to `decode`, which decides every reject, so the pixels and `rejected` are byte for byte `decode`'s. `zune-jpeg`/`zune-core` stay at the versions `image` resolves
   - Retry classification lives in `executor/adapters/provider.rs` `map_provider_error`: transport failures and non-404 statuses are retryable (every provider HTTP client reports a failure to reach the host as `ProviderError::Connect`, one mapping, `provider/http.rs` `request_error`, retryable like `HttpError`), HTTP 404 is permanent (one attempt) because every shipped provider answers 404 only for "no tile here" (#301), and is the one error marked no imagery (`ChunkDownloadError::no_imagery`, carried to `ChunkFailure::no_imagery`; other permanent errors are not). A tile missing only such chunks (water) `ChunkResults::has_all_available_imagery()`, is not counted incomplete (#523) and, its other chunks decoded, is cached like a complete tile (#541). The HTTP clients emit `ProviderError::HttpStatus { status, url }` for non-success responses, so callers match on the code, never on message text
   - Credentials never reach a log or an error's text (`provider/redact.rs`, found on the EGSS to KMEM flight): `CREDENTIAL_PARAMS` (`key`, `session`, `access_token`, `accessKey`, matched case-insensitively) is the one statement of which query parameters are credentials. `redact_url` replaces their values with `REDACTED` and keeps every other byte; `redact_error` does the same to a `reqwest::Error`'s URL (its `Display` names it). `ProviderError::HttpStatus` keeps the URL as requested (Apple reads `accessKey` back from it), but its `Display` and `Debug` redact it; `request_error` and every client log line that names a URL or a reqwest error redact first; Google's `parse_session_response` and Apple's `parse_bootstrap` name only where their JSON failed (Apple's also the body's length), never the body, which can hold a token. The helpers are crate-private (`pub(crate) use` in `provider/mod.rs`). A new provider that puts a credential in its URL adds the parameter there
   - A demand tile's chunks are hedged (#491): the FUSE handler computes one deadline (`now + generation_timeout`), waits on it and passes it down (`DdsClient::request_dds`, `JobRequest::deadline`, `DdsJobFactory::create_job`, `DownloadChunksTask::with_deadline`); an attempt whose request is still running after `hedge_delay(remaining)` (a third of the time left to the deadline, only while the hedge keeps `MIN_HEDGE_WINDOW`, 1 s) gets a second request, which waits for an HTTP permit; the first usable answer wins, only it is cached, and the first request is never cut short. A hedge is not a retry (`max_retries` and `request_timeout_secs` still cap). Prefetch, prewarm and manual requests carry no deadline and never hedge
   - A killed job (FUSE timeout, error policy, shutdown) aborts its in-flight chunk downloads and returns their permits before reporting `Cancelled`; chunks already downloaded keep their cache writes (#300). A tile whose encode finishes while its job is being cancelled is kept: when it is whole (#541), `BuildAndCacheDdsTask` writes it to memory and DDS disk before returning `Cancelled`, unless the cancel is the executor's shutdown (#385). `JobExecutor::shutdown` cancels its own `shutting_down` token before any job token and dispatch puts it on every `TaskContext`, so a task reads `is_cancelled()` first and `is_shutting_down()` second to tell a shutdown from a kill or an error policy. A job's token is made at submission (`ExecutorSubmitter::prepare`) and shared with its `JobHandle`, so `kill()` cancels it at once, idle executor or not, and once a turn's tail has read the kill, no task of the job is dispatched, but a job killed while held for admission can still have its first task dispatched, with that token already cancelled, when the work notification's arm runs before a tail reads the kill (#407, open; see `docs/dev/job-executor-design.md`); the `Kill` signal still sets the status on the executor's next turn. `Kill` is the only signal: `pause`, `resume` and `stop`, with `JobStatus::Paused` and `Stopped`, had no caller and were removed (#442)
   - Sockets, not only requests, are bounded (#353): hyper-util's pool races an idle-connection checkout against a new connect and finishes the losing connect in the background, outside every HTTP permit, so a slow router once got 26,790 SYN-SENT sockets at 256 permits per lane. The imagery client's connector is wrapped in `provider/connect_limit.rs` `ConnectLimitLayer`: every connect holds one of `max_connecting(level)` permits (1024 at `max`, scaled by `network.connections`) until established or failed, with `DEFAULT_CONNECT_TIMEOUT_SECS` (5 s) covering the wait for a permit too (taken inside the call, never in `poll_ready`, so reqwest's `connect_timeout` reaches it). `tests/connection_bound.rs` checks the real client against a loopback server that drops SYNs behind a short accept queue
   - Imagery goes through `provider/multiplexed/` `MultiplexedClient` (HTTP/2, 0.5.2): each host's first request probes alone (`route.rs` `HostRoute`), then the host is HTTP/1.1 (one shared client under the limits above) or HTTP/2 (HTTP/2-only reqwest clients, one socket each, up to `STREAMS_PER_CONNECTION` (100) requests each). A new HTTP/2 connection opens, up to `http2_connections_per_host` of both lanes' permits (6, 11, 16, 21 by level), when every live connection, still opening or connected, already carries 100 requests (`should_grow`), so a burst of N opens ceil(N/100) connections at once and never one per request; a retired connection is replaced one at a time, and only while no live one is still opening. Three failed requests in a row retire a connection, three retirements a host's HTTP/2 (re-probe), a second fallback pins it to HTTP/1.1; statuses never count. HTTP/2 PING keepalive (`DEFAULT_HTTP2_KEEPALIVE_INTERVAL_SECS` and `_TIMEOUT_SECS`, 10 s each, only while requests are in flight) closes a connection gone silent, whose dropped requests the executor's 10 s attempt timeout hides from the retirement rule, so its requests fail and are reported and the slot reconnects. The client never retries. `MultiplexedClient::protocol_reader` (`ProtocolReader`, through `XEarthLayerService::imagery_protocol` and `ServiceOrchestrator::imagery_protocol`) gives the dashboard the hosts' protocol, read every tick: the Provider line reads `bing (http/2)` while every host that has answered is on HTTP/2, and the bare name otherwise, so a fallback on one of GO2's four hosts drops it. GO2 downloads over `https` since 0.5.2 (its servers offer HTTP/2 only over TLS; the tiles are byte for byte the same as over `http`, so GO2 caches stay valid); ArcGIS answers HTTP/1.1. Apple (#506, `provider/apple/`): the shell `AsyncAppleMapsProvider` keeps its interface and holds an `AppleTileClient` per host, gspe11 (`gspe11-ssl.ls.apple.com`, Apple's CDN, HTTP/2) first and sat-cdn (the MapKit JS host named by the bootstrap, HTTP/1.1) once gspe11 refuses a fresh key sat-cdn accepts (`selection.rs`, gspe11 re-tested after 1, 2, 4 ... 64 min); a `ProviderError::Connect` on gspe11 (DNS, refused connect) tries that tile on sat-cdn, and `UNREACHABLE_BEFORE_FALLBACK` (3) in a row while sat-cdn answers switch the same way (any other gspe11 answer resets the count, both hosts failing counts nothing, pinned never moves), a connect failure on a re-test counts as a refusal (next rung), and timeouts and 5xx are no verdict (the executor retries); one key for both, read from the bootstrap's JSON (`credentials.rs`), refreshed at 4/5 of `expiresInSeconds` and on 400/403/410; the Provider line reads Apple's own `ProtocolReader` (public `ProtocolSource`, chosen by `AsyncProviderType::protocol_reader`). The User-Agent stays the shared Firefox one. Imagery clients accept gzip (`imagery_builder` `.gzip(true)`; gspe11 gzips its JPEGs); package downloads never do (`HttpDownloader::client_builder` `.no_gzip()`, and the publisher's checksum client `UrlVerifier` the same), so a part's SHA-256 is on the published bytes. Package parts share one client too (`manager/download/http.rs` `HttpDownloader`: one shared blocking reqwest client with adaptive HTTP/2 flow control; parts in flight still follow `network.connections`; a retry gets a client of its own from the same recipe, `HttpDownloader::for_retry`, because the blocking client has no PING keepalive). `tests/multiplexed_client.rs` and `tests/package_http2.rs` check them against a loopback HTTPS server (`tests/support/tls_server.rs`, sockets counted by `tests/support/sockets.rs`); `tests/http2_real.rs` holds the ignored measurements against the real providers

4. **DDS Compression** (`xearthlayer/src/dds/`)
   - BC1 (DXT1) only (#395): the encoder interfaces keep their `format: DdsFormat` parameter as the extension point; any other format (`DdsFormat::BC3` stays as a named, unsupported value) is rejected with `DdsError::UnsupportedFormat` at `create_encoder`, `DdsEncoder::encode` and every backend entry point, `DdsFormat::is_supported()` being the one statement of what is supported. `texture.format` and `run --dds-format` are retired. What adding a format takes: `docs/dev/dds-implementation.md` "Supported formats"
   - Full mipmap chain generation (13 levels for a 4096×4096 tile, 11,184,952 bytes)
   - Mip levels by `MipmapGenerator::downsample_box_2x`: a 2×2 box on raw rows in linear light: R, G and B through a 256-entry sRGB-to-16-bit-linear table (IEC 61966-2-1, held as u32) and back through a 256 KiB table indexed by the sum of the four, derived from a 65,536-entry table, with the mean rounded half to even folded in, alpha its stored mean rounded the same way (#394; truncation darkened every level by 3/8 of a step). Averaging stored sRGB darkened towns and rock with distance. Night lighting averages its own levels with `lit_chain` (f32, gamma 2.2, versioned), not this
   - `dds::layout` (#391) owns DDS file geometry: `HEADER_LEN`, `BLOCK_DIM`, `DdsFormat::block_bytes`, `level_len`, `full_chain_levels`, `chain_levels`, `chain_len`, `file_len`, all const. The header, both CPU compressors, the GPU worker, `DdsEncoder::expected_size` (FUSE `st_size`), `EXPECTED_DDS_SIZE`, `LitLayout`, BC1 repair, the Laminar decoder and the placeholder call it; never write the arithmetic out. Not `cache::layout`, which places cache tiers on disk
   - The magenta placeholder (`fuse/placeholder.rs`, served on a tile timeout or failure) is the header plus one BC1 block repeated for the whole chain, built by `XEarthLayerService::start` through `init_placeholder_cache` (#386); no encoder, and never built on a FUSE path
   - `ImageCompressor` trait for single-level backends:
     - `SoftwareCompressor` — Pure-Rust fallback
     - `IspcCompressor` — SIMD-optimized via Intel ISPC (default)
   - `dds::compress_level_into(kernel, level, format, out)` (#392, #393): pad one level to whole blocks and compress it into a slice of exactly `level_len` bytes, the one definition of a single-level encode (`compress_level` is the same into its own buffer). Kernels write in place through `ImageCompressor::compress_into` (ISPC via `compress_blocks_into`; the default compresses and copies). `DdsEncoder` allocates the file once at `file_len` and compresses each level into its slice, so an encoded 4096 tile is one 11,184,952-byte allocation with no spare capacity; night lighting's `encode_visible` does the same with `IspcCompressor` (`bc1_level_into`). `DdsEncoder::encode_with_mipmaps` (it panicked with a GPU encoder) is gone. The GPU worker writes into the same exactly sized file, moved through its request (#423)
   - The GPU route (#475, #486): a tile routed to a GPU goes through that unit's `GpuEncoderChannel` in one operation, `send_tile(TileForGpu, cancel, blocking)`: claim an upload slot, write level 0 on the caller's blocking thread, seal, send, await, and claim again after a yield; it answers `TileEnd::{Encoded, Cpu { image, why: CpuWhy::{Sooner, HandedBack} }, Cancelled}` and owns the tile's place in the queue depth (the backlog, from its first wait on the GPU to its end), the cancel rule and the lane's counters. The image is moved, never cloned, and the GPU builds and compresses its chain (#424). The whole-tile path (`MipmapCompressor`, `create_gpu_encoder_channels`, `create_gpu_resources`, `DdsEncoder::with_mipmap_compressor`) is deleted; the ignored hardware suites start a unit as the service does (`tests/support/gpu_adapter.rs` selects by the inventory's rules, `gpu_unit.rs`, `scheduled_encode.rs`), so their figures are not comparable with earlier ones; each skips only when no adapter is found, and fails when its adapter cannot be opened or its unit does not start, so none passes with nothing run
   - `DdsEncoder` (`dds/encoder.rs`, #445) holds `cpu: Arc<dyn ImageCompressor>`, always set (ISPC by default, `SoftwareCompressor` with `texture.compressor = software`, `IspcCompressor` named by the service under `gpu` and `auto`), and `scheduled: Option<(Arc<ComputeUnits>, GpuLane)>` (`with_scheduler`, #475: the session's compute units and the encoder's lane, on every encoder the service builds); `format()` and `expected_size` (FUSE `st_size`) answer what it was built with. `encode` is the whole-image encode on the calling thread, `chunk_row_build` the CPU route, `encode_on_gpu(channel, ticket, ...)` the check at the send then `send_tile` on the channel it is given (the ticket's, `ComputeUnits::channel`), checking the file the GPU returns (`gpu_file`). It is the executor's encode port (#446): `TextureEncoderAsync` is implemented on it in `executor/adapters/dds_encoder.rs` (`encode_tile` routes, `encode_blocking` is `DdsEncoder::encode`), and `From<DdsError> for TextureEncodeError` builds the error once. The `texture/` module, `DdsTextureEncoder` and `TextureEncoderAdapter` were deleted in #446
   - `dds::chunk_row` (#449, #450): the CPU path builds a tile's DDS a chunk row (4096 x 256 pixels at level 0, 'band' in the issues) at a time. `ChunkRowSource::fill(chunk_row, pixels)` is what `dds` knows of the chunks; `DdsEncoder::chunk_row_build` makes a `ChunkRowBuild` (the owner, `run()` blocking) and `ChunkRowHelper`s; each row is compressed into its slice of level 0, downsampled (`downsample_box_2x_into`) and compressed into level 1's, down to level 6 (`CHUNK_ROW_LEVELS` 7), then levels 7 to 12 from the 64 x 64 level 6. Rows and not columns because a level stores its blocks row by row. A file byte for byte the whole-image encode's (`assemble_canvas` plus `encode`, the reference), whatever the compressor, helper count or row order. `CanvasAssembly` (#475) makes the GPU route's canvas the same way: the owner and `CanvasHelper`s take rows from the build's hand-out (`RowsToTake`, the row counter and the stop token) into one canvas cut in 16 chunk rows and joined again without a copy, byte for byte `assemble_canvas`'s. A build peaks at 16.33 MiB (counting allocator, `tests/chunk_row_build_memory.rs`: file, chunk-row buffers, level 6) against 74.70 MiB for the CPU whole-image encode (canvas and file); neither includes the tile's JPEG bytes. The owner drains helpers' finished rows after each row of its own, and a stop token (the executor's shutdown) ends owner and helpers between rows; `docs/dev/chunk-row-build-design.md`
   - `MipmapStream` — Lends one mipmap level at a time through `next_level` (not an `Iterator`), each built in place over the previous one in level 0's buffer (`downsample_box_2x_in_place`, the same bytes as `downsample_box_2x`; truncated, not shrunk, so one buffer is held to the end of the chain). In place because `M_MMAP_THRESHOLD` at 1 MiB made the buffers of levels 1 to 3 (16, 4 and 1 MiB) fresh mappings (`time_the_4096_mip_chain`, noise, with the threshold: 12.90 to 12.93 ms instead of 16.78 to 16.81; real tiles in a benchmark outside the repository: 12.05 to 12.44 ms instead of 14.90 to 15.42 allocating; under glibc's default malloc the noise tile gains at most 0.4 ms, 12.91 to 13.08 against 13.30 to 13.32); `docs/dev/dds-implementation.md` lists the candidates measured and not built
   - `system::encoder_policy` (#203): `CompressorKind` (`Software`, `Ispc`, `Gpu`, `Auto`; `ALL` and `NAMES` in that order) is the one list of compressors for the configuration, `config set` and `run --compressor`, an unknown one refused on read; ISPC is the default and `auto` never is. `EncoderPolicy::plan_units` (`DefaultEncoderPolicy`, through `plan_gpus`, from the settings as written and the `HardwareProfile`) plans what `gpu` and `auto` encode on (#475, #487): X-Plane's GPU from `gpu.xplane_device`, assumed when empty or matching no GPU (the discrete GPUs, else the integrated GPUs, else every real adapter); `auto` with no usable GPU or on macOS runs on the CPU and says so; `gpu` falls back on X-Plane's GPU, warned, when `gpu.devices` selects no other; #203's warning per selected GPU that is or may be X-Plane's (a preflight warning, and the Status pane's Encoding line marked; its remedy fits the mode: under `auto` take it out of `gpu.devices`, under `gpu` set `ispc` or keep `gpu` for prewarming while X-Plane is closed), every Apple Silicon Mac and single-GPU PC under `gpu` included; `UnitPlan::startup_line` and `all_warnings`. The `gpu-selection` preflight check plans with it and the wizard's GPU step asks with it, both on the one enumeration, the `gpu-detect` check's `GpuInventory`. X-Plane's GPU is a set (`XplaneGpu::{Known, OneOf, NotFound}`, `may_be` membership) from `matching_adapters` (a `pci:` address, every adapter of a keyword's kind, every exact name, else every name containing the text); a `gpu.devices` entry matching several takes the first outside the set, X-Plane's (warned) only when every match is in it; `pci:` selectors (`check_gpu_selector`, `pci:0000:01:00.0` or `pci:01:00.0`, on read and by `config set`); `GpuInventory` keeps one adapter per vendor, device and PCI address (`from_adapters`, a dropped one logged at debug); `config_value` writes `pci:` for a shared name or one holding a comma; `distinct_name` (full address) on the startup line, `pane_names` (`PANE_NAME_CHARS` 16, `RTX 4090 01:00`, made once by `ComputeUnits::new`/`with_adapters`) on the Processors pane and the Status pane's Encoding line (`EncoderStatus::of`, from the Compute snapshot); every undecided-GPU hint names `xearthlayer config gpu` (`XPLANE_GPU_HINT`, once per plan, on the first GPU that may be X-Plane's when no other line carries it) (#487)
   - GPU encoding architecture: per GPU unit, two `mpsc` channels (demand, prefetch), each holding one request per upload slot → one worker thread (`xel-gpu-encoder`) → the mip pass and the BC1 kernel (`Bc1Kernel`)
   - The worker runs the `Bc1Kernel` it is started with (#484, `dds/gpu_bc1.rs`; `create_encoder` passes `Bc1Kernel::default()`): `BlockCompression` (default, `block_compression`'s BC1, what 0.5.1 shipped) or `FitRefine`, XEarthLayer's own compute shader (`gpu_bc1.wgsl`): principal-axis fit, one least-squares refit kept only when the block's error falls, the block's 16 texels held in registers; one bind group per level with the tile's resources, one pass per tile. Judged against ISPC by chain PSNR, never by bytes (`tests/gpu_bc1_quality.rs`, at most 0.1 dB below). Both are kept because neither wins on every driver (a 2-CU iGPU: 22.6 vs 11.6 ms with Mesa 25.0.7, 5.1 vs 10.1 ms with 26.2.4); each unit's start trial keeps the faster (#475). There is no single-level GPU `ImageCompressor` (`WgpuCompressor` was deleted in #384)
   - Worker-side tile processing: one channel round-trip per tile, GPU buffer reuse across mipmap levels
   - `create_gpu_device(adapter, health)`: the factory for a worker's device and queue (the worker builds its mip pipeline and BC1 kernel from them), the one the service calls, on each planned GPU's `GpuInventory::handle`, which the hardware suites use too. `create_encoder` puts the GPUs it started in `EncoderBackend::Scheduled { mode, gpus: Vec<GpuUnitInfo>, note }` (#447, #475), the `backend` of `EncoderComponents { encoder, prefetch_encoder, backend, gpu_workers, units }` (`units` the session's `ComputeUnits`, `cpu_only` for `ispc` and `software`), `gpu_workers` one `GpuWorker` (adapter and `GpuWorkerHandle`, `stop` waiting at most `GPU_WORKER_STOP`, 5 s) per GPU started. The dashboard's Status pane reads that `EncoderBackend` through `ServiceOrchestrator::encoder_backend()` (never re-enumerate adapters for display: enumeration can take ~30s)
   - The process never talks to a display server: `main` calls `system::disown_display()` (removes `DISPLAY` and `WAYLAND_DISPLAY`) before any thread exists (#358). The probe excludes GL (#255), but Mesa's `VK_LAYER_MESA_device_select` and the NVIDIA ICD open the display inside `vkCreateInstance` whatever wgpu asks for, and libxcb writes the server's refusal straight to fd 2, onto the dashboard. XEL selects its own adapter, so the display's answer was never used
   - Nor does it load the Vulkan loader's implicit layers (#397): `main` then calls `system::exclude_implicit_vulkan_layers()`, which sets `VK_LOADER_LAYERS_DISABLE=~implicit~` unless the user already set it. Implicit layers are game overlays and capture tools (MangoHud, enabled system-wide with `MANGOHUD=1`, aborted the process with a double free in its own thread) and the vendors' device-ordering layers, none of which a headless compute process that picks its own adapter needs. Test binaries never run `main`, so `.cargo/config.toml` `[env]` sets the same for every process Cargo runs. Tests of functions that change the process environment live in `tests/process_environment.rs`, a process of their own: C libraries read the environment without a lock, so no unit test may change it
   - GPU worker seam and timing (#419): one loop (receive, shutdown, `catch_unwind`, drain, reply) runs around any `TileProcessor`, started by `try_spawn_unit_worker` (module-private) for a unit and by `spawn_tile_worker_with_clock` in tests; `WgpuTileProcessor` is the production one, and tests drive the real loop with fake processors, no GPU. Each tile's `GpuTileTiming` (queue wait, upload, submit to poll, mip and BC1 pass times from GPU timestamp queries where the adapter offers them (`gpu_mips`, `gpu_kernel`, `dds/gpu_timestamps.rs`, #476), readback, process) comes back in its `GpuEncodeReply` and goes to `profiling` spans, a debug line per tile and the channel's `GpuEncodeStats` (`dds/gpu_stats.rs`: stage windows, failures, `fallback`, `yielded`, `rerouted`, cancels, and the queue depth, the backlog: a tile counted from its first wait on its GPU to its end), one per lane of each GPU unit, logged as `GPU encode sample` (with `device`, the GPU's short name, and `lane`, #475) every 60 s by a task the service builder starts. Log and trace only. Caught panics read through `crate::panic::panic_message`
   - GPU pipeline hardening:
     - `map_async` errors propagated via `std::sync::mpsc` (not silently ignored)
     - Worker panics caught by the loop's `catch_unwind`: the tile in progress fails, the GPU is failed for the session and every later tile is encoded on ISPC (see GPU failure and fallback below); the worker is not restarted
     - Device loss through `set_device_lost_callback` (wgpu never sends it to `on_uncaptured_error`)
     - Structured tracing on buffer lifecycle and error paths
   - GPU worker lanes, waits and resources (#421, #422, #423): per GPU unit, one worker and two channels, one per executor lane (`GpuEncoderChannels`; the prefetch lane's encoder through `RuntimeBuilder::with_prefetch_encoder`); the worker takes demand first and prefetch only when the demand channel is empty and no demand tile is coming (`next_take`, `NextTake::Hold` woken by the slots' `LaneState`), never preempts the tile in progress (a demand tile waits behind at most one prefetch tile), and applies the queue-age valve and the late-tile hand-back to demand only. Encodes await the GPU (`send_tile`) holding the CPU permit but no blocking thread; each request carries its job's cancellation, and a claim (`RequestClaim`, `admit`) decides worker or caller: a tile not started when cancelled is skipped, a started one is finished and cached (#385). The worker keeps its GPU resources across tiles and drops them after a failed tile (`AfterTile`), writes the levels into the exactly sized DDS file moved through the request, blocks when idle (no poll), and runs on thread `xel-gpu-encoder` behind a `GpuWorkerHandle` the service stops at shutdown
   - GPU tile pipeline (#424, #425): no CPU mip chain on the GPU path. Level 0 is in a persistently mapped upload buffer (written by the caller since #486), and one submission per tile copies it into its texture, builds every lower level in one mip pass (`dds/gpu_mips.rs`, `gpu_mips.wgsl`, `Rgba8Unorm` storage textures, byte-identical to `downsample_box_2x`; the filter follows `MipmapGenerator::FILTER`, linear light since #467 with the CPU chain's own tables, so the CPU and GPU paths change together), encodes every level in one BC1 pass and reads them back once. Two tiles in flight through `PipelinedProcessor` (`begin`/`finish`/`abandon`, two resource sets, `free_set`): `next_begin` begins a second tile only when one is queued, demand first, never two prefetch tiles and no prefetch tile while a demand tile is coming, so a demand tile waits behind at most one prefetch tile; #420's deadlines, hand-back and failure rules apply per tile in flight, each tile judged from when it becomes the oldest (`judged_from`), and a device lost while tiles are begun hands them all back. Both resource sets (~341 MiB for 4096 tiles) are kept for the session on purpose: re-creating one costs ~11 ms. `overlapped` counts tiles begun beside another. Stages: `upload`, `gpu`, `gpu_mips` and `gpu_kernel` (timestamps), `readback`, `process`; `downsample` is gone
   - GPU failure and fallback (#420): `SharedGpuHealth` (`dds/gpu_health.rs`) turns Failed once, for good (no respawn), on a caught panic, a device lost for `Unknown`, three misses in a row (`HangRule`: a tile slower than `TILE_DEADLINE` 2 s or failing before it; a tile in time resets the count) or a worker gone without a shutdown. One WARN; the GPU keeps its Processors line, in red, with the reason, and the Status pane's Encoding line counts the failed GPUs (#475). From then on the scheduler routes no tile to it, and every tile it still holds, queued ones included, comes back as `TileEnd::Cpu` (`CpuWhy::HandedBack`) and is encoded with the encoder's CPU compressor, `IspcCompressor` named by the service, byte for byte the `ispc` output; callers waiting for a slot are refused and prefetch tiles waiting their turn take the chunk-row build. A demand tile that waited past the deadline is handed back too without counting as a miss (`HangRule::waited_out`), at its turn for a slot or when the worker takes it, so no caller waits much longer than the deadline plus one tile. `drain()` closes the queue and reads it until no sender holds a slot, so every request is answered once (#464). A hung or panicked GPU's device is leaked, not dropped: `Queue::drop` waits for idle with no timeout. A tile the GPU took and failed (an error in time or late, or a panic in the worker) has lost its canvas: its channel ends it `TileEnd::Rebuild { why }`, counted `fallback` and recorded `CpuFallback`, and the encode port builds it again on the CPU from its chunks, ISPC's bytes, so X-Plane never gets magenta for it (#531); the failure still counts as one of `HangRule`'s misses, a cancelled job is not rebuilt, and only a tile failed with the worker's shutdown (#464) or a reply dropped unanswered still fails. The port keeps the chunks for this before assembling the canvas (`ChunkRowSource::keep_for_rebuild`: `TileChunks` then keeps each row's JPEG bytes instead of freeing them as the row is decoded, about 1.6 MiB a tile, held with the 64 MiB canvas until the tile ends). A GPU stuck in a driver call (#529) is failed from outside its worker: the load records when its oldest tile in flight became the oldest (`GpuUnitLoad::oldest_in_flight_since`, on the worker's clock, `with_clock`; published before the processor's `begin`), and the stuck rule, one statement in `dds::compute` (`is_stuck`, `STUCK_AFTER` 6 s, three times `TILE_DEADLINE`, asserted, inside the 10 s generation timeout), is applied by `ScheduledGpu::fail_if_stuck` from every decision and check at the send (`Scheduler::views`), the dashboard's snapshot and the unit's watch thread (`xel-gpu-watch`, `WATCH_EVERY` 250 ms, ending with the worker or once stuck). `SharedGpuHealth::fail_stuck` fails the GPU and sets its stuck latch (`stuck()`, no runtime needed): a caller whose request is queued or in flight leaves it (`Queued::leave`) and ends `TileEnd::Rebuild` (`CancelledAfterStart` when its job was cancelled after the GPU began it), a caller waiting for an upload slot is refused on any failure (a stuck worker never closes the slots) and keeps its image, a prefetch tile waiting its turn takes the chunk-row build; each counted once by the cancel rule. A worker that comes back answers nobody, ends `LoopEnd::Stuck` (before any shutdown check; or `Missed { hung: true }` when the late tile is the third miss) and leaks its device; `run_worker_loop` leaks it whenever the GPU is stuck (`ending_of`), and `fail_stuck` marks stuck before it fails the health. The rule is stricter than `HangRule` on purpose: one tile past 6 s fails the GPU for the session even if it would have finished (a long call cannot be told from a hung one), and `STUCK_AFTER`'s assertion checks the default generation timeout only. Demand tiles do not wait for it: a demand caller the worker has not begun, queued or waiting for a slot, leaves for the CPU once its own wait is past `TILE_DEADLINE` behind a GPU tile in flight past it (`HangRule::behind_a_late_tile`, from `waited_out` and `is_late`; `GpuEncoderChannel::watched_by`, woken by the watch thread through `GpuUnitLoad::wake_watchers`), counted `fallback`, failing nothing
   - Compute scheduling (#475): `dds::compute` decides each tile's unit before it is assembled: `Scheduler::decide` under one lock (each decision applies the stuck rule first, #529, then sees the `Reservation`s before it, places in an ordered set per unit and lane, numbered by `Reservation::sequence`), `route` and `still_sooner` pure (a demand tile to the soonest ready GPU when `L + H + P x ahead` beats `C`, else the CPU; while `C` is unknown, to a GPU only with nothing ahead of it; when that GPU's `L` or `H` has had no sample for `LATENCY_STALE_AFTER` (30 s), a demand tile bound for the CPU goes to it with nothing ahead, one at a time, to sample it again; a prefetch tile to the soonest ready GPU, the CPU only when none is ready; at the send, only `auto` demand tiles are checked, and only tiles decided before this one count among the waiting, read before the in-flight count), one `RoutingRecord` per encoded tile (`TileEnd::outcome`; the check at the send's move is `CpuSooner` on that GPU, `rerouted`), `ComputeSnapshot` for the dashboard. `L`, `H`, `P` and `C` are `RunningEstimate`s (first sample whole, then weight 0.2, each keeping its last sample time): `L` from tiles begun with nothing in flight, `H` (caller time from slot granted to request taken, zero until sampled) only from demand tiles granted a slot as they asked whose request reached an idle worker, `P` from finishes while the worker had more work, `C` (one thread, helpers not counted) from a CPU trial thread (`xel-cpu-trial`, `auto` with a GPU only) and each CPU tile's compress time; `L` and `H` are `lowered_at_once_after(LATENCY_STALE_AFTER)`, so a late sample lowers them at once and a higher one is averaged; the start trial's seed counts as a sample. `texture.compressor = auto` routes; `gpu` is forced (`RouteMode::Forced`, every tile to a GPU, waiting for a slot). A prefetch tile routed to a GPU waits its turn to be assembled (`GpuTicket::wait_to_assemble`): at most `PREFETCH_ASSEMBLY_AHEAD` (4) per GPU unit are assembled or hold a canvas the worker has not begun (320 MiB of canvases with the one in flight; the place is in the `Reservation`, kept by a yielded tile; a GPU failure meanwhile sends the tile to the chunk-row build, counted `fallback`; #532); demand never waits. One GPU unit (`GpuUnit` in `dds::gpu_channel`: adapter, channels, load; no number, its place in the registry is its number) per GPU `gpu.devices` selects (never X-Plane's GPU, `gpu.xplane_device` or assumed, unless named), started by `start_gpu_unit`, each with its start trial (`dds::calibration`, `run_start_trial`: both kernels timed on a synthetic 4096 tile, the faster kept per device, logged at info as `GPU start trial`; a kernel failing in time is left out). The registry of the session's units is `dds::units::ComputeUnits` (`new`, `with_adapters`, `cpu_only`): the `GpuUnit`s in `gpu.devices` order, the `Scheduler` it makes over their health and load (one `ScheduledGpu { health, load }` per unit, so the scheduler's GPU `n` is unit `n`), the pane names (`system::pane_names`, once), a ticket's channel (`channel`), a prefetch tile's wait to be assembled (`wait_to_assemble`) and the dashboard's snapshot (`snapshot`, through `ComputeSnapshot::of`). The dependency points one way: `gpu_channel`, `gpu_upload` and `units` name compute's load and routing types, and `dds::compute` names no channel, request, slot, worker or adapter type (its only `dds` imports are `GpuLane`, defined in `dds::lane`, and `SharedGpuHealth`); the routing record of a tile by how its channel ended it is `TileEnd::outcome`. `DdsEncoder::with_scheduler` and the routed `encode_tile`. See `docs/dev/compute-scheduling-design.md`
   - Level 0 from the caller (#486): `dds::gpu_upload` `UploadSlots`, one slot per resource set of the worker, both made and published after the start trial and before the first tile (`WgpuTileProcessor::with_upload_slots`); a caller claims one (`SlotClaim`, a freed slot to the oldest demand caller first), writes level 0 on its blocking thread under its CPU permit, seals it and sends it; the worker takes it over (`SlotClaim::secure`, `PipelinedProcessor::begin_written`) and publishes it again after the tile. Prefetch claims only while no slot is held for a prefetch tile not begun, the unit has no demand tile and no void claim is queued (`Table::allows`): one prefetch tile written ahead while one is on the GPU. That slot is on loan: a demand caller finding no free slot takes it (at once if sent, the queued claim void; before the write, `recalled`; at the seal otherwise), and the prefetch tile is answered `GpuEncodeReply::Yielded` and claims again, keeping its reservation and canvas, counted `yielded`; a queued prefetch request whose caller left frees its slot at once (`SentSlot::caller_left`). The queue-age valve is applied at the grant (`judge_waits`, `ClaimRefused::WaitedOut`, so a demand tile past the deadline goes to the CPU before it writes 64 MiB) and again when the worker takes the request. A slot that cannot be written, or a set that cannot be made again, fails the GPU. Nothing but the unit's worker may poll or submit on its device, and nothing may call `Device::destroy` on it, while a caller can hold a slot: wgpu frees a lost or destroyed device's buffers, mapped or not, in the first poll that finds it idle, under a caller's copy (`docs/dev/gpu-encoding-design.md` "A caller's write and a lost device"; the hardware device-loss test gates its callers' writes for this)

5. **Cache System** (`xearthlayer/src/cache/`, `xearthlayer/src/service/cache_layer.rs`)
   - Three-tier cache hierarchy: Memory → DDS Disk → Chunk Disk → Network, plus a separate lit disk tier when night lighting is on
   - `CacheLayer` - Service-owned cache lifecycle with budget management: the three tiers, plus the lit disk tier when night lighting is on
   - `CacheService` - Self-contained cache with internal GC daemons
   - `MemoryCacheProvider`: moka with TinyLFU eviction, set explicitly and deliberately not LRU (default 512MB, staging buffer; #405; with night lighting on and `cache.memory_size` past about 1.67 GiB it gets 85%, night lighting's payload memory the other 15%, `memory_budgets`): both lanes write every finished tile into it, prefetch included, hundreds a cycle against about 47 tiles, and TinyLFU keeps those one-off tiles from flushing the tiles X-Plane re-reads (measured 47/47 survive, 0/47 under LRU). A refused tile is still on the DDS disk tier
   - `DiskCacheProvider`: Two instances (DDS tiles and raw chunks), three with night lighting on (plus lit payloads), each with own GC; every write (`set_parts`, `set` being one part) goes to a temp file of its own, `{file}.{pid}.{n}.tmp`, then is renamed into place (temp removed on failure, no fsync), so two writes of one key never share a temp file (names from `cache::layout::temp_file_name`); `LruIndex::populate_from_disk` removes temp files left by another process id (a crash mid-write) and keeps its own
   - DDS disk cache: Encoded DDS tiles on disk, avoids re-encoding on memory eviction (~3.5ms NVMe read vs ~50-200ms re-encode)
   - Lit tier (night lighting only, `night.enabled`): generated lit payloads on disk at `{cache_dir}/night/`, read path memory → disk → generate (`night/disk.rs`, `lit_payload_validator`), 5% of `cache.disk_size` taken first with `dds_disk_ratio` splitting the other 95%, own GC daemon on the prefetch lane; entries carry a SHA-256 fingerprint (generator version, brightness, Laminar art and recipe file size+mtime, the package region each recipe was read from, and with road lights the road digest, `ROADS_VERSION` with the road model, and the identities of each road tile's DSFs in priority order) so a mismatch regenerates. The tier also holds the road service's `roads:{lat}:{lon}:{hex16}` entries, one per 7z overlay extraction. Off means no tier, directory or daemon
   - Shared disk budget: `cache.disk_size` split by `cache.dds_disk_ratio` (default 0.6 = 60% DDS, 40% chunks). The ratio is validated on read with the rule `config set` uses (0.0 to 1.0, finite), and `disk_budgets` clamps it anyway, so the budgets never sum past `disk_size` (#401)
   - Layout (`cache::layout`, the one statement of it): DDS disk at `{cache_dir}/{provider}/dds/`, chunk disk at `{cache_dir}/{provider}/chunks/` (per provider since #398; before, chunks were shared by every provider in region directories in the cache root), lit at `{cache_dir}/night/`. `{provider}` is the provider's display name (`Bing Maps`). `cache::legacy::remove_legacy_chunk_regions` deletes the old root-level region directories in the background at each start with disk caching on. Code that deletes tiers trusts content, not names: a region counts only if it holds nothing but `*.cache`/`*.tmp` files (`layout::holds_only_cache_entries`), a tier directory only if it holds nothing but such regions (`layout::looks_like_tier_dir`), because `cache.directory` may also hold the user's own folders
   - Region-based disk layout: files in 1°×1° DSF subdirs named like `coord::format_dsf_name` (`layout::is_region_dir_name`), e.g. `+37-123/tile_12_1582_658.cache`
   - Read path: memory hit → DDS disk hit (+ promote to memory) → chunk disk (assemble+encode) → network
   - Write path (per-tier completeness rules):
     - Chunk disk: per-chunk, only successful HTTP downloads whose body passes `chunk_image::check_header` (failed/magenta chunks never written)
     - Memory + DDS disk: per-tile, fire-and-forget after encode, **only when the tile is whole**: every chunk the provider has imagery for downloaded and decoded to 256×256 (`TileChunks::is_whole`, the one statement of the rule: `ChunkResults::has_all_available_imagery()`, a 404 chunk counting as no imagery there, #301, and no `TileChunks::rejected` chunk, #388, every chunk row filled). The same rule sets the build's `missing_imagery` output (#523). A tile missing only 404 chunks (open water) is cached like a complete tile, magenta where the provider has none, and served from the cache on later reads (#541). Tiles with a chunk failed for a reason that may clear (timeout, 5xx, transport) or rejected at decode are served to X-Plane (so the sim doesn't stall) but never persisted; see issue #180. A whole tile whose job is cancelled mid-encode is still written, except under executor shutdown (#385)
     - The tile build reports beside its tile whether it lacks imagery the provider has (`OUTPUT_KEY_MISSING_IMAGERY`, read into `JobResult::output_missing_imagery`): a chunk failed for a reason that may clear or was rejected; 404 chunks do not count (#523). It is `!TileChunks::is_whole()`, the rule that decides the tile's cache writes (#541). The demand lane's executor daemon reports every answer to X-Plane as `MetricEvent::FuseTileServed { answer: FuseTileAnswer::{Whole, Incomplete, Placeholder} }` (cache hits are whole; a failed, shed or refused job is the placeholder; timeouts stay `JobTimedOut`), counted as `fuse_tiles_served`, `fuse_tiles_incomplete` and `fuse_tiles_failed` (also on the `Prefetch sample`). The Scenery System pane's TILE REQUESTS error rate is `TelemetrySnapshot::fuse_tiles_unusable()` over `fuse_tile_requests()` (served plus timeouts); failed chunks have their own rate in the Input/Output pane
   - GC batches report the tier's size when they finish (`cache::TierSizeReporter`, implemented by `DiskCacheProvider` through `report_size_to_metrics`, the one statement of a tier's gauges): `GcSchedulerDaemon::with_size_reporter` passes the provider through `CacheGcJob` to each `CacheGcBatchTask`, which deletes from the `LruIndex` directly. Before, the Caches pane and `dds_disk_mb`/`chunk_disk_mb`/`chunk_index_entries` moved only at the next write. `DiskCacheProvider::get` finding an indexed file missing, and `delete` of an indexed entry (removed or not), report too, whenever the index shrank. The bytes GC freed reach `gc_evicted_mb` through `CacheGcJob`'s completion hook (#533): each batch adds the files it removes, by their length on disk, to the job's `GcTally`, and the hook logs `GC completed` and calls `MetricsClient::disk_cache_evicted` with the tally (never the size before less the size after, which tiles written during the GC grow)
   - Parallel startup scanning via rayon over region directories
   - Bridge adapters for executor integration (MemoryCacheBridge, DdsDiskCacheBridge, DiskCacheBridge)
   - `run --no-cache` (#400) turns off the disk tiers for the session: `ServiceConfig::disk_cache_enabled` false, `CacheLayer` starts only the memory tier, `executor_disk_caches()` returns `ExecutorDiskCaches::Off` (the executor gets `NullDdsDiskCache`/`NullDiskCache`), no GC daemon, no legacy cleanup, no lit tier, no prefetch (`BootstrapContext::prefetch_off` decides the session's prefetch from `--no-prefetch`, `--no-cache` and `prefetch.enabled`, and `run.rs` `apply_session` sets `OrchestratorConfig::prefetch.enabled`; `--no-prefetch` used to reach only the banner), and clap refuses `--airport` with it. The memory tier stays: FUSE serving depends on it. The scenery and ortho union index caches are not tiers and still load and save
   - `cache clear` and `cache stats` (`cache::maintenance`: `find_tiers`, `clear_disk_cache`, `disk_cache_stats`, #399) act on the tier directories only, found through `cache::layout`; `tmp/`, the index caches and anything else in `cache.directory` are kept. `clear` refuses while `run` is active or a package operation holds the queue lock (`manager::queue_in_use`)
   - `cache/integrity`: canonical corruption-handling model shared by every on-disk cache (index cache, scenery index cache, DDS/chunk/lit disk tiers): bounded reads (`length_ceiling`), atomic durable writes (`write_atomic`, which also creates the parent directory; the index caches use it, while the disk tiers' writes are atomic but not durable, no `fsync` before the rename, as the design doc records), and invariant-3 satisfied per cache: explicit `discard()` on the disk tiers, unconditional overwrite-on-rebuild for the index caches; see `docs/dev/cache-integrity-design.md`
   - `XEarthLayerService::start()` creates `CacheLayer` with proper metrics ordering

6. **Configuration** (`xearthlayer/src/config/`)
   - INI file at `~/.config/xearthlayer/config.ini` (Linux, honours `$XDG_CONFIG_HOME`) or `~/Library/Application Support/XEarthLayer/config.ini` (macOS). **Never construct this path**: use `paths::config_file()`
   - Auto-detection of X-Plane installation
   - See `docs/configuration.md` for all settings

7. **Providers** (`xearthlayer/src/provider/`)
   - Bing Maps (free, no API key)
   - Google Maps GO2 (free, no API key)
   - Google Maps (paid, requires API key)
   - Async variants (`AsyncBingMapsProvider`, `AsyncGo2Provider`, `AsyncGoogleMapsProvider`) for non-blocking I/O

8. **Job Executor Framework** (`xearthlayer/src/executor/`, `xearthlayer/src/jobs/`, `xearthlayer/src/tasks/`)
   - Trait-based job/task architecture with hierarchical job spawning
   - `Job` trait - High-level work unit (e.g., generate a DDS tile, prefetch a region)
   - `Task` trait - Atomic unit of work within a job (e.g., download chunks, encode DDS)
   - `ExecutorDaemon` - Background daemon that receives jobs via channel and executes them
   - `DdsClient` trait - Abstraction for submitting FUSE demand tile requests (`request_dds`); demand only since #296
   - `ChannelDdsClient` - Implementation that sends requests via mpsc channel
   - Priority scheduling inside a lane: `ON_DEMAND` > `PREFETCH` > `HOUSEKEEPING`. FUSE and prefetch no longer share a queue, so priority does not mediate between them
   - **Two lanes (#296)**: FUSE demand and prefetch each run on their own `ExecutorDaemon` + `JobExecutor` (own coalescer, channels, pools, `tile_generation` group, HTTP semaphore), sharing only the memory, DDS disk and chunk disk caches, plus the compute scheduler and each GPU unit's worker when `texture.compressor = gpu` or `auto` (a channel per lane on each unit, demand first, #421, #475). Coalescing is per lane and FUSE always starts its own job (always claim)
   - **Admission gate**: `ExecutorConfig::admission_gate` (`watch<bool>`). While `true` the executor admits no queued job; admitted jobs run every task. The prefetch lane is gated by demand, the demand lane has no gate. Child jobs bypass admission, and no production job spawns children (`TilePrefetchJob` was deleted)
   - **Admission rate (#475)**: `ExecutorConfig::admission_rate` (`watch<Option<f64>>`) and `executor::admission_rate` (`TokenBucket`, `AdmissionControl`): the prefetch executor admits a tile-generation job only with a token (the bucket holds at most one second of the rate, none when set from open; only a positive, finite rate limits); GC passes. One admission decision for new and waiting jobs (`try_admit`, the gate aside): no group or a group not configured (debug line) is admitted, a configured group needs a permit, a tile job a token too, looked at before the permit and taken after it, so a job held for a token holds no permit; refused jobs are held (`hold`, trace `Job held for admission`), each pass reads the clock once and skips what it cannot admit. Under a rate a new tile job queues behind waiting ones; a new job is decided on the gate as last seen. The executor wakes on a rate change or at the instant a token is due (`admission_token_due` from `TokenBucket::due`, none without a rate, while paused, with no tile job waiting or with a token already there; the wait rounded up to whole nanoseconds), and catches up with a rate or gate change at the top of its loop and before a submission (`catch_up_admission`); `AdmissionControl` sends only a change and reads `JobCounts::admitted_tiles`. The demand lane has none
   - Error policies: `FailFast`, `ContinueOnError`, `PartialSuccess`; the policy alone decides a job's status (`Custom`, which let the job decide, had no user and was removed in #533). `ContinueOnError` and `PartialSuccess` attempt every task: after a failure the next task is enqueued while the job has not ended (`ActiveJob::apply_error_policy`; a failure used to stop the sequence and leave the job running for good). A task that panics is a failed task (#540): dispatch runs its future under `catch_unwind` (`dispatch.rs` `run_task`), logs `Task panicked` at error and reports `TaskResult::Failed` (`task panicked: ...`), so the policy decides and the job completes, its group permit released
   - Completion hook (#533): `Job::on_complete(&self, &JobResult, JobStatus)`, empty by default, told the final status once it is decided, under every policy, exactly once: by `complete_job` when the work is done or the job ended early (an error policy, a kill, a kill before admission, #407; child jobs too), and by `shutdown` (`Cancelled`) for every job running then. A job still waiting for admission at shutdown never started and is not told. It runs before the handle sees the status (a waiter finds its work done), with the job out of `active_jobs`, under `catch_unwind` (`ActiveJob::tell_completion`); it runs on the executor's loop, so it must be cheap. A job's first queued task counts in `queued_tasks` until dispatched, or a one-task job whose task waited for a pool permit was completed, as succeeded, before it ran. A task that panics is reported as a failed task (#540, see Error policies above), so its job is told like any other (see `docs/dev/job-executor-design.md` "Job lifecycle")
   - The encode port's `encode_tile(TileBuild { source, helpers, stop })` (#449): with a scheduler (every service encoder since #475) it routes first (`Scheduler::decide`): the CPU route is the chunk-row build; on the GPU route a prefetch tile waits its turn to be assembled, the canvas is assembled with the lent helpers (`CanvasAssembly`, permits returned once it is), then `encode_on_gpu`, given the ticket's channel (`ComputeUnits::channel`), claims an upload slot, writes and sends it (#486), a tile moved or handed back is encoded on ISPC (`DdsEncoder::encode`), and a tile the GPU took and failed (`TileEnd::Rebuild`, #531) is built again by the chunk-row build from the chunks the port kept before the assembly. Without one, `DdsEncoder` runs the chunk-row build, its owner and helpers driven together with `futures::join!` (the blocking executor starts a closure only when polled; `join!` also waits for a helper not yet started, bounded by the blocking pool's headroom); the trait's default assembles the canvas and encodes it. `uses_build_helpers()` says whether lending permits is worth it (every `DdsEncoder`; the default is false). Borrowed CPU permits (#450): `TaskContext::try_borrow_cpu(n)` takes up to `n` idle permits of the lane's CPU pool and never waits; only the demand lane borrows (`DEMAND_BUILD_HELPERS` = 4 through `with_build_helpers` on the task, job and factory), so a lone tile X-Plane waits for is built on up to five cores (release, 256 textured chunks: 143.00 ms whole image, 140.44, 71.47, 54.25 and 37.30 ms with 0, 1, 2 and 4 helpers; with every thread building and no helper, the chunk-row build makes 126.0 tiles/s against the whole-image encode's 114.5, so it is not slower when busy; only permits idle at the moment of borrowing are lent, so a busy lane lends nothing; a CPU task queued after the loan may wait for a lent permit, at most until the borrowing build ends). A lent permit is a real permit (the dashboard counts it as CPU in use) and its release does not wake dispatch. The executor's shutdown token (`TaskContext::shutdown_token`) stops a build between rows, a job's cancel does not
   - The encode runs under `metrics::EncodeGuard` (#385): `EncodeCompleted` on success, `EncodeFailed` (decrements the `encodes_active` gauge only) on every other exit, a dropped future included, so the gauge returns to zero after cancelled, failed and panicking encodes
   - Resource pools for concurrency limiting by resource type (Network, CPU, DiskIO)
   - See `docs/dev/job-executor-design.md` for full architecture

9. **Runtime Orchestrator** (`xearthlayer/src/runtime/`)
    - `XEarthLayerRuntime` - Central daemon orchestrator, owns the job channel
    - `RuntimeConfig` - Configuration for the runtime and executor daemon
    - `JobRequest` - Request message with tile, priority, cancellation, and response channel
    - `DdsResponse` - Response with generated DDS data and metadata
    - `RequestOrigin` - Tracks request source (FUSE, Prefetch, Prewarm, Manual)
    - Peer daemon architecture: FUSE, Prefetch, and the two executor daemons are independent
    - `PrefetchLane` trait (`runtime/lane.rs`) - Where prefetch work runs: `submit`, `submit_with_receipt` (outcome only, never tile bytes) and `load()`. The result of a submission is a complete tile in the primary's DDS disk cache, so a lane could run elsewhere
    - `LocalPrefetchLane` - The in-process lane (second daemon + executor). Also carries cache GC jobs via the local-only `job_submitter()`, so GC pauses with prefetch
    - `DemandTracker` (`executor/demand.rs`) - Counts demand jobs in flight with an RAII `DemandGuard` and publishes the pause state the prefetch lane's admission gate reads
    - `XEarthLayerRuntime` hands each lane to its consumers at construction (FUSE gets the demand client, the coordinator and prewarm get the lane), so FUSE cannot reach the prefetch lane by type
    - Channel as mediator pattern for maximum decoupling

10. **Package Publisher** (`xearthlayer-publisher/`, its own crate behind the `xearthlayer-publish` binary since #284; the runtime does not link it, and the shared format lives in `xearthlayer-package/`)
   - Creates distributable scenery packages from Ortho4XP output (ortho tiles and overlays)
   - Repository management with package versioning
   - **Library generations** (#333, `generation.rs`, repository format 2.0.0): each scenery world is a folder `v1/`, `v2/`, ... holding its index, `region_metadata.json`, coverage map, `packages/` and `dist/`; the marker records `current <gen>` (header lines only are rewritten, `[config]` is kept) and every path resolves in it, `--library <gen>` for one command. The root index, metadata and coverage of a 1.x repository are FROZEN for pre-0.5 clients: nothing in 2.0.0 writes them, and `Repository::open` refuses 1.x with `UpgradeRequired`. `upgrade --root-as v1` and `library import <gen> --from <dir>` copy library files (root untouched) and move the working folders the index lists; `staging/` stays at the root as a shared work area. The v2 world is promoted this way before beta.1 (#335; runbook)
   - Archive building with configurable part sizes, in process: the `tar.gz` streams straight into `split`-named parts, each hashed as written (#274)
   - Library index management for package discovery
   - `delete` retires a package: library index entry, working directory and built archives. Assets already uploaded to a hosting provider are deliberately never touched, because they must outlive the index entry while users are still installing from them
   - `release` also records `size.<type>.download_bytes` and `size.<type>.installed_bytes` into `region_metadata.json`; a missing file or missing region entry is a warning, not a failed release, because updating the library index is the release
   - `Ortho4XPProcessor` for ortho tiles, `OverlayProcessor` for overlays
   - DSF files are written as single-entry 7z containers (Laminar profile: LZMA, 16 MiB dictionary) by `DsfCompressor`; X-Plane decodes them natively and the publisher never parses them (#124); the runtime stream-reads only the road networks of the DSFs X-Plane loads, for night road lights (`night/roads/dsf/`)
   - `spec_version` on both package formats is enforced: a MAJOR above `SUPPORTED_SPEC_MAJOR` (`package/spec.rs`) is refused with an upgrade message

11. **Predictive Tile Caching** (`xearthlayer/src/prefetch/`)
    - `AdaptivePrefetchCoordinator` - Prefetch with flight phase detection
    - `GroundStrategy` - Ring-based prefetching for ground operations (GS < 40kt)
    - `PrefetchBox` - Heading-biased sliding box (speed-proportional extent, proportional 80/20 bias, cruise phase)
    - `ExtentCalculator` - Speed-proportional box extent: clamped linear ramp 3.5° at 40kt to `box_extent` (default 7.0°) at 450kt in cruise; the ground box is the full `box_extent`, unbiased
    - `SceneryWindow` - Window config and dimensions holder; dead code, nothing outside its tests constructs it
    - `BoundaryStrategy` - Region lifecycle management (InProgress/Prefetched/NoCoverage/Deferred)
    - `PhaseDetector` - Ground/Cruise flight phase state machine; reset via `on_ground` from AircraftState on telemetry resume
    - `SimState` - Direct sim state detection via X-Plane Web API (paused, on_ground, scenery_loading, replay)
    - `TransitionThrottle` - Grace period + ramp-up after Ground-to-Cruise transition
    - `LoopState` - Per-cycle runner state including `telemetry_paused` flag for stale telemetry safe mode
    - `PrefetchStateObserver` - FUSE-side divergence detector; demotes a `Prefetched`/`NoCoverage` region back to *absent* when FUSE has to generate a tile on demand there, rate-limited to one demotion per region per 120s window
    - Submits tiles to the prefetch lane via the `PrefetchLane` trait; the lane admits nothing while FUSE is waiting on generation (no-harm contract, see `docs/dev/adaptive-prefetch-design.md`)
    - Prefetch-lane tile jobs start with `CachedTileProbeTask` (`tasks/cached_tile_probe.rs`), which skips tiles already cached when the job is admitted
    - `PrefetchState` (`prefetch/state.rs`) - the single dashboard state resolved by precedence (Disabled, Paused (demand), Throttled (frame rate), Holding (takeoff), Deferred (load), Ramping, Active, Idle); `Throttled` while the governor's light is yellow or red
    - **Frame-rate governor (#475)**: `prefetch::governor` (`PrefetchGovernor`, `Observation`, `Limit`, `GovernorStatus` and its `GovernorLight`, `GovernorChoice`, `FrameRateGovernor`, `GovernorDriver` every 500 ms, trusting the frame rate only while telemetry is `Connected` and X-Plane not paused, in replay or loading), chosen by the `prefetch-governor` preflight check, built by `ServiceOrchestrator::start_prefetch`. Reference: the session's high-water mark, the highest admission rate over any full 10 s window while open and trusted, never falling, none before one full window (untrusted ticks clear the window); the window slides and starts at an admission, and counts every admitted tile job (those ending at the cached-tile probe too); below the threshold in use for 2 s without a break it engages at half the reference, then each 2 s still below (and 2 s since the last change) cuts to half the rate prefetch ran since that change, never above the limit, floor 10% of the reference; the raise clock adds, per observation at or above the threshold, the time since the one before (at most `RAISE_CREDIT_CAP`, 1 s), and every 10 s on it raises 10% of the reference, opening on reaching it; an untrusted frame rate opens it. The threshold in use is 30 fps until a floor hold (`FLOOR_HOLD`, 30 s at the floor still below) takes the mean frame rate there as X-Plane's own rate: the threshold becomes 0.9 of it (`OWN_RATE_MARGIN`), lowered by a quarter at most per hold (`FLOOR_HOLD_STEP`); forgotten after 30 fps for 10 s without a break; the info lines name the threshold in use. `GovernorStatus { light, limit, share, note }`, `is_limiting()` (yellow or red) the one statement. No settings. Prewarm goes through the prefetch lane, so it is governed too. The Processors pane's governor column (light, a coloured `●` as the Prefetch line's in either symbol set, never an emoji, and `Frame Rate Governor`, the governor's name capitalised, then `waiting for X-Plane`, `active, open`, `active, limiting 25%`; in the third column of the Scenery System and Caches panes, else right after the longest unit line, at least `GOVERNOR_COLUMN` 25 wide); `governor`/`governor_limit` on the `Prefetch sample`
    - On or off by `prefetch.enabled` alone (and `run --no-prefetch`). `prefetch.mode` was retired in #340: `aggressive` behaved as `opportunistic`, and `disabled` is folded into `enabled = false` on read by `config::upgrade::FOLDED_VALUES` (a retired key's value moved to a current key; the parser applies folds after every section, and `config upgrade` writes them). The throughput calibrator that was meant to choose a mode was removed in #277; `PerformanceCalibration::default_opportunistic()` survives only as the fixed estimate `PrefetchPlan` budgets with
    - `SceneryIndex` (`prefetch/scenery_index.rs`) is built from `terrain/` file names, not file contents (#327): `tile_from_ter_name` takes row, column, chunk zoom and sea from an Ortho4XP `.ter` name and computes `LOAD_CENTER` as the Web Mercator centre of chunk (row + 8, col + 8), verified against every `.ter` of a whole installed world; other names are read and parsed. A whole-world rebuild is about 17 s warm instead of about 260 s
    - **Four-tier filtering**: Memory cache → Patched region exclusion (via `GeoIndex`) → Installed package disk (via `OrthoUnionIndex`) → XEL DDS disk cache (the write-only `cached_tiles` local-tracking shadow tier was deleted in #176 after it was confirmed to never be read)
    - **Backpressure takes the higher of two signals**: `PrefetchLane::load()` (jobs waiting for admission on the prefetch lane, against its `tile_generation` group size) and `fuse_pressure` (memory pinned by open virtual DDS handles, as a fraction of the ceiling in `pinned_budget::PinnedTileBudget`). They diverge at a boundary crossing, where most reads are cache-served and so invisible to the lanes; that collision sets the memory floor per #227. Open handles rather than a read rate because `open`/`release` reach FUSE on every platform and reads do not (macOS page-cache serving). See #246
    - **Two-phase region commit**: Regions marked `InProgress` in GeoIndex during prefetch, promoted to `Prefetched` on completion
    - **Stale telemetry safe mode**: pauses tile submissions when telemetry stale >5s; on resume, reads `on_ground` from AircraftState to reset PhaseDetector before next cycle
    - See `docs/dev/adaptive-prefetch-design.md` for design details

12. **Aircraft Position & Telemetry** (`xearthlayer/src/aircraft_position/`)
    - `StateAggregator` - Combines multiple position sources with accuracy-based selection
    - `PositionModel` - Persistent position model refined by best available data
    - `WebApiAdapter` - Connects to X-Plane Web API (REST + WebSocket) for position and sim state
    - `FlightPathHistory` - Position history for track derivation
    - Position sources: Web API (10m), OnlineNetwork (10m), ManualReference (100m). Position inference from FUSE access patterns (`InferenceAdapter`, `SceneInference`) and the `scene_tracker` module that fed it were deleted in #204: neither had a production caller on any platform
    - Higher accuracy wins; stale high-accuracy can be beaten by fresh lower-accuracy
    - `StateAggregator` logs both telemetry transitions at INFO: `Telemetry timeout, marking as disconnected` when the status is read past the timeout, and `Telemetry back, marking as connected` with `gap_ms` on the next telemetry after one (never for the session's first). The prefetch runner's `Telemetry stale`/`Telemetry resumed` pair is its own safe mode, past 5 s only
    - `AircraftState` includes `on_ground: bool` propagated from SimState → WebApiAdapter → aircraft_position → prefetch

13. **Ortho Union Index** (`xearthlayer/src/ortho_union/`)
    - `OrthoUnionIndex` - Merged index of all ortho sources (patches + packages)
    - `OrthoUnionIndexBuilder` - Builder pattern for index construction
    - Parallel scanning via rayon for performance
    - Lazy resolution for `terrain/` and `textures/` directories (skips pre-scanning)
    - Index caching with mtime-based invalidation
    - `IndexBuildProgress` - Progress reporting with factory methods
    - Priority resolution: patches (`_patches/*`) sort before regional packages
    - `dds_tile_exists(row, col, zoom)` - Checks if DDS tile exists on disk (used by prefetch)
    - `resolve_lazy_filtered(path, predicate)` - Source-filtered lazy resolution (used by FUSE with GeoIndex)

14. **Package Install Queue** (`xearthlayer/src/manager/queue/`)
    - `InstallQueue`: a downloader thread and an installer thread; downloads run ahead of installs, installs run one at a time in order. `PackageInstaller` does the work as its `Stages`. A panicking stage fails only its own job
    - Sizes (#324, #325): `InstalledPackage::size_bytes()` is lazy, so `run` never sizes anything. `manager/sizes.rs` `SizeRecord` keeps sizes in `{install_location}/.xearthlayer-package-sizes` (beside the packages, never inside one: a package folder's mtime keys the ortho union index cache); the installer records `Extracted::bytes` after the swap, an unrecorded package is walked once on first use and recorded, and an entry counts only while the package's version and metadata file mtime match
    - `DiskLedger` budgets two filesystems: a package's parts (`s`) on temp until it installs or fails, and its estimated tree (`TREE_MULTIPLIER` = 3, times `s`) on the packages filesystem, which stays charged once installed. `Capacity::Split` waits on temp and refuses on packages; `Capacity::Shared` (one device) admits only if `installed + sum(3*s before j) + 3*s[j] + sum(s from j)` fits for every admitted j. The installer never waits, so the threads cannot deadlock. `Stages::capacity` is read once per busy period, never mid-install
    - Removes (`packages remove` too) skip the downloader; `submit` refuses a second job for the same package
    - `CancelToken` per job, checked per buffer and per tar entry, and again when a download returns, so a download that completes after its cancel ends Cancelled instead of joining the install queue (#500); the tree is extracted from the verified parts straight into `.xel-staging-*` beside its destination (no joined archive; each part is deleted once read), then the swap (`manager/aside.rs`: rename old aside, rename staged in, delete old after `end_swap`) is the only step that cannot be cancelled. A cancelled job finishes only after its temp tree is deleted (a downloaded one waits in `Phase::Cancelling`), so `wait_for` returning means temp is clean; `abandon` does not wait
    - `flock` on `{temp_dir}/.queue.lock` allows one package operation at a time; `sweep` runs on the queue's downloader thread (`start` returns at once, no job starts until it is done) and deletes `install_*`, `.xel-staging-*` and `.xel-removed-*` leftovers, and renames a `.xel-aside-*` back when its package folder is missing (else deletes it). A remove renames straight to `.xel-removed-<name>` before its slow delete, so an interrupted remove is never restored as a half-deleted package; the aside rule applies only between a swap's two renames
    - CLI signals (`xearthlayer-cli/src/signals.rs`): first SIGINT cancels, a second one or SIGTERM/SIGHUP abandons (exit 130, 143, 129 by the first signal); a stop request is remembered across the per-package queues of a multi-package remove; with no queue running, the default action. `run` is on it too (#314): `SignalWatch::start_for_shutdown` raises the shutdown flag its dashboard and headless loop poll on any of the three, started before `ServiceOrchestrator::start` so a signal during startup (mount and scenery index) is remembered rather than given the default action, which left the mount up; the first signal gives the exit code (`CliError::Stopped`), and the mount comes down even when the dashboard failed on the dead terminal. SIGHUP also points stdout and stderr at `/dev/null` (`detach_terminal`): `println!` and ratatui's `Terminal` drop panic on a write to a dead terminal, which turned a clean exit into exit 101. crossterm is built with `use-dev-tty` because its default event source loops forever once the terminal is hung up, so neither TUI would ever see the flag
    - While the dashboard owns the terminal, `StderrDetour` (`xearthlayer-cli/src/stderr_detour.rs`, #358) points fd 2 at the flight log (appended, as tracing's appender is) or `/dev/null`, and puts the terminal back when it drops, unless SIGHUP took it. C libraries write warnings to fd 2 past `tracing`, and a panic message would otherwise be lost with the alternate screen. Its tests live in `xearthlayer-cli/tests/stderr_detour.rs`, a process of their own that compiles the module from its source (#471): in the unit-test binary every neighbour's panic message reached their sink and the `signals` tests' SIGHUP kept fd 2 from coming back. No unit test may move fd 2
    - Logging (#320): `xearthlayer-cli/src/logging_init.rs` `LogTarget`, decided per command by `main.rs` `log_target` (exhaustive). Only `run` writes `logging.file` (truncated at start); the `packages` commands and the manager append to `paths::packages_log_file()` (`xearthlayer-packages.log` in the state directory, one "Session started" line per command); every other command writes no log file. Nothing but `run` may open `xearthlayer.log`

14b. **Package Manager TUI** (`xearthlayer-cli/src/ui/packages/`)
    - `xearthlayer packages` with no subcommand opens it when stdin and stdout are terminals; otherwise the command help prints. `xearthlayer setup` offers it at the end (`offer_manager`). Four tabs: Local, Library, Progress, Settings
    - `AppState::update(Input, Instant) -> Vec<Effect>` (`app.rs`) is pure: no terminal, network or disk, so every rule is tested by calling it. `Effects` (`effects.rs`) carries the effects out and answers with `Msg`s on one channel; slow reads run on a worker thread
    - The `InstallQueue` starts on the first job and is released (with its `.queue.lock`) when idle, after one overlay rebuild if an overlay changed. `ChannelObserver` runs under the queue's lock, so it only does an unbounded `send`
    - The `actions` module (`commands/packages/actions.rs`) is shared with the CLI handlers: `library_status`, `plan_install`, `check_removal`/`check_replacement` (`RunActive`), `RESTART_NOTE`, `rebuild_overlays`
    - While `xearthlayer run` is alive (`system::process::running_instance` on `paths::lock_file()`), updates, deletes and installs over an installed package are refused; new packages install. The banner and keypress refusals use the cached answer; `Effects` checks again when it carries out `Remove` or `Submit` (whose `replacing` names the installed packages). This replaced a mount-point check that never fired after consolidated mounting
    - Settings tab (#336): the `[packages]` keys of `config::help::PACKAGES_SETTINGS`, help from `config::help`, the one source for the TUI and the `config.ini` comments. Saved through `ConfigKey::set` and an atomic `ConfigFile::save_to`; the `Effects` settings are an `Arc<RwLock<Settings>>` read per job, so a saved value reaches the next queue. Read-only while `run` is active or any job is unfinished (`AppState::settings_refusal`)
    - `JobId`s come from one process-wide counter, so the job rows the TUI keeps across released queues never share an id
    - `runner.rs`: 50 ms key poll, 1 s tick, every signal handled so the terminal is restored; first external SIGINT quits as a confirmed `q`, a later one or SIGTERM abandons, SIGHUP abandons and stops drawing (exit 130, 143, 129)
    - See `docs/package-management.md` (user) and `docs/dev/package-manager-design.md` (design)

15. **Version Update Checker** (`xearthlayer/src/update/`)
    - `VersionManifest` - Serde model for remote `version.json`
    - `UpdateInfo` - Update notification data (current version, latest version, homepage)
    - `UpdateChecker` trait - Abstraction for version checking (dependency injection)
    - `RemoteUpdateChecker` - Production implementation with HTTP fetch and 24h disk cache
    - Non-blocking: spawned on Tokio runtime, never delays startup
    - Cache at `paths::version_check_file()`, in the state directory (mtime-based 24h expiry)
    - TUI dashboard shows persistent footer when update available
    - Configurable via `general.update_check` (default: true)

16. **Path Resolution** (`xearthlayer/src/paths/`)
    - `BaseDirectories` trait with `XdgDirectories`, `AppleDirectories`, `LegacyDirectories` and a test double
    - Four roles: config, cache, data, state. **macOS collapses config and data into one directory** and has no `dirs::state_dir()`, so the platforms differ in shape and not only in values
    - Role accessors (`config_file()`, `packages_dir()`, `log_file()`, ...) are the only supported way to get a path. **Never construct one from `home_dir()`**
    - Platform selected with `cfg!`, not `#[cfg]`, so both implementations are compiled and tested everywhere
    - `LAYOUT_VERSION` and `general.layout_version` record which layout a config conforms to; **0 means pre-0.5.0**, and `ConfigFile::default()` uses 0 deliberately because the parser overlays a file onto the defaults
    - One site intentionally still names `~/.xearthlayer`: `preflight/mod.rs` `legacy_default_packages_dir()`, which detects a pre-XDG install
    - See `docs/directory-layout.md` and `docs/dev/preflight-design.md`

17. **Preflight Checks** (`xearthlayer/src/preflight/`, `xearthlayer-cli/src/preflight/`)
    - `Preflight<C>` trait and `Runner<C>` in the library, generic over context; the concrete checks live in the CLI
    - Executed in `main()` **before command dispatch**, so `run` and `setup` get the same answer to "does this installation exist"
    - `BootstrapContext` accumulates validated inputs (config, install location, Custom Scenery path); carries **inputs, not constructed services**
    - Registration order is execution order, asserted by test. No dependency graph
    - `inspect` is pure and `remediate` acts, so the registry can also be run as a report; remediation is verified by a second inspection
    - Checks never call one another. A check reading an absent contributed value returns `Unsatisfied` **naming** it rather than unwrapping
    - Platform exclusion uses `cfg!` in `applies()`, not `#[cfg]`, so macOS-only checks are still compiled and tested on Linux
    - X-World Pro (#213): `xworld-pro-detect` contributes `xearthlayer::xworld_pro::Detection` when `packages.xworld_pro` is on (hint only when off), `xworld-pro-order` stops or continues on a bad `scenery_packs.ini` order via an injected `ConfirmOrder` (asks only when stdin and stderr are terminals, one key, `s` or `c`; a `c` is remembered as a SHA-256 of the file in `paths::xworld_order_accepted_file()` until it changes; #326), `xworld-pro-setup` warns; overlay consolidation leaves active continents out via `OrchestratorConfig.xworld_pro`. See `docs/x-world-pro.md`
    - Warnings go to stderr, the log (WARN, with the check name) and `BootstrapContext::startup_warnings`; the dashboard's Status pane shows their count, because it replaces the screen they were printed on (#326)
    - GPU checks (#475, #487): `gpu-detect` enumerates once (`GpuInventory`, the detector injected through `RegistryEnv::detect_gpus`) for `run` with `gpu` or `auto` (on macOS only `gpu`), `setup` except on macOS, and `diagnostics`; `gpu-selection` (`run` with `gpu` or `auto`) plans with `plan_units`, contributes the `UnitPlan`, logs the startup line, stops the run under `gpu` on an entry that matches no adapter or no GPU and on two entries of one adapter, and warns, one warning a line each, on the rest. Both registered after `no-running-instance`, before `prefetch-governor`. `run` pairs them in one `SessionGpus` (`with_session_gpus`; `SessionGpus::new` refuses a plan naming an adapter the inventory lacks, and a plan naming a GPU with no inventory stops the run, `GPU_DETECT_DID_NOT_RUN`) for `ServiceConfig::gpus`; the service, the wizard's GPU step and `diagnostics` never enumerate, and the session's compressor is `BootstrapContext::compressor` (`run --compressor` first). `gpu-detect` also applies to `config gpu` except on macOS. See `docs/dev/preflight-design.md`
    - `prefetch-governor` (#475), registered last: `run` while `BootstrapContext::prefetch_off()` is `None`; contributes `GovernorChoice::FrameRate` (`BootstrapContext::governor`, passed by `run.rs` `apply_session` in `OrchestratorConfig::governor`); never warns
    - See `docs/dev/preflight-design.md`

18. **GeoIndex** (`xearthlayer/src/geo_index/`)
    - `GeoIndex` - Type-keyed, region-indexed geospatial reference database (thread-safe, ACID)
    - `DsfRegion` - 1°×1° DSF region coordinate type
    - `GeoLayer` trait - Marker trait for storable layer types (`Clone + Send + Sync + 'static`)
    - `PatchCoverage` - Layer type indicating a region is owned by a scenery patch
    - `RetainedRegion` - Layer type tracking regions in the SceneryWindow's retained set
    - `PrefetchedRegion` - Layer type tracking prefetch state per region (InProgress, Prefetched, NoCoverage, Deferred)
    - **Region retirement (#226)**: `NoCoverage` is reachable *only* when the scenery index attributes zero tiles to a region. A region with indexed tiles that is merely slow or stuck is `Deferred` — a non-terminal state that expires on a 20/30/40/60s ladder — so its tiles stay retryable
    - Locking: `RwLock<HashMap<TypeId, DashMap>>` — rare write locks, concurrent reads via DashMap shards
    - `populate()` provides atomic bulk loading (builds outside lock, swaps in)
    - Used by FUSE (`is_geo_filtered`), prewarm, and prefetch for patch region exclusion and prefetch state tracking
    - See `docs/dev/geo-index-design.md` for design details

19. **Night Lighting** (`xearthlayer/src/night/`)
    - Recipe reader (`recipe.rs`): OXO `.oxn` format 1
    - `RecipeStore` (`store.rs`): recipes found via each ortho source path, `night/<block>/<tile>.oxn`
    - `LitTextureSource` / `BlackLitSource` (`service.rs`) and the 152-byte minimal black DDS (`layout.rs`)
    - FUSE routes `_LIT.dds` names (`TextureKind::Lit`, `LIT_INODE_FLAG`) to the lit source, never the executor
    - Phase 2a: `NightLitSource` (`service.rs`) answers lit `stat`/`open` with the real file size for the player's texture setting; `LaminarArt` (`laminar/`) reads the installed lit art, `StartupTextureSetting` (`prefs.rs`) reads the setting once at start, and `footprint.rs` gives a texture's ground footprint (whether it has light is `RecipeField::has_light`, phase 2b) and `layout.rs` (`LitLayout`) sizes the file. Wired by `MountManager::set_night_lighting` from `night.enabled` (default true); when the X-Plane installation is not found the black default stays. The outcome is recorded as `night::NightLighting` (Off, Lit, Dark) and read by the dashboard's Status pane through `ServiceOrchestrator::night_lighting()`
    - Generator (`generator/`): `LitGenerator::generate(&LitRequest) -> RgbaImage` is infallible and `encode_visible` (opaque black returned as zeros, chain and dimming through exact tables, #439; levels visited one at a time in place, about 3.7 MiB held for a 1024 px texture instead of 24 MiB, #440) BC1-encodes level by level through `dds::compress_level` with `IspcCompressor` named (never `texture.compressor`) into one buffer of the exact payload size (#392), dimming the first two visible levels to a quarter and half of the light (`FADE_RAMP`, sRGB-corrected; an eighth was not seen in flight) so X-Plane's level-by-level page-in dims a texture in two steps, the fade spread over two mip levels for the wide view's sides, and flooring every encoded level after its dimming so a texel whose largest stored channel is below `BC1_FLOOR` (8) is black (BC1's RGB565 turned very dim texels green and purple, flight 7), then repairing, after ISPC, every block whose decode tints a texel green or purple that its source is not (`generator/bc1_repair.rs`: coordinate descent over the endpoints one 565 step at a time, mode kept, replaced only when the error drops; ISPC put dim lamps of (9, 7, 5) on lavender (8, 4, 8), flight 9; `LIT_GENERATOR_VERSION` 10); the top level X-Plane uploads (shown under the 3D scenery, for the nearest textures only) is black, so X-Plane's objects alone light the ground there (generated at a twelfth of the light its street lamps were too coarse and inaccurate, 2026-11-19), and `LitLayout::read_lit` composes header, zeros for every level above the visible ones and payload, `LitLayout::reaches_payload` telling whether a read needs it; the first visible level stays fixed in metres at every texture setting because the uploaded level's texel size sets where levels change, except below ZL16, where it is capped at `MAX_FIRST_VISIBLE_BELOW_ZL16` (2048 px, #431; ZL12 to 14 at t >= 3), and on a capped texture only the road glow is rastered at the uncapped density, `LitLayout::road_supersample()` (at most 2), in 128-row bands, and averaged down (`RoadField::raster_supersampled`), so lamps stay points; the footprint fingerprint hashes the supersample only when above 1, so every other fingerprint is unchanged; every lit read is logged at debug (`Night lighting: lit read`) with its offset. `CpuLitGenerator` (`cpu.rs`) computes each texel from its ground position alone, with per-texel work hoisted into per-texture tables (`FieldSampler`, #437) and a class mask and black stop (#438), byte for byte the same: `RecipeField` (`field.rs`) gives bilinear brightness and class weights from globally indexed cells, each tile on its own grid and scale and longitudes wrapped at the antimeridian (#434) (warped by value noise, `noise.rs`, so class edges are soft and cross 1 degree tiles), `gain.rs` maps VIIRS radiance and `night.brightness` (0.5 to 1.5) to a gain, and `tiling.rs` samples the Laminar pattern decoded by `laminar/pattern.rs` with hex stochastic tiling in Web Mercator metres; the LED stage (`led.rs`) turns neighbourhood patches LED white by class, VIIRS brightness and package region, keeping luminance times `LedModel::energy`, and the texels that stay sodium are toned part of the way towards a 3200 K white at a slightly raised luminance (`SodiumTone`, #363), never dimmer than Laminar's bytes, each texel decoded once (`led::Toner`, `PreparedTone` once per request, `Decoded`) and byte luminance read from `srgb::linear_table()` (#436); the lit mip chain is averaged in linear light (`lit_chain`), not with the ortho `MipmapGenerator`, because stored-value averaging darkened and warmed distant towns (#363). `NightLitSource` serves the result after the blank levels via `LitLayout::read_lit`: payloads cached in memory in two parts (`night/payloads.rs` `PayloadMemory`, #432): the first visible level (head) and the levels below it (tail), each LRU, sized by `service/cache_layer.rs` `memory_budgets` (`LitMemoryBudget`): night lighting takes `LIT_MEMORY_SHARE_PERCENT` (15%) of `cache.memory_size` out of it, the ortho memory tier keeping 85%, with the tail the larger of `LIT_TAIL_SHARE_PERCENT` (40%) of the share and 192 MiB and the head the rest; below the crossover (15% under 256 MiB, `cache.memory_size` under about 1.67 GiB) it is `LitMemoryBudget::FLOOR` (tail `LIT_TAIL_CACHE_BYTES` 192 MiB, head `LIT_HEAD_CACHE_BYTES` 64 MiB) on top and ortho keeps all of it; monotonic, logged at startup (`Memory budgets: ...`), passed to the source by `NightLitSource::with_memory_budget`; the pre-generation bound is half the tail in ZL16 tails, capped at 512; keyed `(row, col, zoom)`, separate allocations; the tail is kept on every load, the head only when a read reaches it (X-Plane reads the small levels first and most textures never read the head), and a read is composed from the parts its range overlaps by `LitLayout::read_lit`; on disk in the lit tier (see Cache System), written as header and payload slices (`Cache::set_parts`), at most `MAX_PENDING_WRITE_BACKS` (16) pending, more dropped and counted; concurrent loads of one footprint coalesced (a `DashMap` of `OnceCell` load slots; a read joining a load keeps the parts it wants itself); generation permits `(cores / 8).clamp(2, 4)` admitted by priority (`night/admission.rs`, #433): reads of the head, then reads of the tail, then pre-generations, first come first served within a class, a read joining a load raising its class; when the probe first commits a footprint lit, `night/pregen.rs` queues a pre-generation (at most `MAX_QUEUED_PREGENERATIONS` 512, half the tail memory in ZL16 tails by const assertion, more dropped and counted; `permits - 1` workers, at least one, so a permit is always left for reads; no worker takes a footprint while `DemandTracker` reports ortho demand in flight, the receiver passed through `NightLitSource::with_demand_gate` from `XEarthLayerService::demand_in_flight()`), a tail-only load at the lowest class that loads nothing when the tail is in memory and reads the lit tier rather than generating when it holds the entry, on a source built with `NightLitSource::shared()`, stopped by `LitTextureSource::shutdown()` first in `MountManager::unmount_all`; 2 probe permits, 2 lit disk permits and 2 road extract permits, which a compile-time assertion holds to a third of `BLOCKING_POOL_HEADROOM` (10 of 10: the night share, a third of the 32 headroom, is fully used), recipe reads retried twice then given up on per tile for the session (`SessionRecipes`), Laminar art reads (`ArtFiles` seam, single-flight) retried the same way (`night/retry.rs`; a missing file is dark, not retried) and a payload kept in memory only when one of its own art lookups met a file given up on or one the fingerprint walk does not cover (`ArtRecord`, `pattern_recorded`, #435), a generation missing a recipe served full-size black and not cached in memory or on disk, first committed probe answer wins. `has_light` is `RecipeField::has_light`, which follows the generator's sampling model (class reach and bilinear brightness reach, gain above zero) so it never answers dark where the generator lights. Tuning continues by flight
    - Lit serving statistics (`night/stats.rs`, #426): `LitStats` logs `Night lighting: summary` at debug every 60 s (nothing for an idle window; the task holds only `Weak`s): reads by outcome with latency (a memory hit is a load that did not run on a payload cached before the call, a load that did not run otherwise is `joined`), probes by answer with permit and road waits, generations with permit wait and generation time apart and `roads_ready_at_permit`, write-backs skipped by first reason, payload cache hits, joins, misses, hit rate and size evictions per part (`payload_head_*`, `payload_tail_*`) with entries and bytes, generations and permit wait by class (head read, tail read, pre-generation), pre-generations queued, dropped, started, cancelled, generated, skipped (memory, disk), joined, black and uncached (not kept) with the queue peak, write-backs dropped at the bound, lit disk tier hits and misses by reason (`disk::check_entry`), writes and pending peak. Log only, no dashboard
    - Road lights (`roads/`): lit textures carry chains of lamps along the roads the sim presents, read at run time from the DSFs X-Plane loads for each 1 degree tile. `PackIndex` (`packs.rs`, directory listings only, built once on first use; one root per pack and six-byte entries, a standard DSF path rebuilt from its root, other spellings in a side table, 1.1 MiB for 181,290 DSFs) orders them as `scenery_packs.ini` does, Global Scenery last, XEL's own mount skipped; networks and `sim/exclude_net` zones come from overlay DSFs only (`sim/overlay 1`), as X-Plane shows every overlay's network but one base mesh's (XEL's own wherever lit textures are served): any other base mesh, Global Scenery's included, is read only to its HEAD (`ReadMode::OverlaysOnly`) and gives nothing, so a tile no overlay gives a road has no road glow, as in the sim (no fallback); a DSF whose header names another tile is skipped; `read_dsf_file` (`dsf/`) streams a raw DSF or the single entry of a 7z forward only, keeping HEAD properties, whether DEFN's NETW names a network (the name is not kept), PO32/SC32 lon, lat and junction bit, and CMDS, stopping as soon as the roads are known, under absolute caps (512 MiB DSF, 256 MiB kept atom, 2^25 pool points and walk visits). `Merger` (`merge.rs`) merges top down: a segment with any point in a higher DSF's `sim/exclude_net` zone is dropped, and a rectangle zone over the whole tile stops reading lower DSFs (X-World Pro's road packs skip Global Scenery this way); classes by subtype in `class.rs`, only motorways, ramps, primary and secondary roads glow (`RoadClass::is_lit`: local streets, minor roads and footways covered four times the texels X-Plane lights, flight 2026-11-14; dropped by the reader with 74 `#Pedestrian`, rail and power; unknown unlit and logged once). `MergedRoads` stores u16 offsets and one byte per segment (class and point count, so a segment of more than 32 points is stored as pieces sharing the joint), sorted by the 1/256 degree cell of the box's south-west corner with a per-cell prefix index (512 KiB, only where it costs less than a 4-byte box per segment), segments spanning more than one cell in a boxed list, and an 8 KiB occupancy bitmap that answers `crosses` per cell (Geneva XWP 1.1 MiB, Tokyo 4.0 MiB); consumers visit through `for_each_chain_near` and `ChainRef`. `RoadField::raster` (`field.rs`) draws every glowing road as lamps (`RoadModel::lamps`, `LampParams::DEFAULT`: every lamp lit, one per 32 m of ground, half the continuous glow's light per metre, flight 4), each a point glow with the class sigma (the lamp sigma a floor) and the class intensity (times the lamp's), or with `lamps: None` the continuous glow of per-class half width and Gaussian sigma; per-row sigma at least a texel, max not sum, culled by `reach_deg`, which the probe uses too; the generator adds it last in linear light with level from a VIIRS floor (`country`), not the gain, colour following the texel's LED patch or the toned road sodium; an empty field leaves output byte for byte; no config key. `RoadService` (`service/`): per-tile builds in their own task, coalesced, under `ROAD_EXTRACT_PERMITS` (2), the permit released before the detached disk write (at most `ROAD_WRITE_BACKLOG` (2) tiles' writes pending, more dropped and counted as `road_writes_dropped`; each entry's write takes one lit disk permit, so a lookup waits for one entry at most; the lit disk permits are one `LitDiskPermits` set the mount manager gives the lit source and the road service, #429); LRU tile cache weighted by `MergedRoads::bytes` (128 MiB); only 7z overlay extractions cached in the lit tier (`roads:{lat}:{lon}:{hex16}`, the hex hashing `ROAD_EXTRACT_VERSION` (4) with the path so earlier versions' entries are never loaded; fingerprint of `ROAD_EXTRACT_VERSION` and the DSF's path, size, mtime); wait budgets per build, 2 s probe and 10 s generation, set by the first caller of a build and running from the build's extract permit, capped from the first ask at 5 s for probes (`ROAD_PROBE_CAP`) and 10 s for generations (#429; a rebuild after eviction gets fresh ones); a probe reads the recipe first and waits for roads only when the recipe leaves the footprint dark (#428); a generation whose road wait timed out looks again at its permit (`tiles_now`) and takes tiles ready since (#427); each build records the DSFs it read (`ReadFrom`, `fstat` on the read handle), and a payload is written to disk only when the identity pass agrees with them, else kept in memory only (`RoadSourcesChanged`, #430); DSF-open hints ignored while `ROAD_HINT_BACKLOG` (8) builds are pending. FUSE `lookup` and `open` of a real `Earth nav data/*/*.dsf` call `dsf_seen`, gated by `wants_dsf_hints()` read once into a bool. The road tiles of a footprint are those of the footprint grown by `max(FIELD_MARGIN_DEG, reach_deg)`. The probe answers lit when a road crosses the footprint grown by the glow reach, a late road never changes a committed size (`answered_before_roads`), a payload generated while a road tile was still building is kept neither in memory nor on disk (the next read regenerates), one generated after a tile failed stays in memory only, and the lit fingerprint covers `ROADS_VERSION` (reader, class table, merge and source rules, quantisation, kernel), the road model digest and each tile's DSF identities in priority order (`LIT_GENERATOR_VERSION` 10); a DSF identity pass that fails leaves no fingerprint (memory only). Events are debug, `Night roads: ...`; measured cost in the design doc
    - Publisher copies `yOrtho4XP_Night/` recipes into the package's `night/` folder
    - See `docs/dev/night-lighting-design.md`

### Module Dependencies

```
xearthlayer-cli
    └─→ service/facade (XEarthLayerService::start())
            ├─→ service/cache_layer (CacheLayer) ───────────────────────┐
            │       ├─→ cache/service (CacheService)                    │
            │       └─→ cache/providers (Memory, Disk with internal GC) │
            │                                                            │
            ├─→ runtime (XEarthLayerRuntime orchestrator) ──────────────┤
            │       └─→ executor (2x ExecutorDaemon: demand + prefetch) │
            │               └─→ jobs (DdsGenerateJob)                   │
            │                       └─→ tasks (DownloadChunks, BuildAndCacheDds) │
            │                                                            │
            ├─→ fuse/fuse3 (async multi-threaded FUSE) ─────────────────┤
            │       ├─→ uses DdsClient (demand lane) for tile requests  │
            │       └─→ uses GeoIndex for patch region filtering        │
            │                                                            │
            ├─→ prefetch (AdaptivePrefetchCoordinator) ────────────────┘
            │       └─→ uses PrefetchLane + GeoIndex for background prefetch
            │
            ├─→ geo_index (geospatial reference database)
            ├─→ provider (Bing, Go2, Google - async variants)
            └─→ dds (DDS encoding: DdsEncoder, built by service/builder, used by the executor's encode port)
```

### Coordinate System

Uses **Web Mercator** (Slippy Map) projection:
- Tile coordinates: (row, col, zoom)
- Each tile = 16×16 chunks of 256×256 pixels = 4096×4096 total
- Chunk zoom = tile zoom + 4 (e.g., tile zoom 12 → chunk zoom 16)
- Named constants: `CHUNKS_PER_TILE_SIDE` (16), `CHUNK_ZOOM_OFFSET` (4) in `coord/types.rs`
- Canonical conversion: `TileCoord::chunk_origin()` → (chunk_row, chunk_col, chunk_zoom)

### Threading Model

- Main thread: CLI and signal handling
- Tokio runtime: Multi-threaded async runtime for all I/O
  - Worker threads: tokio default (one per core)
  - Blocking pool: capped at `LaneSizing::blocking_threads_required()`
    (demand `cpu + disk_io` + prefetch `cpu + disk_io` + `BLOCKING_POOL_HEADROOM`), built by
    `runtime::build_service_runtime()` — **not** tokio's 512 default
  - FUSE operations via fuse3 (native async)
  - HTTP downloads via async reqwest
  - DDS encoding via spawn_blocking (CPU-bound)
- Cache cleanup daemon: Background memory/disk eviction

All FUSE operations run asynchronously via fuse3, enabling true parallel
processing of X-Plane's concurrent DDS requests. CPU utilization improved
from ~6% to ~45% during scene loading.

### Process Memory Management (#227)

Two process-level settings bound memory growth on long flights. Both are
applied in code, not by environment variable, and both have flight evidence:

- **`mallopt(M_MMAP_THRESHOLD, 1 MiB)`** — called by `configure_allocator()` as
  the first statement in `main()`, before anything allocates. glibc's threshold
  otherwise adapts *upward* past the 10.66 MiB tile size after a single
  alloc/free cycle, after which tiles come from arenas and are never returned
  on free. Pinning it cut committed memory 37% at matched work. Override with
  `MALLOC_MMAP_THRESHOLD_`.
- **Blocking pool cap** — tokio's 512 default let the pool reach 581 threads,
  and each excursion ratcheted glibc's arena high-water mark by ~420 MB. The
  arena reached 6,166 MB while holding 572 MB of live data.
- **`mallopt(M_ARENA_MAX, 4)`** — glibc's default of `8 x ncores` (256 here)
  lets every burst recruit fresh arenas, each keeping its own high-water mark
  for the life of the process, so the total is the sum of every peak ever
  seen and never converges. Capping the count removes the supply: the sum
  saturates once each arena has seen its worst burst. On the reference leg the
  arena settled at 3,916 MB within six minutes and held to the byte — peak
  concurrent demand (3,093 MB) plus ~27% headroom — against 6,091 MB still
  climbing at hour 10.75 uncapped. Override with `MALLOC_ARENA_MAX`.

Both pins defer to an explicit `MALLOC_*` variable or `GLIBC_TUNABLES` entry:
`mallopt` silently overrides what glibc read at startup, so without that check
a user's own setting would vanish with no diagnostic. **Both are `cfg`-gated to
`linux-gnu`** — macOS uses libmalloc and currently has neither these fixes nor
the allocator telemetry.

DDS payloads are `bytes::Bytes` end to end (#237): a tile is 10.66 MiB and a
FUSE read wants ~4% of it, so cloning a payload costs more than delivering it.
`Bytes` clones are refcount bumps, and the FUSE read path slices rather than
copies.

Diagnosing memory in the field: `docs/dev/memory-telemetry.md`.

### Concurrency Limiting

All job executor operations are protected by resource pools with semaphore-based
limiting to prevent resource exhaustion under heavy load. Each resource type has
tuned concurrency limits. The figures below are the **demand lane's**. The prefetch
lane has its own pools, sized by `LaneSizing` (`executor/lane_sizing.rs`) as
`ceil(demand x prefetch.capacity_share)` per pool (default 0.35, range 0.05 to 0.50,
the only user-facing sizing setting besides `network.connections`), `tile_generation = 2 x (prefetch cpu + prefetch network)`
and its own 1024 HTTP permits, not scaled by the share (connections cost X-Plane no CPU, and prefetch
downloads are bound by connections in flight). The old shared-pool prefetch quota
(`max_prefetch_fraction`, `prefetch_in_flight`) was removed in #296:

- **Network pool (download tasks)**: `clamp(ceil(cpu_capacity * 1.5), 8, 64)` — pipeline-balanced with CPU pool
- **HTTP semaphore (chunk connections)**: 1024 shared across the demand lane's download tasks
- **`network.connections`** (#367, `config/network.rs` `NetworkLevel`): `max`, `high`, `medium`, `low` scale every network connection limit to 100%, 75%, 50% or 25% (`NetworkLevel::percent`, field-tested: an ISP box that dropped the network at 820 per lane held at 256, #353; rounded up, never below 1; 80% and 65% in 0.5.1, two thirds and one third before): both lanes' HTTP permits (`ServiceConfig::chunk_download_config`, `LaneSizing::at_network_level`), the imagery client's HTTP/1.1 idle pool (`ReqwestFactory::at_network_level`, through `MultiplexedClient::for_imagery`) and package part downloads (`ConfigFile::package_downloads()`, the only reader of `packages.concurrent_downloads` for downloading). For home routers that drop the network when their connection table fills (#353). The default is `high` (`NetworkLevel::default()`), so the 1024 figures above are `max`. A level, never a number; on HTTP/2 hosts the level's requests ride a few multiplexed connections, so it sets requests in flight, not sockets; pools that bound host CPU and disk are not scaled
- **CPU-bound work** (assemble + encode): `max(num_cpus * 1.25, num_cpus + 2)` shared limiter; a demand tile's build may borrow up to four idle permits for helper threads (#450), never waiting
- **Disk I/O pool**: `DEFAULT_DISK_IO_CAPACITY` = 64, flat
- **Tokio blocking pool**: `LaneSizing::blocking_threads_required()` = demand
  `cpu + disk_io` + prefetch `cpu + disk_io` + `BLOCKING_POOL_HEADROOM`. The CPU
  and disk I/O pools of both lanes dispatch through `spawn_blocking`, so their
  sum is the worst-case demand for blocking threads (#227)

The `ResourcePool` struct (`executor/resource_pool.rs`) manages concurrency by
resource type. Each task declares its `ResourceType` and the executor acquires
permits before execution.

**Design rationale**: Tasks declare their resource requirements (Network, CPU, DiskIO)
and the executor manages permits automatically. This prevents deadlocks that occurred
when separate limiters were used for sequential stages.

## CLI Commands

```bash
# Core commands
xearthlayer                         # Defaults to 'run' (mount all packages)
xearthlayer setup                   # Interactive setup wizard (first-time configuration)
xearthlayer init                    # Create config file with defaults
xearthlayer run                     # Mount all packages and start streaming (primary command)
xearthlayer run --debug             # Enable debug-level logging for xearthlayer crate
xearthlayer run --profile           # Enable Chrome Trace profiling (requires --features profiling)
xearthlayer run --no-prefetch       # Disable prefetch system
xearthlayer run --no-cache          # Memory cache only: no disk tiers, no prefetch, this session
xearthlayer run --airport ICAO      # Pre-warm tiles around airport before starting
xearthlayer run --compressor auto   # Encoder for this session (software, ispc, gpu, auto)
xearthlayer diagnostics             # Show system info, config, and health status
xearthlayer cache clear|stats       # Cache management
xearthlayer migrate [layout|status]  # Move between directory layouts (--dry-run supported)

# Scenery index cache
xearthlayer scenery-index status    # Show cache status and tile counts
xearthlayer scenery-index update    # Rebuild index from installed packages
xearthlayer scenery-index clear     # Delete the cache file

# Package management (<reg> may be the start of a code: NA, NA-CANADA; #293)
xearthlayer packages                # Package manager TUI (no subcommand; command help without a terminal)
xearthlayer packages list           # List installed/available packages
xearthlayer packages install <reg>... # Install every package the codes select (or --all)
xearthlayer packages update [reg]   # Update packages
xearthlayer packages remove <reg>...  # Remove packages (or --all; whole set validated, one prompt)
xearthlayer packages info <reg>     # Show installed package details
xearthlayer packages check          # Check for updates

# Tile patches (custom mesh/elevation tiles from airport addons)
xearthlayer patches list            # List installed patches, in priority order
xearthlayer patches validate [--name <patch>]  # Validate patch structure
xearthlayer patches path            # Show the patches directory

# Configuration management
xearthlayer config path             # Show config file path
xearthlayer config list             # List all settings
xearthlayer config get <key>        # Get a setting (e.g., packages.library_url)
xearthlayer config set <key> <val>  # Set a setting with validation
xearthlayer config gpu              # Choose X-Plane's GPU and XEarthLayer's (the wizard's GPU step)
xearthlayer config upgrade          # Add missing settings with defaults (backup created)

# Publisher commands: the separate xearthlayer-publish binary (#284)
xearthlayer-publish init [<path>]           # Initialize package repository
xearthlayer-publish scan --source <path> [--type <ortho|overlay>]  # Scan Ortho4XP output
xearthlayer-publish add --source <path> --region <code> --type <ortho|overlay>  # Process tiles/overlays
xearthlayer-publish list                    # List packages
xearthlayer-publish build --region <code>   # Create archives
xearthlayer-publish urls --region <code> --base-url <url>  # Configure URLs
xearthlayer-publish version --region <code> --bump <type>  # Manage versions
xearthlayer-publish release --region <code> --metadata-url <url>  # Release
xearthlayer-publish status                  # Show release status
xearthlayer-publish validate                # Validate repository
xearthlayer-publish coverage [--dark] [--geojson] [-o <file>] [--metadata <path>]  # Generate coverage map
xearthlayer-publish dedupe --region <code> [--priority <mode>] [--tile <lat,lon>] [--dry-run]  # Remove overlapping ZL tiles
xearthlayer-publish gaps --region <code> [--tile <lat,lon>] [--format <fmt>] [-o <file>]  # Analyze coverage gaps
xearthlayer-publish delete --region <code> [--type <ortho|overlay>] [--dry-run] [--yes]  # Remove a package
xearthlayer-publish upgrade --root-as v1 [--dry-run]       # Format 1.x to library generations (root library frozen)
xearthlayer-publish library list|new <gen>|use <gen>|import <gen> --from <dir>  # Library generations (#333)
xearthlayer-publish --library <gen> <command>              # Any command in another generation
```

## Key Files

| File | Purpose |
|------|---------|
| `xearthlayer-cli/src/main.rs` | CLI entry point |
| `xearthlayer-publish/src/` | Publisher CLI binary (Command Pattern) |
| `xearthlayer-cli/src/commands/config.rs` | Config CLI commands |
| `xearthlayer/src/service/facade.rs` | Main service API, wires up runtime |
| `xearthlayer/src/runtime/orchestrator.rs` | XEarthLayerRuntime - daemon orchestrator |
| `xearthlayer/src/runtime/request.rs` | JobRequest, DdsResponse, RequestOrigin types |
| `xearthlayer/src/runtime/lane.rs` | PrefetchLane trait, LocalPrefetchLane, LaneReceipt |
| `xearthlayer/src/executor/demand.rs` | DemandTracker and DemandGuard (demand jobs in flight, pause state) |
| `xearthlayer/src/executor/lane_sizing.rs` | LaneSizing - prefetch lane pools from `prefetch.capacity_share`, blocking-pool cap |
| `xearthlayer/src/tasks/cached_tile_probe.rs` | CachedTileProbeTask - prefetch-lane admission cache re-check |
| `xearthlayer/src/metrics/latency.rs` | LatencyWindow - per-sample FUSE latency median, p95, max; LatencyHistogram - fixed-memory, mergeable |
| `xearthlayer/src/metrics/recent.rs` | RecentDemandRing and RecentFuseDemand - FUSE demand over the last five samples for the dashboard's latency line (#481) |
| `xearthlayer/src/prefetch/state.rs` | PrefetchState and resolve_state - dashboard state by precedence |
| `xearthlayer/src/executor/daemon.rs` | ExecutorDaemon - background job processor |
| `xearthlayer/src/executor/client.rs` | DdsClient trait and ChannelDdsClient |
| `xearthlayer/src/executor/job.rs` | Job trait and JobId, JobResult types |
| `xearthlayer/src/executor/dispatch.rs` | `next_dispatch` (the next task with its permit, counted as dispatched), `Dispatched::run`, `run_task` |
| `xearthlayer/src/executor/harness_tests.rs` | The step harness: the executor's rules tested a turn at a time on a test clock, nothing running alongside; its tail is `end_turn`, the one statement of the run loop's tail order, which `run` calls too |
| `xearthlayer/src/executor/task.rs` | Task trait and TaskContext, TaskOutput |
| `xearthlayer/src/jobs/dds_generate.rs` | DdsGenerateJob - tile generation job |
| `xearthlayer/src/jobs/factory.rs` | DdsJobFactory trait for job creation |
| `xearthlayer/src/dds/chunk_row.rs` | The chunk-row build: `ChunkRowSource`, `assemble_canvas`, `ChunkRowBuild` (owner), `ChunkRowHelper` (#449, #450); `CanvasAssembly`, the GPU route's canvas (#475) |
| `xearthlayer/src/tasks/tile_chunks.rs` | `TileChunks`: the build task's chunks as chunk rows, rejects row-major |
| `xearthlayer/src/tasks/chunk_image.rs` | What a usable chunk is: `check_header` (download path), `decode` (the reference) and `decode_into` (assembly: zune-jpeg fast path for YCbCr and grayscale JPEGs, `decode` otherwise), 256×256, JPEG or PNG |
| `xearthlayer/src/tasks/` | Task implementations (CachedTileProbe, DownloadChunks, BuildAndCacheDds, CacheGcBatch) |
| `xearthlayer/src/provider/factory.rs` | Provider factories (sync + async) |
| `xearthlayer/src/dds/layout.rs` | DDS file geometry: every size in a DDS file (#391) |
| `xearthlayer/src/dds/encoder.rs` | DdsEncoder: the CPU compressor, the compute units and lane (`with_scheduler`, #475), `encode`, `chunk_row_build`, `encode_on_gpu`, `expected_size` (#445) |
| `xearthlayer/src/executor/adapters/dds_encoder.rs` | The executor's encode port, `TextureEncoderAsync`, implemented on DdsEncoder (#446) |
| `xearthlayer/src/service/builder.rs` | `create_encoder`: `EncoderComponents`, `EncoderBackend` and `GpuWorker` (#447, #475) |
| `xearthlayer/src/dds/compute/` | Compute scheduling: Scheduler and what it holds of each GPU (`ScheduledGpu`), routing, running estimates, unit load and reservations, the prefetch assembly bound, snapshot (#475); names no channel type, and holds no registry |
| `xearthlayer/src/dds/units.rs` | `ComputeUnits`, the registry of the session's units: the GPU units, the scheduler made over them, the pane names, a ticket's channel, the snapshot (#475) |
| `xearthlayer/src/dds/lane.rs` | `GpuLane`, the tile's executor lane, below compute and the GPU unit's modules (#421) |
| `xearthlayer/src/dds/gpu_channel.rs` | The GPU channel and `send_tile`, `TileEnd`, `GpuUnit` and `start_gpu_unit`, the worker loop, `WgpuTileProcessor`, the start trial (#419 to #425, #475) |
| `xearthlayer/src/dds/calibration.rs` | The compute library: synthetic tile, start trial figures (#477) |
| `xearthlayer/src/dds/gpu_upload.rs` | Upload slots: level 0 written by the caller, prefetch written ahead and lent to demand (#486) |
| `xearthlayer-cli/src/ui/widgets/compute.rs` | The dashboard's Processors pane (#475) |
| `xearthlayer/src/prefetch/governor/` | Prefetch governors: the interface, `FrameRateGovernor`, the driver (#475) |
| `xearthlayer/src/executor/admission_rate.rs` | Token bucket and `AdmissionControl`: the prefetch lane's admission rate (#475) |
| `xearthlayer-cli/src/commands/config_gpu.rs` | `xearthlayer config gpu` (#487) |
| `xearthlayer-cli/src/commands/gpu_choice.rs` | The GPU question the wizard and `config gpu` share (#487) |
| `xearthlayer-cli/src/preflight/governor.rs` | The `prefetch-governor` check (#475) |
| `xearthlayer/src/fuse/placeholder.rs` | Magenta placeholder (one BC1 block repeated) and the DDS read gate |
| `xearthlayer/src/fuse/fuse3/` | Fuse3 async multi-threaded filesystem |
| `xearthlayer/src/fuse/fuse3/shared.rs` | Shared FUSE traits (FileAttrBuilder, DdsRequestor) |
| `xearthlayer/src/fuse/fuse3/ortho_union_fs.rs` | Consolidated ortho FUSE mount |
| `xearthlayer/src/paths/` | Path resolution: BaseDirectories, platform layouts, role accessors |
| `xearthlayer-cli/src/preflight/migrate.rs` | Layout migration check |
| `xearthlayer-cli/src/preflight/proposal.rs` | Migration decision table and guidance (pure) |
| `xearthlayer/src/preflight/` | Preflight framework: trait, Runner, BootstrapContext |
| `xearthlayer/src/xworld_pro/` | SimHeaven X-World Pro detection, continent coverage, order rule, setup findings |
| `xearthlayer-cli/src/preflight/xworld.rs` | The three `xworld-pro-*` checks and `ConfirmOrder` |
| `xearthlayer-cli/src/preflight/` | The concrete startup checks and the registry |
| `xearthlayer/src/geo_index/` | GeoIndex geospatial reference database |
| `xearthlayer/src/ortho_union/` | Ortho union index module |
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
| `xearthlayer/src/night/roads/service/` | RoadService - per-tile builds from overlays only, permits, tile and disk caches, waits, DSF identities (`real.rs`: ignored real-install measurements) |
| `xearthlayer/src/night/roads/dsf/` | Forward-only DSF reader (raw or 7z) for road networks, with absolute caps |
| `xearthlayer/src/ortho_union/index.rs` | OrthoUnionIndex implementation |
| `xearthlayer/src/ortho_union/builder.rs` | OrthoUnionIndexBuilder (with progress + caching) |
| `xearthlayer/src/update/mod.rs` | Version update checking (VersionManifest, UpdateInfo) |
| `xearthlayer/src/update/checker.rs` | UpdateChecker trait and RemoteUpdateChecker |
| `xearthlayer/src/config/file.rs` | Configuration loading |
| `xearthlayer/src/config/keys.rs` | ConfigKey enum with validation (Specification Pattern) |
| `xearthlayer/src/manager/queue/` | InstallQueue, DiskLedger, Stages, lock and sweep |
| `xearthlayer-cli/src/ui/packages/` | Package manager TUI: `app.rs` (pure `AppState::update`), `effects.rs` (effects, worker, `ChannelObserver`), `runner.rs` (loop, signals), `view.rs` and `widgets/` |
| `xearthlayer-cli/src/commands/packages/actions.rs` | The `actions` module shared by the package commands and the TUI (install planning, `run` refusals, overlay rebuild) |
| `xearthlayer-cli/src/logging_init.rs` | `LogTarget`: which log a command writes (`run` the flight log, `packages` its own, the rest none) |
| `xearthlayer-cli/src/signals.rs` | SIGINT/SIGTERM/SIGHUP for the package queue and for `run`'s shutdown flag |
| `xearthlayer/src/system/process.rs` | `running_instance`, `recorded_pid`: the instance lock reading |
| `xearthlayer-package/src/` | Scenery package format: metadata, library index, naming, spec version gate (shared by runtime and publisher) |
| `xearthlayer-publisher/src/` | Package publisher library |
| `xearthlayer-publisher/src/dedupe/` | Zoom level overlap detection and gap analysis |
| `xearthlayer/src/prefetch/strategy.rs` | Prefetcher trait (strategy pattern) |
| `xearthlayer/src/prefetch/adaptive/coordinator/core.rs` | AdaptivePrefetchCoordinator (sliding box prefetch) |
| `xearthlayer/src/prefetch/adaptive/prefetch_box.rs` | PrefetchBox (heading-biased sliding prefetch region) |
| `xearthlayer/src/prefetch/adaptive/scenery_window.rs` | SceneryWindow (window config and dimensions) |
| `xearthlayer/src/prefetch/adaptive/boundary_strategy.rs` | BoundaryStrategy (region lifecycle management) |
| `xearthlayer/src/prefetch/adaptive/ground_strategy.rs` | GroundStrategy (ring-based for ground ops) |
| `xearthlayer/src/aircraft_position/web_api/adapter.rs` | WebApiAdapter - X-Plane Web API position source |
| `xearthlayer/src/aircraft_position/web_api/client.rs` | Web API HTTP/WebSocket client |
| `xearthlayer/src/aircraft_position/web_api/datarefs.rs` | X-Plane dataref definitions |
| `xearthlayer/src/aircraft_position/web_api/sim_state.rs` | SimState - sim state detection (paused, loading, etc.) |
| `xearthlayer/src/aircraft_position/web_api/config.rs` | Web API connection configuration |
| `xearthlayer/src/service/cache_layer.rs` | CacheLayer - cache lifecycle (memory + DDS disk + chunk disk, plus lit disk with night lighting on) |
| `xearthlayer/src/cache/providers/disk.rs` | DiskCacheProvider with internal GC daemon |
| `xearthlayer/src/cache/adapters/` | Bridge adapters for backward compatibility |
| `xearthlayer/src/cache/integrity/` | Canonical cache integrity model (`length_ceiling`, `write_atomic`, `discard`, `CacheEntryValidator`) |

## Configuration

Default config location: `~/.config/xearthlayer/config.ini` (Linux) or `~/Library/Application Support/XEarthLayer/config.ini` (macOS). Resolve it with `xearthlayer config path`, never by construction.

Key sections:
- `[general]` - General settings (update_check)
- `[provider]` - Imagery source (bing/google)
- `[cache]` - Memory/disk sizes, directory, DDS disk ratio
- `[generation]` - Timeout only. `generation.threads` was never read and is in `DEPRECATED_KEYS` (#442): tile concurrency comes from `ResourcePoolConfig`
- `[texture]` - Compressor backend (software/ispc/gpu/auto, any other value refused on read). No format key: BC1 only, `texture.format` retired and in `DEPRECATED_KEYS` (#395)
- `[gpu]` - `xplane_device` (the GPU X-Plane renders with, empty: assumed) and `devices` (`auto`, every GPU but X-Plane's, or a comma-separated list, checked on read); `pci:` addresses; an `xplane_device` that matches several GPUs means all of them; neither written nor read on macOS (`ConfigKey::applies_on`, `parse_ini`'s and `to_config_string`'s `apple`; `config get` and `config set` refuse them there); `texture.gpu_device` moved here through `MOVED_KEYS` (#487), an old value holding a comma dropped (`MovedKey::into_list`), `gpu.devices` keeping `auto`
- `[prefetch]` - Boundary-driven prefetch, mode, web_api_port (default 8086), transition ramp
- `[prewarm]` - No settings since #508: `prefetch/prewarm/grid.rs` `prewarm_area` takes X-Plane's window (`XPLANE_WINDOW_DEG`, 3° lat by 3/cos(lat)° lon) centred on the airport's position, grows it by `PREWARM_BUFFER_DEG` (0.5°) on every side and prepares every 1° DSF tile it touches (5 by 6 at KSFO). `prewarm.grid_rows`/`grid_cols` are in `DEPRECATED_KEYS`
- `[executor]` - Per-chunk download behaviour only: `request_timeout_secs` and `max_retries`, which reach the executor through `ServiceConfig::chunk_download_config()`. Concurrency is NOT configurable: pool capacities, task dispatch limits and channel capacities are derived from logical core count by `ResourcePoolConfig::default()`. `max_concurrent_jobs` and `retry_base_delay_ms` were removed in #249; the backoff base is a literal in `tasks/download_chunks.rs`
- `[fuse]` - FUSE kernel limits (max_background, congestion_threshold). No macOS backend setting: macOS mounts through macFUSE's FSKit backend only (`fuse.macos_backend` is in `DEPRECATED_KEYS`)
- `[night]` - Night lighting (enabled, default true)
- `[tui]` - Dashboard display (symbols: auto/emoji/plain; `auto` detection in `xearthlayer-cli/src/ui/symbols.rs`)
- `[network]` - `connections` = max/high/medium/low, default high (#367, #353): scales every network connection limit, imagery and packages; asked by `xearthlayer setup` (step 4, which says first that a network dropping out means this setting, and warns on max)
- `[packages]` - Package manager settings (concurrent_downloads: parallel part downloads 1-10). `library_url` defaults to library generation v2, `DEFAULT_LIBRARY_URL` (#334); the pre-0.5 root URL (`LEGACY_LIBRARY_URL`) and the alpha staging URL are retired values (`DEPRECATED_VALUES`) the parser reads as v2, and the layout migration keeps the legacy copy of the config on the old URL for a 0.4.x rollback

See `docs/configuration.md` for full reference.

**IMPORTANT - Deprecating Config Settings**: When removing a configuration key from `ConfigKey` enum in `config/keys.rs`, you MUST add it to `DEPRECATED_KEYS` in `config/upgrade.rs`. This ensures `xearthlayer config upgrade` properly detects and removes the obsolete setting from user config files. If one of the removed key's values still changes behaviour, also add a `FoldedValue` to `FOLDED_VALUES` so that value moves to the current key instead of vanishing with the line (#340). If the removed key's whole value moves to another key, add a `MovedKey` to `MOVED_KEYS` (#487): the parser reads it into the new key unless that is set, and `config upgrade` writes and reports the move; a `MovedKey` may rename old values on the way (`renamed`: `integrated` arrives as `auto`), and `into_list` drops an old single value holding a comma when the new key is a comma-separated list.

**Ranged settings are checked on read**: every `ConfigKey` whose specification is an `IntegerRangeSpec` or `FloatRangeSpec` (`ConfigKey::is_range_checked`) is held to that range when `config.ini` is parsed (`parser.rs` `check_ranges`), not only by `config set`. Before narrowing a range or adding one, check the setting's former defaults: a former default outside the new range must become a `DeprecatedValue` read as the current default (as `prefetch.box_extent = 6.5` is), or every configuration file written with it stops loading. CLI commands load the file with `commands::common::load_config`, which reports a file it cannot parse rather than substituting the defaults.

## Development

### Running Tests

```bash
make test           # Run all tests
make system-tests   # Unit and system tests (spawns, sockets, waits); not run by CI
make integration-tests  # Every plain #[ignore], library source and tests/: built binary, GPU hardware, real providers
make test-scripts   # Release script tests (scripts/macos/tests, part of make verify)
make verify         # Format + lint + test
cargo test          # Direct cargo test
```

**Every default test is a unit condition**: given state, call, assert the outcome. No sleeps, no waits (a timeout, guard, poll loop, `recv_timeout`, yield loop) and no verdict that depends on how much real time passed. Time is an input: a clock the test sets or moves (`with_clock`, a fake clock, an `Instant` passed to an `_at` function, `start_paused` with `tokio::time::advance` on a future the test polls itself); production reads the real clock at the same point, once per decision. A decision buried in a loop, daemon or worker is extracted into a function of its inputs and tested there; the executor is tested a step at a time (`executor/harness_tests.rs`, see `docs/dev/job-executor-design.md` "The step harness"). A result that should already be there is read with `try_recv` or `now_or_never`, so a regression fails rather than hangs. Tests depend on nothing outside them: no path outside a temp dir, network, environment variable, process-global state, test order or machine speed.

**System tests** (a spawned task or thread, a daemon, executor or worker loop, a socket, or a sleep or wait) carry `#[cfg_attr(not(feature = "system-tests"), ignore = "system test: make system-tests")]` after the test attribute, run only under `make system-tests` (the `system-tests` feature of `xearthlayer` and `xearthlayer-cli`) and never in CI, and every decision one checks also has a default-suite unit test. A test that awaits one operation it started (`spawn_blocking(..).await`, `tokio::fs`, one `Command::output`) is still a unit condition. GPU hardware tests and `tests/http2_real.rs` keep a plain `#[ignore]`; `make integration-tests` runs every plain `#[ignore]` (`--workspace --tests` with the feature on and `--ignored`: library source and `tests/` alike, no system test). See `docs/dev/design-principles.md` "Testing Strategy".

On macOS, `make verify-macos` additionally runs the live macFUSE smoke tests that CI
cannot execute (hosted runners cannot approve macFUSE's FSKit extension). It runs them one
at a time, so a failure or a hang is attributable to one mount.

### Building

```bash
make build          # Debug build
make release        # Release build (does not run verify: run make verify first)
```

### Before Pushing

**IMPORTANT**: Always run `make pre-commit` before pushing changes:

```bash
make pre-commit     # Format + lint + test (REQUIRED before push)
```

**Before tagging a release**, also run `make glibc-floor`: it builds the Linux
release in `release.yml`'s `ubuntu:22.04` container and applies its glibc floor
check (2.34), which no PR check runs. `clippy.toml` disallows `f64::hypot` and
`f32::hypot`, which link `hypot@GLIBC_2.35` there (0.5.1-beta.1's first tag).

This ensures:
- Code is formatted with `cargo fmt`
- Clippy linting passes with no warnings
- All tests pass

CI will fail if pre-commit checks were not run.

**Exception**: For documentation-only changes (`.md`, `.txt`, or other static files that don't affect compilation), `make pre-commit` is not required.

**Platform CI**: PRs run `Verify` (Linux, `ubuntu-latest`) and `Verify (macOS)`
(Apple Silicon, `macos-15`), on the house runners while `HOMELAB_RUNNERS` is `on` (`docs/dev/cicd.md` "Where Jobs Run"). Both are blocking. Do not convert the `verify` job to a
matrix — `main`'s branch protection requires the exact status context `Verify`, and
matrix jobs are renamed.

### License

XEarthLayer is **GPL-3.0-or-later** (#376; releases up to 0.5.1-beta.2 were MIT). Every
dependency must be under a GPLv3-compatible license: `deny.toml` lists the allowed ones,
`make licenses` and the CI `Licenses` job check them. Extend the list only after checking
the FSF's compatibility list. `--version` on both binaries prints the GPL notice
(`LONG_VERSION` in each `main.rs`). The copyright years appear there, in the README and in
the two `[package.metadata.deb]` `copyright` fields: bump them together.

### Key Crates Used

- `fuse3` - Async FUSE filesystem (multi-threaded)
- `reqwest` - HTTP client with connection pooling; built with `http2` and `gzip` (imagery decodes gzip, packages turn it off); imagery through `MultiplexedClient`, package parts on one shared client
- `image` - JPEG and PNG decoding (built with those two decoders only, `default-features = false`, #443: a chunk body reaches whichever decoder its first bytes name, so every format built in is reachable from the network) and image manipulation. Declared by `xearthlayer` alone; a second declaration with default features would turn every format back on through feature unification
- `zune-jpeg` + `zune-core` - The JPEG decoder `image` itself uses, called directly for chunk assembly (#390). Pinned to the versions `image` resolves, so `Cargo.lock` holds one copy; bump them with `image`
- `clap` - CLI argument parsing
- `ini` - Configuration file parsing
- `tracing` - Structured logging
- `tracing-chrome` - Chrome Trace profiling (optional, `profiling` feature)
- `tokio` - Async runtime
- `rlimit` - File descriptor limit management (raises soft limit at startup)
- `wgpu` - GPU compute shaders for DDS encoding
- `intel_tex_2` - ISPC BC1/BC3 encoder with prebuilt kernels. Pinned to `samsoir/intel-tex-rs-2` `macos-platform-load-command` (0.5.0 with the Darwin kernel objects re-linked to carry `LC_BUILD_VERSION`, else Xcode's linker warns `no platform load command found` on every macOS build); revert to crates.io once upstream regenerates the kernels with ISPC >= 1.26
- `block_compression` - BCn GPU compression via WGSL; the worker's default BC1 kernel (`Bc1Kernel::BlockCompression`, #484)
- `indicatif` - Progress bar rendering for package downloads
- `crossterm` + `ratatui` - The dashboard and the package manager. crossterm is built with `use-dev-tty`: its default event source never returns once the terminal is hung up (#314)
- `sevenz-rust2` - Pure-Rust 7z: the publisher writes DSF compression with it (`compress` feature, `xearthlayer-publisher` only); the runtime also depends on it, decode only (default features off), to stream 7z DSFs (overlays in full, base meshes to their HEAD) for road lights
- `tar` + `flate2` - In-process `tar.gz` handling (#274): the client extracts packages and the publisher builds them, no `tar` or `split` binary on either side. Declared once in `[workspace.dependencies]`. flate2 runs on the `zlib-rs` backend, which picks AVX2/SSE/NEON at run time: never use `target-cpu` flags, the packaged binary must run on every CPU

## Performance Notes

- **Parallel generation**: sized from the logical core count by `ResourcePoolConfig`, not configurable (#249, #442)
- **Request coalescing**: Prevents duplicate work for same tile
- **Timeout handling**: Returns magenta placeholder after 10s
- **Cache hits**: <10ms response time
- **Cold downloads**: ~1-2s per tile with good network

## Platform Support

- **Linux**: ✅ Fully working (native FUSE)
- **macOS**: ✅ Working (requires [macFUSE](https://macfuse.io); Apple Silicon tested; fuse3 pinned to `samsoir/fuse3` `master`: upstream master at 0.10.0, which already has the configurable `max_background`/`congestion_threshold`, plus macOS-only changes (the reply-resilience patch, upstream PR [Sherlock-Holo/fuse3#137](https://github.com/Sherlock-Holo/fuse3/pull/137); comma-joined mount options; reply-drop log demotion; the MFMount channel transport; `Channel::receive` retrying `EINTR`, samsoir/fuse3#4, without which a Ctrl+C landing on the receive thread ended the session with the volume still mounted; a MFMount load refused by library validation names the entitlement rather than the macFUSE version, samsoir/fuse3#5). The fork is synced by merging upstream, never by rebasing: released `Cargo.lock` files pin its commits (tag `xel-0.5.0` marks the one v0.5.0 pins); install/approval guide in `docs/macos.md`). Mounts through macFUSE's FSKit backend only (macOS 15.4+, macFUSE 5.3.3+ with "macFUSE (local)" turned on under File System Extensions, #210): fuse3's `MFMount` channel transport, `MacFuseBackend::FsKit` set unconditionally in `ortho_union_fs.rs` `mount_options` (fuse3's own default is macFUSE's other transport, which XEarthLayer never uses). There is no backend setting and no fallback. fskitd only mounts on a folder the user owns, which external drives defeat (#369, `system/mount_folder.rs`): the `mount-volume-ownership` preflight refuses a Custom Scenery drive with `MNT_IGNORE_OWNERSHIP` (every file uid 99) and names `diskutil enableOwnership`, and `prepare_mount_folder` recreates an empty mount folder before each macOS mount, because a folder made while ownership was off keeps uid 99 on disk after it is turned on (`stat` shows the user, fskitd does not). macFUSE reports both as `os error 35`; the cause is only in fskitd's log.
- **Windows**: ⏳ Planned (requires Dokan/WinFSP)

## References

- Original inspiration: [AutoOrtho](https://github.com/kubilus1/autoortho)
- Configuration reference: `docs/configuration.md`
- Developer documentation: `docs/dev/`
- **Job Executor Framework**: `docs/dev/job-executor-design.md` (daemon architecture, job/task traits)
- **Fuse3 implementation**: `xearthlayer/src/fuse/fuse3/mod.rs` (async multi-threaded FUSE)
- **GPU Encoding**: `docs/dev/gpu-encoding-design.md` (wgpu compute shaders, channel worker, memory optimization)
- **Prefetch V4 (proposed)**: `docs/dev/prefetch-v4-streaming-design.md` (speclet: a streaming, proximity-ranked prefetch feeder that succeeds the adaptive coordinator's cycles; companion to GPU JPEG decode; #475)
- **GPU JPEG decode (proposed)**: `docs/dev/gpu-jpeg-decode-design.md` (speclet: chunk decode on the GPU, three passes, supported profile and CPU fallback, spike findings; companion to Prefetch V4; #475)
- Package publisher design: `docs/dev/package-publisher-design.md`
- **World rebuild runbook**: `docs/dev/world-rebuild-runbook.md` (the campaign to rebuild every regional package: naming, staging channel, promotion, retirement)
- Zoom level overlap management: `docs/dev/zoom-level-overlap-design.md` (dedupe, gap analysis)
- **Consolidated FUSE mounting**: `docs/dev/consolidated-mounting-design.md` (single ortho mount, patches + packages)
- **Directory layout**: `docs/directory-layout.md` (where files live, upgrading from pre-0.5.0, cleaning up `~/.xearthlayer`)
- **Preflight checks**: `docs/dev/preflight-design.md` (startup prerequisite registry, bootstrap context, operating principles, how to add a check)
- **GeoIndex design**: `docs/dev/geo-index-design.md` (geospatial reference database, patch region ownership)
- **Memory telemetry**: `docs/dev/memory-telemetry.md` (periodic memory sampling, trace interpretation, confounders)
- **Cache integrity model**: `docs/dev/cache-integrity-design.md` (bounded reads, atomic durable writes, discard-on-reject, shared by every on-disk cache)
- **Night lighting**: `docs/dev/night-lighting-design.md` (phases 1, 2a and 2b implemented (packaging, black serving, real lit sizes, generated lit textures), plus the lit disk cache, LED lighting and road lights: lit textures served through FUSE, generated from OXO `.oxn` recipes and the user's Laminar lit art, with a glow along the roads of the DSFs X-Plane loads; a separate lit path beside the ortho executor)
- **CI/CD pipeline**: `docs/dev/cicd.md` (branch model, release job graph, platform tiers, version propagation)
- **Homebrew tap**: `docs/dev/cicd.md` "Homebrew Tap" (four casks, `xearthlayer`, `xearthlayer@prerelease`, `xearthlayer-publish` and `xearthlayer-publish@prerelease`, rendered from `pkg/homebrew/*.rb.tmpl` by `scripts/homebrew/render-cask.sh` in the publish job and pushed to `HOMEBREW_TAP_REPO`; never edited by hand; casks because a formula cannot depend on the `macfuse` cask)
- **macOS signing**: `docs/dev/macos-signing-runbook.md` (Developer ID Application certificate for the binaries and Developer ID Installer certificate for the `.pkg` installers, notarization via App Store Connect API key, the seven `APPLE_*` release secrets, `scripts/macos/sign-and-notarize.sh` and `scripts/macos/build-pkg.sh` shared by `release.yml` and `make sign-macos` / `make pkg-macos`, helpers in `scripts/macos/lib.sh` with tests under `scripts/macos/tests` run by `make test-scripts`; `xearthlayer` signed with `pkg/macos/xearthlayer.entitlements` (`com.apple.security.cs.disable-library-validation` only), because fuse3 `dlopen`s macFUSE's `MFMount.framework` at mount time and library validation refuses a framework from another team, so a signed build without it cannot mount; `xearthlayer-publish` has no entitlements; `entitlements_for` in `scripts/macos/lib.sh` picks them, see the runbook; `MACOS_KEYCHAIN` names the keychain to both scripts, set by `release.yml`, because the house Macs' job processes ignore the user keychain search list)
- **Publisher separation**: `docs/dev/publisher-separation-design.md` (#284: `xearthlayer-package` is the format contract both sides depend on, `xearthlayer-publisher` holds the publishing domain, and `xearthlayer-publish` is its binary; the runtime links none of the publisher's dependencies)
- memorize review allow(dead_code) macros at major checkpoints. Refactor aggresively to remove them when appropriate.
- memorize ensure to update the projects documentation to reflect the current state of the project before committing changes