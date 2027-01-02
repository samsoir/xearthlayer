# XEarthLayer Configuration

XEarthLayer uses an INI configuration file located at `~/.config/xearthlayer/config.ini` on Linux, honouring `$XDG_CONFIG_HOME`, and `~/Library/Application Support/XEarthLayer/config.ini` on macOS. Run `xearthlayer config path` to see yours.

Every path setting below defaults to a platform-appropriate location. See [directory-layout.md](directory-layout.md) for the full layout, for what happens when upgrading from a version before 0.5.0, and for how to clean up the old `~/.xearthlayer` directory.

## Setup Wizard (Recommended)

The easiest way to configure XEarthLayer is with the interactive setup wizard:

```bash
xearthlayer setup
```

The wizard auto-detects your X-Plane installation, system hardware (CPU, memory, storage type), free disk space, and GPU adapters, then recommends optimal settings. The wizard runs seven steps:

1. **X-Plane Custom Scenery**: auto-detected from your X-Plane install, with fallback to manual entry.
2. **Package Location**: where regional scenery packages live on disk.
3. **Imagery Provider**: which satellite imagery to stream. Options that need no account are offered first, and the currently configured provider is preselected so re-running setup does not move a working installation. A key or token is requested only for Google Maps and Mapbox, entered without echoing to the terminal, and pressing Enter keeps a credential that is already configured.
4. **Network Connections**: how many connections XEarthLayer opens at once (`network.connections`). High, the default, is optimized for capable home routers (TP-Link, Netgear, Asus, Eero, Google, Wyze and the like); Max needs prosumer or enterprise hardware (Ubiquiti, Cisco, Juniper, QNAP and the like) and the wizard warns when it is chosen; Low is for older or low spec home routers with limited bandwidth. The configured level is preselected.
5. **Cache Configuration**: cache directory, disk cache size (defaults to 25% of free space, floored to 10 GB), DDS-to-chunk disk ratio, and memory cache size (defaults to RAM divided by 12, rounded to the nearest whole GB, clamped between 500 MB and a quarter of RAM).
6. **DDS Encoding**: with **two or more GPUs**, asks which GPU renders X-Plane (saved as `gpu.xplane_device`) and offers the others to XEarthLayer; choosing any sets `texture.compressor = auto`, and choosing none keeps ISPC (CPU). Single-GPU systems skip the question and stay on ISPC, and so does a Mac. `xearthlayer config gpu` asks the same question at any time. See [[gpu]](#gpu).
7. **Third-party Scenery**: when SimHeaven X-World Pro is detected, whether to give it priority over XEarthLayer's overlays (`packages.xworld_pro`, see [X-World Pro](x-world-pro.md)).

GPU enumeration can take 10 to 30 seconds on multi-adapter systems while drivers are probed. It runs before the wizard's first screen, with a spinner.

## Manual Configuration

For users who prefer manual configuration, this file is created with `xearthlayer init` and can be edited directly.

A comment must be on a line of its own, starting with `;` or `#`. XEarthLayer reads everything after `=` as the value, so `timeout = 10 ; seconds` is refused.

## Configuration File Location

| File | Linux | macOS |
|------|-------|-------|
| **Config file** | `~/.config/xearthlayer/config.ini` | `~/Library/Application Support/XEarthLayer/config.ini` |
| **Log file** (default) | `~/.local/state/xearthlayer/xearthlayer.log` | `~/Library/Logs/XEarthLayer/xearthlayer.log` |
| **Cache directory** (default) | `~/.cache/xearthlayer/` | `~/Library/Caches/XEarthLayer/` |

`xearthlayer config path` prints the config file's path on your system.

For best results, set the cache directory to a fast NVMe or SSD that you can fill with data and is not the primary volume for your system.

## Sections

### [general]

General application settings.

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `update_check` | boolean | `true` | Check for new versions on startup. Performs a single HTTP request once per day (cached locally). No telemetry is sent. The check runs in the background and never delays startup. |

The check reads `version.json` from the project's GitHub repository. When a newer release is out, the dashboard shows a one-line footer, `Update available: v0.5.2 → v0.5.3`, with the project's homepage. Without a terminal, `run` prints the same line to standard error and the log.

### [provider]

Controls which satellite imagery provider to use.

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `type` | string | `bing` | Imagery provider (see below for options). `xearthlayer setup` asks for this. |
| `google_api_key` | string | (empty) | Google Maps API key. Required only when `type = google`. |
| `mapbox_access_token` | string | (empty) | MapBox access token. Required only when `type = mapbox`. |

**Available Providers:**

| Provider | API Key | Cost | Coverage | Max Zoom | Notes |
|----------|---------|------|----------|----------|-------|
| `bing` | Not required | Free | Global | 19 | Same source as MSFS 2020/4 |
| `go2` | Not required | Free | Global | 22 | Recommended for most users, Google Maps via public tile servers |
| `google` | Required | Paid | Global | 22 | Official Google Maps API with usage limits |
| `apple` | Not required | Free | Global | 20 | Recommended for high fidelity flying (VFR), high quality imagery, tokens auto-acquired |
| `arcgis` | Not required | Free | Global | 19 | ESRI World Imagery service |
| `mapbox` | Required | Freemium | Global | 22 | MapBox Satellite, requires access token |
| `usgs` | Not required | Free | US only | 16 | USGS orthoimagery, excellent quality for US |

**Examples:**

Bing Maps (recommended):
```ini
[provider]
type = bing
```

Google GO2 (free, no API key):
```ini
[provider]
type = go2
```

Google Maps official API (paid):
```ini
[provider]
type = google
google_api_key = AIzaSy...your-key-here
```

Apple Maps (auto-acquires tokens):
```ini
[provider]
type = apple
```

ArcGIS World Imagery:
```ini
[provider]
type = arcgis
```

MapBox Satellite (requires token):
```ini
[provider]
type = mapbox
mapbox_access_token = pk.eyJ1...your-token-here
```

USGS (US coverage only):
```ini
[provider]
type = usgs
```

**Provider Notes:**

- **Bing Maps** - Recommended for general use due to reliability and global coverage.
- **GO2** - Recommended for most users, the same Google tile servers.
- **Google official API** - Strict rate limits (15,000 requests/day). With 256 chunks per tile, allows ~58 tiles/day.
- **Apple Maps** - Automatically acquires access tokens via DuckDuckGo's MapKit integration. Tokens are renewed before they expire and again on an authentication error.
- **ArcGIS** - ESRI's World Imagery service, good global coverage with no authentication required.
- **MapBox** - Requires a free account at mapbox.com. Free tier includes 200,000 tile requests/month.
- **USGS** - Excellent quality orthoimagery for the United States only. Will fail for non-US locations.

### [cache]

Controls tile caching behavior.

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `directory` | path | `~/.cache/xearthlayer` | Directory for storing cached tiles. Supports `~` expansion. |
| `memory_size` | size | `512MB` | Maximum RAM for in-memory cache. Supports KB, MB, GB suffixes, decimal values (e.g. `2.6GB`), and a bare `B` suffix. Memory cache is a staging buffer; DDS disk cache is the retention layer. With night lighting on, 15% of it (at least 256 MiB, added on top below about 1.7 GiB) goes to night lighting. |
| `disk_size` | size | `20GB` | Maximum disk space for persistent cache (shared between DDS tiles and raw chunks). With `night.enabled`, 5% goes to the night lighting texture cache first and the rest is split as below. Supports KB, MB, GB suffixes, decimal values (e.g. `2.6GB`), and a bare `B` suffix. |
| `dds_disk_ratio` | float | `0.6` | Fraction of `disk_size` allocated to DDS tile cache (0.0-1.0). Remainder goes to raw chunk cache. With `night.enabled` it splits the 95% left after the night lighting share. A value outside 0.0 to 1.0 is refused when the file is read. |

**Example:**
```ini
[cache]
; Use custom cache location on NVMe drive
directory = /mnt/nvme/xearthlayer-cache
memory_size = 8GB
disk_size = 50GB
```

**Cache Structure:**
```
<directory>/
├── Bing Maps/            one directory per imagery provider
│   ├── dds/+37-123/...   encoded tiles, by 1x1 degree region
│   └── chunks/+37-123/...  downloaded imagery chunks
├── Google GO2/
│   └── ...
└── night/                night lighting textures (with night.enabled)
```

Each provider keeps its own tiles and chunks, so switching provider never mixes imagery. Before 0.5.1 the chunks of every provider were shared, in region directories directly in the cache directory; XEarthLayer deletes those once at startup. `xearthlayer cache clear` removes these directories and nothing else in the cache directory; see [Running the Service](running-service.md#managing-cache).

### [texture]

Controls the DDS compression backend. XEarthLayer encodes BC1 (DXT1) textures, about 11 MB per 4096x4096 tile with its full mipmap chain. There is no format setting: BC3 was retired, and `texture.format` is no longer read (#395).

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `compressor` | string | `ispc` | `software`, `ispc` (SIMD, CPU), `gpu` (every tile to a GPU) or `auto` (each tile to the CPU or a GPU, whichever is expected to finish it first). Any other value stops XEarthLayer with a message when the file is read |

**Example:**
```ini
[texture]
compressor = auto
```

**Compressor Backends:**
- **software**: Pure-Rust block compression. Slowest, no external dependencies.
- **ispc** (default): Intel ISPC SIMD compression via `intel_tex_2`. 5-10x faster than software. Prebuilt ISPC kernels are included, so there are no special build requirements.
- **gpu**: wgpu compute shader compression, built in. Every tile goes to a GPU and waits for it; the CPU takes a tile only after a GPU failure, or when a tile X-Plane is waiting for has waited more than two seconds. It suits comparing encoders more than flying.
- **auto**: each tile X-Plane is waiting for goes to the CPU or to one of XEarthLayer's GPUs, whichever is expected to finish it first; prefetch tiles go to the GPUs, leaving the CPU to X-Plane. XEarthLayer measures each GPU at startup (a second or two, during which the CPU encodes) and from then on as tiles finish, keeps each GPU's faster compression kernel, and moves tiles to the CPU whenever the GPU would make X-Plane wait longer. On macOS `auto` encodes on the CPU.

**Choosing a Compressor:**

| Backend | Speed | CPU Usage | When to Use |
|---------|-------|-----------|-------------|
| `software` | Slowest | High | Fallback when ISPC/GPU unavailable |
| `ispc` | Fast (5-10x) | High | Default: best overall performance for most users |
| `gpu` | Fast | Low | Comparing encoders: every tile waits for a GPU |
| `auto` | Fast | Lower | When a GPU other than X-Plane's is available (e.g., the iGPU while the dGPU runs X-Plane) |

The GPUs are chosen in [[gpu]](#gpu): by default XEarthLayer encodes on every GPU except the one X-Plane renders with. The dashboard's Processors pane shows each unit XEarthLayer encodes on (the CPU and each GPU), with its load and the tiles it encodes per second.

On a machine with one GPU, X-Plane renders on that GPU, so `gpu` encoding competes with the simulator for it. That covers every Apple Silicon Mac (one unified GPU, and no Apple-native BC1 encoder to make the contention worthwhile) and any PC with only an integrated or only a discrete GPU. XEarthLayer honours the setting, but logs a warning at startup and marks the Encoding line on the dashboard's Status pane with an amber `!`. The setup wizard, and `xearthlayer config gpu` at any time, asks which GPU renders X-Plane and offers the others for `auto`; on a machine with one GPU the wizard keeps `ispc`. The ISPC default ships prebuilt kernels for x86-64 and Apple Silicon, so it needs nothing extra on either.

### [gpu]

The GPUs XEarthLayer encodes on with `texture.compressor = gpu` or `auto`, and the one it leaves to X-Plane. Not used on macOS, where X-Plane renders with the Mac's one GPU: XEarthLayer neither writes nor reads this section there, and `xearthlayer config get` and `config set` refuse its keys.

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `xplane_device` | string | empty | The GPU X-Plane renders with: `integrated`, `discrete`, a `pci:` address or a name. A setting that matches several GPUs (a keyword with two GPUs of that kind, a name two GPUs share) means all of them, and XEarthLayer leaves each alone. Empty: the discrete GPU when there is exactly one, else the integrated GPU; with several discrete GPUs and this empty, all of them, so `auto` encodes on none of them and says so in the log; with neither discrete nor integrated GPUs, every GPU |
| `devices` | string | `auto` | `auto` (every GPU except X-Plane's) or a comma-separated list of `integrated`, `discrete`, `pci:` addresses or names |

In a list, `integrated` and `discrete` never select X-Plane's GPU, and an entry that matches several GPUs selects the first that is not X-Plane's. Naming X-Plane's GPU is allowed, to compare, and warned about at startup and on the Status pane. With `texture.compressor = gpu`, a list that selects no other GPU falls back on X-Plane's GPU, with the same warning. Each GPU must be listed once: the same entry twice is refused when the file is read, and two entries naming one GPU stop the startup with a message. XEarthLayer checks these settings when it starts, with its other startup checks and before anything is mounted, and an entry that matches no GPU stops a `gpu` startup with the list of GPUs it found (`auto` logs it and carries on without it). One log line at startup names X-Plane's GPU and the GPUs XEarthLayer encodes on.

**Example:**
```ini
[gpu]
xplane_device = NVIDIA GeForce RTX 5090
devices = auto
```

or, to choose the GPUs:
```ini
[gpu]
xplane_device = NVIDIA GeForce RTX 5090
devices = integrated, RTX 4090
```

**GPU Device Selection** (both keys):
- `integrated`: the integrated GPU (e.g., AMD Radeon on Ryzen). In `devices`, the first integrated GPU that is not X-Plane's.
- `discrete`: the discrete GPU. In `devices`, the first discrete GPU that is not X-Plane's.
- `<name>`: the GPUs whose name is exactly this, ignoring case, else those whose name contains it (e.g., `Radeon`, `RTX 5090`). `RTX 4070` selects an RTX 4070 rather than an RTX 4070 Ti. In `devices`, the first of them that is not X-Plane's.
- `pci:0000:01:00.0`, or `pci:01:00.0` as `lspci` prints it: the GPU at that PCI address, which `xearthlayer diagnostics` lists for each GPU. Two GPUs of one model are told apart this way; the setup wizard and `xearthlayer config gpu` write it for them. A malformed address is refused when the file is read and by `xearthlayer config set`.

Run `xearthlayer diagnostics` to see available GPU adapters. With `gpu` or `auto` it also measures each GPU XEarthLayer would use and one CPU core, and shows the compression kernel each GPU keeps. A GPU two Vulkan drivers both report (amdvlk and RADV) is listed once.

Only Vulkan, Metal and DX12 adapters are listed. The OpenGL backend is not
probed, because initialising it opens an X11 connection that XEarthLayer never
uses and whose failure messages are written straight to the terminal. GPU
encoding needs compute shaders in any case, so a host whose only adapter is
OpenGL has no GPU to encode on: `auto` says so and encodes on the CPU, and
`gpu` stops the startup with "No GPU adapters available". Use `auto` or `ispc`
on such a host.

For the same reason XEarthLayer removes `DISPLAY` and `WAYLAND_DISPLAY` from
its own environment at startup: some Vulkan drivers and layers open the display
when one is named, to ask which GPU drives the desktop, and XEarthLayer chooses
its adapters from these settings instead. Nothing else in the process uses a
display. The shell that launched XEarthLayer is not affected.

**Moved in 0.5.2:** `texture.gpu_device` is now `gpu.devices`. XEarthLayer reads the old setting as the new one, so a 0.5.1 configuration selects the same GPU, and `xearthlayer config upgrade` moves it (on macOS it is dropped). An old value that holds a comma (a GPU name such as llvmpipe's) cannot be one entry of the new list, so it is dropped too, `gpu.devices` keeps `auto`, and `config upgrade` says so; `xearthlayer config gpu` chooses the GPU again. 0.5.1's default, `texture.gpu_device = integrated`, becomes `gpu.devices = auto`, which selects the same GPU on any PC with an integrated GPU (on a PC whose only GPU is discrete, `gpu` refused to start with `integrated` in 0.5.1 and now encodes on the discrete GPU, with a warning); `config upgrade` then suggests `xearthlayer config gpu` to say which GPU X-Plane renders with.

### [generation]

Controls how long X-Plane waits for a tile.

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `timeout` | integer | `10` | Timeout in seconds for generating a single tile. If exceeded, returns a magenta placeholder. |

**Example:**
```ini
[generation]
timeout = 10
```

There is no thread setting: how many tiles are generated at once is derived from the host's logical core count, as described under `[executor]`. `threads` was never read and is no longer a setting (#442); `xearthlayer config upgrade` removes it from `config.ini`, and a file that still sets it loads as before.

**Notes:**
- The timeout prevents X-Plane from hanging if a tile download stalls
- Magenta placeholder tiles indicate timeouts or download failures

### [executor]

Controls the per-chunk download behaviour of the job executor, the engine that downloads, encodes and caches tiles.

**Only download behaviour is configurable here.** Concurrency is not. Resource pool sizes (network, CPU, disk I/O), task dispatch limits and channel capacities are all derived from the host's logical core count by `ResourcePoolConfig::default()`, using multipliers tuned by flight testing and load-bearing for the memory behaviour fixed in [#227](https://github.com/samsoir/xearthlayer/issues/227).

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `request_timeout_secs` | integer | `10` | HTTP request timeout for a single chunk (seconds) |
| `max_retries` | integer | `3` | Attempts per failed chunk. An HTTP 404 (no imagery there) fails on the first attempt and is never retried |

**Example:**
```ini
[executor]
; Per-chunk timeout
request_timeout_secs = 10
; Retry attempts
max_retries = 3
```

**Retry behaviour:**

A failed chunk download is retried with exponential backoff: after attempt `n` fails, the next waits `100ms * 2^n`. With the default `max_retries = 3`:

- Attempt 1: immediate
- Attempt 2: 200ms after attempt 1 fails
- Attempt 3: 400ms after attempt 2 fails

A higher `max_retries` continues the doubling (800ms before attempt 4, and so on).

The base delay is not configurable.

**When to raise the timeout:** a tile is 256 chunks, and a tile with any failed chunk is served to X-Plane but never written to the cache (see [#180](https://github.com/samsoir/xearthlayer/issues/180)), except a chunk the provider answers 404 for, which has no imagery to wait for ([#541](https://github.com/samsoir/xearthlayer/issues/541)). On a slow or lossy connection the same tiles are therefore regenerated on every flight. Raising `request_timeout_secs` lets those chunks complete so the tile can be cached.

**Tiles X-Plane is waiting for** have until `generation.timeout` before X-Plane gets the placeholder. A chunk of such a tile that is still downloading a third of the way to that deadline gets a second request beside the first, and the first usable answer wins ([#491](https://github.com/samsoir/xearthlayer/issues/491)). So a stalled chunk no longer costs the tile its whole budget, and a long `request_timeout_secs` does not hold up X-Plane's tiles: it only caps how long each request may take. The second request takes an HTTP permit like any other, so `network.connections` still bounds the requests in flight.

**Keys removed in [#249](https://github.com/samsoir/xearthlayer/issues/249):** `network_concurrent`, `cpu_concurrent`, `disk_io_concurrent`, `max_concurrent_jobs` and `retry_base_delay_ms`. None of them reached the executor, so no value on disk described anything that ran. `xearthlayer config upgrade` removes them. The first three were pool capacities, which are derived as described above. `max_concurrent_jobs` named no limit at all; it was only the figure the dashboard divided by. `retry_base_delay_ms` had nothing to reach, because the backoff base is a constant in the retry loop.

### [prefetch]

Controls the Adaptive Prefetch System, which pre-loads tiles ahead of the aircraft to reduce FPS drops during flight.

**How it works:**

A prefetch box moves with the aircraft, biased in the direction of travel. Every cycle (about every 2 seconds), the 1°×1° scenery regions inside the box that have not been prefetched yet are expanded to their tiles and queued for generation. The box is larger than X-Plane's own ~3° scenery window, so the scenery X-Plane loads next is already cached when it asks for it.

- **On the ground** (GS < 40kt) the box is square, `box_extent` on each side, centred on the aircraft.
- **During takeoff** nothing is prefetched, then submission ramps up (see Transition Ramp).
- **In cruise** the box grows with ground speed, from 3.5° at 40kt to `box_extent` at 450kt, and shifts forward in the direction of travel by up to `box_max_bias`.

Prefetch yields when XEarthLayer is busy or X-Plane is reading heavily, and pauses while X-Plane is loading scenery, in replay, or when telemetry stops.

**Prefetch never delays X-Plane.** Prefetch runs in its own lane, with its own download, CPU and disk pools, so it does not compete with the tiles X-Plane asks for. While X-Plane is waiting on a tile to be generated, the prefetch lane admits no new work; work already admitted finishes, and queued work resumes when X-Plane's requests are served. The lane is added on top of the capacity FUSE demand gets, scaled by `capacity_share`. It no longer competes with X-Plane's requests, but it does compete with the simulator itself for CPU, so lower `capacity_share` if prefetch costs frame rate.

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `enabled` | bool | `true` | Enable/disable predictive tile prefetching |
| `web_api_port` | integer | `8086` | X-Plane Web API port for telemetry and sim state (1024-65535) |
| `cycle_interval_ms` | integer | `2000` | **Currently has no effect**: cycles run at a fixed 2 second interval |
| `takeoff_climb_ft` | float | `1000` | Altitude climb (ft) above takeoff MSL to release transition hold (200-5000) |
| `takeoff_timeout_secs` | integer | `90` | Maximum seconds before timeout release (30-300) |
| `landing_hysteresis_secs` | integer | `15` | Sustained seconds at GS < 40kt before landing detection (5-60) |
| `ramp_duration_secs` | integer | `30` | Duration of linear ramp to full prefetch rate (10-120) |
| `ramp_start_fraction` | float | `0.25` | Starting prefetch fraction when ramp begins (0.1-0.5) |
| `box_extent` | float | `7.0` | Prefetch box size per axis in degrees (7.0-15.0): the ground box, and the cruise maximum. 7° covers up to 7×7 regions, well beyond X-Plane's ~3° window |
| `box_max_bias` | float | `0.8` | Maximum forward bias fraction (0.5-0.9). 0.5 = symmetric, 0.8 = 80% ahead and 20% behind at cardinal headings |
| `capacity_share` | float | `0.35` | Prefetch capacity as a fraction of the capacity FUSE demand gets (0.05-0.50). Prefetch never delays X-Plane tile requests; lower this if prefetch costs frame rate |
| `window_buffer` | integer | `1` | Regions kept beyond the box on each side before their prefetch state is forgotten (0-3) |
| `stale_region_timeout` | integer | `120` | Seconds before an InProgress region is considered stale (30-600) |

When X-Plane runs below 30 fps for 2 seconds, XEarthLayer limits the rate prefetch tiles start: first to half the highest rate prefetch has kept up over 10 seconds this session, then, every 2 seconds the frame rate stays low, to half the rate prefetch actually ran at (never below a tenth of that highest rate). It raises the limit by a tenth of that highest rate for every 10 seconds X-Plane spends at 30 fps or more, so a short dip delays a raise by no more than its own length, and stops limiting once it is back at that rate. A simulator that stays below 30 fps with prefetch held at a tenth for 30 seconds (VR, heavy scenery) is running at a rate of its own, not one prefetch costs it: XEarthLayer then judges it against nine tenths of the frame rate it ran at there instead of 30 fps, lowering that figure by a quarter at most each time (30, 22.5, 16.9 fps), and goes back to 30 fps once X-Plane holds 30 fps for 10 seconds. Demand tiles are never limited; the prewarm of `run --airport` is limited as prefetch is. It needs the X-Plane Web API (`web_api_port`) for the frame rate and does nothing while X-Plane is paused, in replay or loading scenery. There is no setting: with prefetch on it is always there. The dashboard's Processors pane shows it, and the Prefetch line reads `Throttled (frame rate)` while it limits.

`enabled` is the only switch. `xearthlayer run --no-prefetch` turns prefetch off for one run without changing the file, and so does `xearthlayer run --no-cache`, because without the disk cache prefetched tiles would be dropped before they are needed.

Every setting given a range in these tables is checked when `config.ini` is read, by the same rule as `xearthlayer config set`; a value outside it stops XEarthLayer with a message naming the setting and its range. `box_extent = 6.5`, the default before 7.0, is read as 7.0, and `xearthlayer config upgrade` rewrites it.

`mode` was removed in v0.5.0. Its values `opportunistic` and `aggressive` once chose between two triggers that belonged to earlier designs, and both had come to behave the same; `disabled` did what `enabled = false` does. A file that still has a `mode` line keeps working: `mode = disabled` is read as `enabled = false`, any other value is ignored, and `xearthlayer config upgrade` writes `enabled = false` for `disabled` and removes the line.

`max_tiles_per_cycle`, `default_window_rows` and `window_lon_extent` belonged to earlier designs and are no longer read; `xearthlayer config upgrade` removes them.

**Example:**
```ini
[prefetch]
enabled = true
; web_api_port = 8086

; Transition ramp (takeoff phase management)
; Feet above takeoff MSL to release hold
takeoff_climb_ft = 1000
; Max seconds before timeout release
takeoff_timeout_secs = 90
; Sustained GS < 40kt for landing detection
landing_hysteresis_secs = 15
; Linear ramp duration after hold release
ramp_duration_secs = 30
; Starting prefetch fraction (25%)
ramp_start_fraction = 0.25

; Capacity of the prefetch lane as a fraction of the capacity FUSE demand
; gets, 0.05-0.50
; capacity_share = 0.35

; Prefetch box
; Degrees per axis (ground box, cruise maximum)
; box_extent = 7.0
; Forward bias on the primary axis
; box_max_bias = 0.8
; Regions retained beyond the box
; window_buffer = 1
; Seconds before InProgress region is stale
; stale_region_timeout = 120
```

**Transition Ramp:**

The prefetch system uses a three-phase flight model to manage system resources during critical flight phases:

- **Ground** (GS < 40kt): Full-rate prefetch using a square box centred on the aircraft
- **Transition** (GS >= 40kt, climbing): Prefetch fully suppressed while X-Plane loads takeoff scenery
- **Cruise** (climb confirmed): Prefetch ramps from `ramp_start_fraction` to full rate over `ramp_duration_secs`

The transition hold releases when the aircraft climbs `takeoff_climb_ft` feet above the MSL altitude recorded at takeoff, or when `takeoff_timeout_secs` elapses (whichever comes first). This adapts to all aircraft types: a jet releases in ~25s, a slow GA aircraft may use the full timeout.

**X-Plane Setup:**
XEarthLayer connects to X-Plane automatically via its built-in Web API (port 8086). No configuration needed. The Web API provides position, heading, speed, and altitude telemetry at high update rates.

**Note:** If X-Plane uses a non-default Web API port, set `web_api_port` to match. Without the Web API XEarthLayer still serves every tile X-Plane asks for, but prefetch has no aircraft position to work from, and the frame-rate governor has no frame rate.

### [prewarm]

Cold-start cache pre-warming has no settings. Use `xearthlayer run --airport ICAO` to pre-load tiles around an airport before X-Plane starts, reducing initial scenery load times.

**The area prewarm prepares:** X-Plane loads a scenery window of about 3° of latitude by 3/cos(latitude)° of longitude around the aircraft (about 3° by 3.8° at 38° N). Prewarm takes that window centred on the airport itself and grows it by half a degree on every side, then prepares every 1° × 1° DSF tile the result touches. Whatever X-Plane loads at startup beyond its usual window is then already cached ([#508](https://github.com/samsoir/xearthlayer/issues/508)). Textures that straddle the area's edge are prepared too, because the DSF tiles along the edge use them. Ocean tiles cost nothing, because they have no terrain to prepare.

| Airport | Area (rows × columns) |
|---------|-----------------------|
| WSSS, 1° N | 5 × 5 |
| KSFO, 38° N | 5 × 6 |
| EDDF, 50° N | 5 × 7 |
| BIKF, 64° N | 5 × 9 |

**Settings removed in [#508](https://github.com/samsoir/xearthlayer/issues/508):** `grid_rows` and `grid_cols` set a fixed grid of DSF tiles centred on the airport's tile, which at the defaults (3 × 4) could stop one column short of what X-Plane loads. `xearthlayer config upgrade` removes them; a configuration file that still sets them loads as before, and they are ignored.

### [xplane]

Controls X-Plane integration.

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `scenery_dir` | path | (auto-detect) | X-Plane Custom Scenery directory. If empty, auto-detects from X-Plane's install file, `~/.x-plane/x-plane_install_12.txt` on Linux or `~/Library/Preferences/x-plane_install_12.txt` on macOS |

**Example:**
```ini
[xplane]
scenery_dir = /home/user/X-Plane 12/Custom Scenery
```

### [logging]

Controls log output.

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `file` | path | `~/.local/state/xearthlayer/xearthlayer.log` | The log `xearthlayer run` writes. Supports `~` expansion. |

**Example:**
```ini
[logging]
file = ~/.local/state/xearthlayer/xearthlayer.log
```

Only `xearthlayer run` writes this file, and it empties it when it starts, so copy a flight's log aside before the next run if you may need it. The package manager and the `packages` commands write their own log, `xearthlayer-packages.log` in the same directory as the default (`~/Library/Logs/XEarthLayer/` on macOS), appended to with a "Session started" line per command. Every other command writes no log file.

### [packages]

Controls package manager behavior.

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `library_url` | URL | `https://xearthlayer.app/packages/v2/xearthlayer_package_library.txt` | URL to the package library index file. The default is library generation v2, the rebuilt world. A config naming the pre-0.5 library, `https://xearthlayer.app/packages/xearthlayer_package_library.txt`, or the 0.5.0 alpha staging library reads v2 instead, and the first start or `xearthlayer config upgrade` rewrites it |
| `install_location` | path | `~/.local/share/xearthlayer/packages` | Directory for storing installed packages. Empty means the default, for `run` as for the package commands |
| `custom_scenery_path` | path | (auto-detect) | X-Plane Custom Scenery directory for overlay symlinks |
| `auto_install_overlays` | bool | `false` | Automatically install matching overlay when installing ortho |
| `disable_overlays` | bool | `false` | Suppress XEL overlays at runtime (see notes below) |
| `xworld_pro` | bool | `false` | Give SimHeaven X-World Pro priority over XEarthLayer overlays (see [X-World Pro](x-world-pro.md)) |
| `temp_dir` | path | `~/.cache/xearthlayer/tmp` | Temporary directory for downloaded package parts |
| `concurrent_downloads` | Integer | `5` | Number of concurrent part downloads (1-10), scaled by [`network.connections`](#network) |

**Example:**
```ini
[packages]
; library_url defaults to https://xearthlayer.app/packages/v2/xearthlayer_package_library.txt
install_location = ~/.local/share/xearthlayer/packages
custom_scenery_path = /home/user/X-Plane 12/Custom Scenery
auto_install_overlays = true
disable_overlays = false
xworld_pro = false
temp_dir = ~/Downloads/xearthlayer-temp
```

**Notes:**
- The default `library_url` points to the official XEarthLayer package library; override only if using a custom package source
- The `temp_dir` holds downloaded package parts, each deleted as its package is extracted; it needs at least room for the largest download in a batch; more space lets downloads run further ahead of installs. An update needs room for the new version beside the old one until the swap. The default avoids the system temp directory which is often RAM-backed (tmpfs) on Linux
- When `auto_install_overlays` is enabled, installing an ortho package will automatically install the matching overlay package for the same region (if available)
- `disable_overlays` is a **runtime** control. When set to `true`, `xearthlayer run` removes the consolidated `yzXEL_overlay/` symlink folder from Custom Scenery on startup so X-Plane does not load XEarthLayer overlays. Overlay packages remain downloaded and stored locally — flipping the setting back to `false` and restarting reinstates them with no re-download. Use this when running third-party overlay scenery (e.g. SimHeaven, Prefab Objects) that conflicts with XEL overlays. Distinct from `auto_install_overlays`, which controls whether overlays are *downloaded* alongside ortho packages.
- `xworld_pro` is set by `xearthlayer setup` when SimHeaven X-World Pro is detected. With `true`, every `xearthlayer run` leaves XEarthLayer's overlays out for the continents X-World Pro covers (all of them when the whole planet is installed) and checks the scenery order and X-World Pro setup. `disable_overlays = true` still turns every overlay off. See [X-World Pro](x-world-pro.md).
- If `custom_scenery_path` is not set, it falls back to `[xplane] scenery_dir` or auto-detects from X-Plane installation

---

### `[patches]` - Tile Patches

Settings for tile patches - pre-built Ortho4XP tiles with custom mesh/elevation from airport addons.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `enabled` | bool | `true` | Enable/disable patches functionality |
| `directory` | path | `~/.local/share/xearthlayer/patches` | Directory containing patch tiles |

**Example:**
```ini
[patches]
enabled = true
directory = ~/.local/share/xearthlayer/patches
```

**Notes:**
- Patches allow using custom elevation/mesh from airport addons (like SFD KLAX) while XEL generates textures
- Each patch folder must contain `Earth nav data/` with DSF files
- Patches are merged using a union filesystem; alphabetically-first folder wins on collision
- See [docs/patches.md](patches.md) for detailed usage instructions


### [fuse]

Controls Linux FUSE kernel parameters for concurrent background request limits. The Linux kernel's default limits (12 max background / 9 congestion threshold) are far too low for X-Plane's concurrent scenery reads, causing sim freezes at DSF boundaries.

| Setting | Default | Range | Description |
|---------|---------|-------|-------------|
| `max_background` | 256 | 1-1024 | Maximum pending background FUSE requests before the kernel queues them |
| `congestion_threshold` | 192 | 1-1024 | Kernel starts throttling when pending requests exceed this (convention: 75% of max_background) |

**When to modify:**
- If you experience sim freezes at DSF boundaries, try increasing both values
- If system memory is very limited, you might reduce them (but the defaults are recommended)
- `congestion_threshold` should always be less than `max_background`

**Example:**
```ini
[fuse]
max_background = 256
congestion_threshold = 192
```

`macos_backend`, a setting of 0.5.1 development builds, was removed: macOS mounts through macFUSE's FSKit backend only (see [macOS](macos.md)). A file that still sets it loads as before, and `xearthlayer config upgrade` removes it.

### [night]

Controls night lighting. Packages built with OXO night recipes carry `night/` folders; XEarthLayer serves `*_LIT.dds` textures for those tiles, sized from your own X-Plane lit art.

| Setting | Default | Description |
|---------|---------|-------------|
| `enabled` | true | Serve generated lit textures. `false` makes every lit texture the minimal dark texture |
| `brightness` | 1.0 | Overall lit brightness, 0.5 to 1.5. A development setting while the lighting is tuned |

Lit textures are built from the X-Plane installation behind your Custom Scenery path. If that installation cannot be found, lit textures stay dark whatever this setting says. The texture quality setting is read once when XEarthLayer starts, so a change to it takes effect on the next start.

Lit urban ground glows where your X-Plane art and NASA VIIRS night lights say a city is, with soft edges between neighbourhoods and no visible repeat in the street pattern. Some neighbourhoods are lit with white LED street lighting instead of sodium orange, more often in bright downtown and industrial areas than in suburbs, at a share and colour temperature that depend on the package's region. Lit textures also show street lamps along motorways and main roads, taken from the road overlays and airport packs in your installed scenery (X-World Pro and others), brighter in towns and faint in the countryside. Global Scenery's own roads are not used, so an area with no road overlay has no road lights; there is no setting for it. Close to the aircraft the lit layer dims to a quarter of its light, then switches off right around it, where X-Plane's own 3D lights light the ground. Generated lit textures are kept in the disk cache (see `disk_size` above), so a revisited area does not need to generate them again.

The brightness of the night lights comes from NASA Black Marble VJ146A4 annual nighttime lights, from the VIIRS instrument on NOAA-20 (JPSS1):

> NASA VIIRS Land Science Investigator-led Processing System. (2025). *VIIRS/JPSS1 Lunar BRDF-Adjusted Nighttime Lights Yearly L3 Global 15 arc second Linear Lat Lon Grid* [Dataset]. NASA Level 1 and Atmosphere Archive and Distribution System Distributed Active Archive Center. https://doi.org/10.5067/VIIRS/VJ146A4.002 Date Accessed: 2026-10-16

**Example:**
```ini
[night]
enabled = true
brightness = 1.0
```

### [tui]

Controls the terminal dashboard.

| Setting | Default | Description |
|---------|---------|-------------|
| `symbols` | auto | Symbols on the Status pane: `auto`, `emoji` or `plain` |

The Status pane leads each feature line with an emoji: 🌐 for the tile processing engine, 🌙 or 🌑 for night lighting, 🌍 for X-World Pro. A terminal without a colour emoji font draws those as empty boxes, so `plain` replaces them with check, cross and warning marks, which carry the same states. `auto` picks emoji only when every check it can make says they will draw: the terminal is not the text console, the locale is UTF-8 (or unset), the session is not over SSH, a colour font covers all four emoji (on Linux, asked of fontconfig; macOS always has one), and the terminal moves the cursor two columns for one emoji. Over SSH the fonts that matter are on the machine you type at, which XEarthLayer cannot see, so set `emoji` there if your terminal draws them. The choice and the reason for it are logged at startup.

**Example:**
```ini
[tui]
symbols = auto
```

### [network]

Controls how hard XEarthLayer pushes your local network.

| Setting | Default | Description |
|---------|---------|-------------|
| `connections` | high | How many network connections to open: `max`, `high`, `medium` or `low` |

#### What it does

XEarthLayer downloads each scenery tile as 256 image chunks in parallel, and keeps connections open to the imagery servers so the next chunks start without a new connection. When X-Plane loads a scene it asks for hundreds of tiles at once, so XEarthLayer can have a thousand requests in flight for the tiles X-Plane is waiting on, and as many again for prefetch.

Every one of those connections is an entry in your router's connection table. Network hardware built for it tracks tens of thousands. Many home routers, and many of the boxes internet providers supply, track far fewer, and some do not refuse new connections when the table is full: they drop the whole network instead, or restart.

`network.connections` sets every connection limit together. `max` opens every connection XEarthLayer is designed for, and the other levels open a share of them, rounded up:

| Limit | `max` | `high` | `medium` | `low` |
|-------|-------|--------|----------|-------|
| Share of `max` | 100% | 75% | 50% | 25% |
| Imagery requests X-Plane is waiting on | 1024 | 768 | 512 | 256 |
| Imagery requests for prefetch | 1024 | 768 | 512 | 256 |
| Idle connections kept per imagery server (HTTP/1.1 servers only) | 1024 | 768 | 512 | 256 |
| Package part downloads (`packages.concurrent_downloads` = 5) | 5 | 4 | 3 | 2 |
| Package part downloads (`packages.concurrent_downloads` = 10) | 10 | 8 | 5 | 3 |

A level sets how many image requests XEarthLayer has in flight, so it sets how much of a shared connection it uses. How those requests travel is chosen per server: servers that speak HTTP/2 (Apple, Bing, Google, GO2, Mapbox and USGS today) carry up to 100 requests on each connection, so even `max` opens up to 21 connections per server, while ArcGIS, which answers HTTP/1.1, takes one connection per request as before, as does Apple while it has fallen back to its MapKit JS servers. If your network drops out on a provider that speaks HTTP/2 at `high`, try `medium`; on ArcGIS, `low` is the setting that helps most.

It does not change how much of your CPU or disk XEarthLayer uses, only how many requests are in flight, which on HTTP/1.1 servers is how many connections it opens.

#### Choosing a level

| Level | For |
|-------|-----|
| `max` | Prosumer or enterprise network hardware (Ubiquiti, Cisco, Juniper, QNAP and the like) |
| `high` (default) | Capable home routers (TP-Link, Netgear, Asus, Eero, Google, Wyze and the like) |
| `medium` | The router or box your internet provider supplied, and mid-range home routers |
| `low` | Older or low spec routers, and any network that drops out at a higher level |

A lower level loads scenery more slowly, so tiles show their placeholder for longer when X-Plane needs many at once. How much slower depends on your connection and the imagery provider; `low` still loads a whole scene. On one fibre connection whose provider box dropped out at `high`, a scene loaded from an empty cache in about six minutes at `low`, with no failed downloads.

The setup wizard asks for the level. A change takes effect the next time `xearthlayer run` starts, and for the package manager on its next download.

#### If your network drops out

These are the signs that the level is too high for your router:

- The internet stops for every device in the house, not only this computer, while XEarthLayer is downloading, usually during the first scene load of a flight. The router may restart.
- X-Plane stalls or shows magenta placeholder tiles at the same moment, because the scenery it is waiting for can no longer be downloaded.
- `xearthlayer.log` shows a large number of downloads timing out at the same moment, followed by connection errors.

Lower the level one step at a time until scene loads no longer take the network down:

```bash
xearthlayer config set network.connections medium
```

If `medium` still drops out, use `low`. If `low` still drops out, please [open an issue](https://github.com/samsoir/xearthlayer/issues) with your router or box model and `xearthlayer.log`.

**Example:**
```ini
[network]
connections = high
```

## Complete Example

```ini
[provider]
type = bing

[cache]
; directory = /custom/cache/path
memory_size = 4GB
disk_size = 50GB

[texture]
; software, ispc (default), gpu or auto
; compressor = ispc

[gpu]
; The GPU X-Plane renders with; empty: assumed
; xplane_device =
; auto, or a comma-separated list (not used on macOS)
; devices = auto

[generation]
timeout = 10

[executor]
; Per-chunk download behaviour. Concurrency is derived from the host.
; Per-chunk HTTP timeout
; request_timeout_secs = 10
; Download retry attempts
; max_retries = 3

[prefetch]
; Adaptive Prefetch System
enabled = true
; web_api_port = 8086

; Transition ramp (takeoff phase management)
; feet above takeoff MSL to release
; takeoff_climb_ft = 1000
; max seconds before timeout release
; takeoff_timeout_secs = 90
; sustained GS < 40kt for landing
; landing_hysteresis_secs = 15
; linear ramp duration after release
; ramp_duration_secs = 30
; starting prefetch fraction
; ramp_start_fraction = 0.25

; Capacity of the prefetch lane as a fraction of the capacity FUSE demand
; gets, 0.05-0.50
capacity_share = 0.35

; Prefetch box
; degrees per axis (ground box, cruise maximum)
; box_extent = 7.0
; forward bias on the primary axis
; box_max_bias = 0.8
; regions retained beyond the box
; window_buffer = 1
; seconds before InProgress region is stale
; stale_region_timeout = 120

[xplane]
; scenery_dir = /path/to/X-Plane 12/Custom Scenery

[logging]
file = ~/.local/state/xearthlayer/xearthlayer.log

[packages]
; library_url defaults to https://xearthlayer.app/packages/v2/xearthlayer_package_library.txt
; install_location = ~/.local/share/xearthlayer/packages
; custom_scenery_path = /path/to/X-Plane 12/Custom Scenery
; auto_install_overlays = true
; disable_overlays = false
; xworld_pro = false
; temp_dir = ~/Downloads/xearthlayer-temp

[patches]
; Tile patches for custom mesh/elevation from airport addons
enabled = true
; directory = ~/.local/share/xearthlayer/patches

[fuse]
; FUSE kernel limits for concurrent background requests (advanced)
; The Linux kernel default of 12/9 causes X-Plane freezes at DSF boundaries
max_background = 256
congestion_threshold = 192

[night]
; Night lighting from OXO night recipes in installed packages (false = always dark)
enabled = true
; Overall lit brightness, 0.5 to 1.5 (development setting)
brightness = 1.0

[tui]
; Status pane symbols: auto, emoji or plain
symbols = auto

[network]
; Network connections: max, high (75%), medium (50%) or low (25%)
connections = high
```

## Config CLI Commands

XEarthLayer provides CLI commands for viewing and modifying configuration settings:

### Show Config File Path

```bash
xearthlayer config path
# Output: /home/user/.config/xearthlayer/config.ini
```

### List All Settings

```bash
xearthlayer config list
```

This displays all configuration settings grouped by section, showing current values or "(not set)" for unset options.

### Get a Setting

```bash
xearthlayer config get <section.key>

# Examples:
xearthlayer config get provider.type
xearthlayer config get cache.memory_size
xearthlayer config get packages.library_url
```

On macOS the `[gpu]` settings do not apply, and `config get` refuses them as `config set` does.

### Set a Setting

```bash
xearthlayer config set <section.key> <value>

# Examples:
xearthlayer config set provider.type bing
xearthlayer config set cache.memory_size 4GB
xearthlayer config set packages.library_url https://example.com/library.txt
xearthlayer config set packages.auto_install_overlays true
```

Values are validated before being saved. Invalid values will produce an error message explaining the expected format.

### Choose the GPUs

```bash
xearthlayer config gpu
```

Lists the GPUs, each with its kind and PCI address, and the settings that choose them (`texture.compressor`, `gpu.xplane_device`, `gpu.devices`), then asks which GPU X-Plane renders with (starting on the one the configuration names) and which of the others XEarthLayer may encode on, as the setup wizard does. It saves `gpu.xplane_device` and `gpu.devices`, written by PCI address for a GPU whose name another GPU shares (when its driver reports one). When GPUs are chosen and the compressor is not `auto` already, it asks whether to switch to `auto` and sets it only if you accept; when none is chosen and the compressor was `gpu` or `auto`, it sets `ispc`, since `gpu.devices` cannot say "none". Answering "Not sure" changes nothing.

Without a terminal it prints the GPUs and the settings and saves nothing. On macOS there is nothing to choose: X-Plane renders with the Mac's one GPU. It is refused while XEarthLayer runs.

### Upgrade Configuration

When XEarthLayer is updated, new configuration settings may be added. The `config upgrade` command safely adds missing settings with their default values while preserving your existing settings:

```bash
# Preview what would change (dry run)
xearthlayer config upgrade --dry-run

# Perform the upgrade
xearthlayer config upgrade
```

**What it does:**
- **Adds missing settings** with sensible default values
- **Keeps the value of every setting it knows**, rewriting retired values to their replacements (for example `prefetch.box_extent = 6.5` becomes `7.0`)
- **Creates a timestamped backup** before modifying (e.g., `config.ini.backup.1735315200`)
- **Writes the file again from scratch**: settings it does not know and your own comments are not kept. Unknown settings are listed before the upgrade, so a typo is visible, and the backup has them
- **Moves settings that moved**, such as `texture.gpu_device` to `gpu.devices`, and prints each move (`texture.gpu_device = discrete is now gpu.devices = discrete`)

**Startup warning:** XEarthLayer warns at startup when your configuration is missing new settings or still holds retired ones:
```
Warning: Your configuration file is missing 3 new setting(s)
         and contains 1 deprecated setting(s).

Run 'xearthlayer config upgrade' to update your configuration.
Use 'xearthlayer config upgrade --dry-run' to preview changes first.
```

### Available Configuration Keys

| Key | Valid Values | Description |
|-----|--------------|-------------|
| `general.update_check` | `true`, `false` | Check for a new version at startup |
| `provider.type` | `apple`, `arcgis`, `bing`, `go2`, `google`, `mapbox`, `usgs` | Imagery provider |
| `provider.google_api_key` | string | Google Maps API key |
| `provider.mapbox_access_token` | string | MapBox access token |
| `cache.directory` | path | Cache directory |
| `cache.memory_size` | size (e.g., `512MB`) | Memory cache size (staging buffer) |
| `cache.disk_size` | size (e.g., `20GB`) | Total disk cache size (DDS + chunks, plus 5% for night lighting when enabled) |
| `cache.dds_disk_ratio` | float (e.g., `0.6`) | Fraction of disk for DDS tiles (0.0-1.0), after any night lighting share |
| `texture.compressor` | `software`, `ispc`, `gpu`, `auto` | Compression backend |
| `gpu.xplane_device` | empty, `integrated`, `discrete`, a `pci:` address or a name | The GPU X-Plane renders with (not on macOS) |
| `gpu.devices` | `auto`, or a comma-separated list of `integrated`, `discrete`, `pci:` addresses or names | The GPUs for `gpu` and `auto` (not on macOS) |
| `generation.timeout` | positive integer | Tile generation timeout (seconds) |
| `executor.request_timeout_secs` | positive integer | Per-chunk HTTP timeout (seconds) |
| `executor.max_retries` | positive integer | Max retry attempts per chunk |
| `prefetch.enabled` | `true`, `false` | Enable predictive prefetching |
| `prefetch.web_api_port` | 1024-65535 | X-Plane Web API port for telemetry and sim state |
| `prefetch.cycle_interval_ms` | positive integer | Prefetch cycle interval (ms); currently has no effect |
| `prefetch.takeoff_climb_ft` | 200-5000 | Feet above takeoff MSL to release hold |
| `prefetch.takeoff_timeout_secs` | 30-300 | Max seconds before timeout release |
| `prefetch.landing_hysteresis_secs` | 5-60 | Sustained GS < 40kt for landing detection |
| `prefetch.ramp_duration_secs` | 10-120 | Linear ramp duration (seconds) |
| `prefetch.ramp_start_fraction` | 0.1-0.5 | Starting prefetch fraction |
| `prefetch.window_buffer` | 0-3 | Regions retained beyond the prefetch box on each side |
| `prefetch.stale_region_timeout` | 30-600 | Seconds before InProgress region is stale |
| `prefetch.box_extent` | 7.0-15.0 | Prefetch box degrees per axis (ground box, cruise maximum) |
| `prefetch.box_max_bias` | 0.5-0.9 | Forward bias fraction on the primary axis |
| `prefetch.capacity_share` | 0.05-0.50 | Prefetch capacity as a fraction of demand capacity |
| `xplane.scenery_dir` | path | X-Plane Custom Scenery directory |
| `packages.library_url` | URL | Package library index URL |
| `packages.install_location` | path | Package installation directory |
| `packages.custom_scenery_path` | path | Custom Scenery for overlays |
| `packages.auto_install_overlays` | `true`, `false` | Auto-install matching overlays |
| `packages.disable_overlays` | `true`, `false` | Suppress XEL overlays at runtime |
| `packages.xworld_pro` | `true`, `false` | Give X-World Pro priority over XEL overlays |
| `packages.temp_dir` | path | Temporary download directory |
| `packages.concurrent_downloads` | 1-10 | Parallel part downloads, scaled by `network.connections` |
| `patches.enabled` | `true`, `false` | Mount tile patches |
| `patches.directory` | path | Tile patches directory |
| `logging.file` | path | Log file location |
| `fuse.max_background` | 1-1024 | Pending background FUSE requests |
| `fuse.congestion_threshold` | 1-1024 | Pending requests before the kernel throttles |
| `night.enabled` | `true`, `false` | Serve generated night lighting textures |
| `night.brightness` | 0.5 to 1.5 | Overall lit brightness (development setting) |
| `tui.symbols` | `auto`, `emoji`, `plain` | Status pane symbols (default `auto`) |
| `network.connections` | `max`, `high`, `medium`, `low` | Network connections to open (default `high`) |

## CLI Overrides

Most configuration settings can be overridden via CLI arguments:

```bash
# Override provider
xearthlayer run --provider google --google-api-key YOUR_KEY

# Use MapBox with token
xearthlayer run --provider mapbox --mapbox-token YOUR_TOKEN

# Use Apple Maps (no key needed)
xearthlayer run --provider apple

# Override download timeout
xearthlayer run --timeout 60

# Do not read or write the disk caches this session (memory cache only)
xearthlayer run --no-cache

# Encode with another compressor this session
xearthlayer run --compressor auto
```

## Regenerating Config

To regenerate the config file with defaults:

```bash
rm "$(xearthlayer config path)"
xearthlayer init
```

Or use the setup wizard for guided reconfiguration:

```bash
xearthlayer setup  # Offers to reconfigure or backup existing config
```

## Size Format

A size is a number with an optional unit: `B`, `K` or `KB`, `M` or `MB`, `G` or `GB`, in any case. Units are binary: 1 GB is 1024 MB. Decimals are allowed (`1.5GB`). A number without a unit is bytes. There is no `TB`: write `1024GB`.

Examples: `500MB`, `2GB`, `4gb`, `100GB`
