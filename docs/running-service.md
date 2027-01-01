# Running the Streaming Service

The XEarthLayer streaming service generates satellite imagery textures on-demand. It works alongside regional scenery packages to provide complete orthophoto scenery.

## Quick Start

The simplest way to run XEarthLayer is just:

```bash
xearthlayer
```

When no command is specified, XEarthLayer defaults to `run`. This automatically discovers all installed ortho packages and mounts them in your X-Plane Custom Scenery directory.

You can also explicitly use `xearthlayer run` if you prefer.

## How It Works

XEarthLayer creates a virtual filesystem (using FUSE) that overlays regional scenery packages. When X-Plane requests a texture file:

1. XEarthLayer intercepts the DDS request
2. Downloads satellite imagery tiles from the configured provider
3. Encodes them into DDS format
4. Returns the texture to X-Plane

Non-texture files (DSF, TER, etc.) pass through unchanged from the source package.

The result is cached so subsequent requests are instant.

## Prerequisites

- **Linux** with FUSE support, or **macOS** with [macFUSE](https://macfuse.io) (see the [macOS guide](macos.md))
- **Configuration completed** (run `xearthlayer setup` for first-time setup)
- **At least one ortho package installed** (use `xearthlayer packages install <region>`)
- **Internet connection** for downloading satellite imagery

**First-time users:** If you haven't configured XEarthLayer yet, running `xearthlayer` will display a welcome message with instructions to run the setup wizard.

## The `run` Command

The `run` command is the primary way to use XEarthLayer. Running `xearthlayer` with no arguments defaults to this command:

```bash
xearthlayer      # Same as 'xearthlayer run'
xearthlayer run  # Explicit form
```

In a terminal, `run` opens its dashboard. Without one (a service, or output redirected to a file) it prints:
```
XEarthLayer v0.5.2
========================================

Packages:       /home/user/.local/share/xearthlayer/packages
Custom Scenery: /home/user/X-Plane 12/Custom Scenery
DDS Format:     BC1
Encoding:       ispc
Provider:       Bing Maps
FUSE Backend:   fuse3 (async multi-threaded)

Installed ortho packages (2):
  EU v1.0.0
  NA v2.1.0

Cache: 512 MB memory, 20 GB disk

Initializing services...
  ...
  ✓ All services initialized

  ✓ zzXEL_ortho → /home/user/X-Plane 12/Custom Scenery/zzXEL_ortho
    Sources: 2 (0 patches, 2 packages)

Start X-Plane to use XEarthLayer scenery.
Press Ctrl+C to stop.
```

### What `run` Does

1. Reads your configuration (`xearthlayer config path` shows where)
2. Discovers installed ortho packages from `install_location`
3. Creates a single consolidated FUSE mount (`zzXEL_ortho`) combining patches and all ortho packages
4. Creates consolidated overlay symlinks (`yzXEL_overlay`) for all overlay packages
5. Starts the texture streaming service with shared resources
6. Waits for Ctrl+C to cleanly unmount

### Options

| Option | Description |
|--------|-------------|
| `--airport <ICAO>` | Pre-warm cache around an airport before X-Plane loads (e.g., `KJFK`, `EGLL`) |
| `--provider <TYPE>` | Override imagery provider: `apple`, `arcgis`, `bing`, `go2`, `google`, `mapbox`, `usgs` |
| `--google-api-key <KEY>` | Google Maps API key for this session (default: from config) |
| `--mapbox-token <TOKEN>` | MapBox access token for this session (default: from config) |
| `--timeout <SECS>` | Override `executor.request_timeout_secs`, the per-chunk HTTP timeout |
| `--no-cache` | Do not read or write the disk caches this session; tiles are cached in memory only. Also turns prefetch off, and cannot be combined with `--airport` |
| `--no-prefetch` | Turn prefetch off this session |
| `--compressor <NAME>` | Encode with `software`, `ispc`, `gpu` or `auto` this session instead of `texture.compressor` |

`--debug` writes a debug-level log for XEarthLayer, the same as `RUST_LOG=info,xearthlayer=debug`; use it when reporting a problem. `--profile` writes a Chrome Trace file beside the log and needs a build with the `profiling` feature. Both apply to `run` and the `packages` commands, the commands that write a log; the others ignore them.

### No Packages Installed

If no ortho packages are installed, `run` provides helpful guidance:

```
Error: No ortho packages installed

No ortho packages are installed.

To get started:
  1. View available packages:  xearthlayer packages list
  2. Install a region:         xearthlayer packages install <region>

Example:
  xearthlayer packages install na    # Install North America

Packages will be installed to: /home/user/.local/share/xearthlayer/packages
```

## Your Own Ortho4XP Tiles

There is no command to mount a single scenery folder: `xearthlayer run` mounts
every installed package and every tile patch as one filesystem, `zzXEL_ortho`.
To fly over tiles you built with Ortho4XP (for example with an airport
addon's elevation data), add them as a tile patch: XEarthLayer then mounts
their mesh ahead of the packages and generates their textures from your
provider. See [Tile Patches](patches.md).

## Cold Start Pre-warming

Use the `--airport` option to pre-load tiles around your departure airport before starting X-Plane. This dramatically reduces initial scenery load times.

```bash
xearthlayer run --airport KJFK
```

### How It Works

1. XEarthLayer looks the airport up in X-Plane's airport database (`apt.dat`). An unknown code stops `run` before anything is mounted.
2. It takes the area X-Plane loads around an aircraft, about 3° of latitude by 3/cos(latitude)° of longitude, centred on the airport, and grows it by half a degree on every side ([#508](https://github.com/samsoir/xearthlayer/issues/508)). At KSFO that is 5 × 6 DSF tiles; see [Configuration](configuration.md#prewarm) for other latitudes.
3. It prepares every texture the terrain files of your installed packages name in those DSF tiles, whatever its zoom level. It skips textures already cached or already on disk, and the 1° regions a tile patch covers.
4. The dashboard shows its progress. Pre-warm runs in the background like prefetch: it waits while X-Plane is waiting for tiles, and the frame-rate governor slows it when X-Plane's frame rate drops. Until X-Plane reports a position, prefetch starts from the airport.

Pre-warm runs only with the dashboard. Without a terminal (a service, or output redirected to a file), `--airport` is checked and then ignored.

### Examples

```bash
# Pre-warm around JFK before flying
xearthlayer run --airport KJFK

# Pre-warm around Heathrow with Google imagery
xearthlayer run --airport EGLL --provider go2

# Pre-warm around Zurich
xearthlayer run --airport LSZH
```

### Cancelling Pre-warm

Press `c` on the dashboard while pre-warm runs to cancel it and go straight to normal operation. X-Plane's own requests do not cancel it; they take priority, and pre-warm waits while X-Plane is waiting for tiles.

### Configuration

Pre-warm has no settings. The `[prewarm]` settings of earlier versions (`radius_nm`, `grid_size`, `grid_rows`, `grid_cols`) are ignored, and `xearthlayer config upgrade` removes them. See [Configuration](configuration.md#prewarm).

## Stopping the Service

Press `Ctrl+C` to stop the service cleanly. The session summary follows, then `All packages unmounted. Goodbye!`.

SIGTERM (a system shutdown, `kill`, or a service manager stopping XEarthLayer) and SIGHUP (closing the terminal) stop it the same way: the mount comes down. Nothing is left to flush, because each tile is written to the disk cache as it finishes. The exit status names the signal, as a shell does: 130 for Ctrl+C, 143 for SIGTERM, 129 for SIGHUP. Quitting from the dashboard (`q`, then `q` or `y` to confirm) exits 0.

**Important:** Always stop the service properly before:
- Shutting down your computer
- Running X-Plane maintenance

## Performance

### First Visit

The first time you fly over an area, textures are downloaded and encoded on-demand. Expect:

- **Good network**: 1-2 seconds per tile
- **Poor network**: May see magenta placeholder tiles temporarily

### Cached Tiles

Subsequent visits load instantly from cache:

- **Memory cache**: ~10ms
- **Disk cache**: ~50-100ms

### Parallel Processing

XEarthLayer downloads and encodes multiple tiles in parallel:

- Tiles encoded at once: about 1.25 per logical core (at least the core count plus 2)
- Each tile: 256 chunk downloads

How many chunks and tiles run at once is derived from the host's logical core
count and is not configurable (the old `[generation] threads` setting was never
read and is removed by `xearthlayer config upgrade`). See the `[executor]`
section of [configuration.md](configuration.md) for what is.

## Caching

### Cache Locations

| Cache | Location | Default Size |
|-------|----------|--------------|
| Memory | RAM | 512 MB (`cache.memory_size`) |
| Disk | `cache.directory` (`~/.cache/xearthlayer/` on Linux) | 20 GB (`cache.disk_size`) |

### Cache Structure

```
<cache directory>/
├── Bing Maps/            one directory per imagery provider
│   ├── dds/<region>/     encoded tiles
│   └── chunks/<region>/  downloaded imagery chunks
└── night/                night lighting textures
```

The cache directory is `cache.directory` (`xearthlayer config get cache.directory`). It can also hold files that are not cached tiles, such as the scenery index caches and the package download folder `tmp/`; the cache commands leave those alone.

### Managing Cache

View cache statistics, per provider and tier:

```bash
xearthlayer cache stats
```

Clear the cache:

```bash
xearthlayer cache clear
```

`cache clear` deletes the cached tiles, imagery chunks and night lighting textures, and nothing else in the cache directory. It refuses, and deletes nothing, while `xearthlayer run` is running or a package install, update or removal is in progress: stop that first.

To run a session without the disk cache, leaving it as it is, use `xearthlayer run --no-cache`.

### Scenery Index Cache

The scenery index is a metadata cache that stores information about which tiles exist in your installed packages. This enables efficient prefetching during flight. The index is automatically built on first run and cached to disk for faster subsequent startups.

View scenery index status:

```bash
xearthlayer scenery-index status
```

Rebuild the index after installing new packages:

```bash
xearthlayer scenery-index update
```

Clear the index cache (forces rebuild on next run):

```bash
xearthlayer scenery-index clear
```

## Imagery Providers

Configure the default provider with `provider.type` in your configuration file (`xearthlayer config path` shows where), or override it at runtime:

The dashboard's Provider line reads `bing (http/2)` while every imagery server that has answered uses HTTP/2, and the bare name otherwise. A provider with several servers (GO2 has four) drops the suffix if any one falls back to HTTP/1.1. For Apple the suffix follows the server in use: Apple's CDN speaks HTTP/2, the MapKit server it can switch to HTTP/1.1.

### Bing Maps (Default)

```bash
xearthlayer run --provider bing
```

- Free, no API key required
- Good global coverage
- Recommended for most users

### Google GO2

```bash
xearthlayer run --provider go2
```

- Free, no API key required
- Same imagery as Ortho4XP's GO2 provider
- Best compatibility with Ortho4XP-generated scenery

### Google Maps API

```bash
xearthlayer run --provider google --google-api-key YOUR_API_KEY
```

- Requires paid API key
- Has usage limits
- Not recommended for regular use

## Timeout and Placeholders

If a tile takes too long to generate (network issues, server problems), XEarthLayer returns a magenta placeholder texture to prevent X-Plane from hanging.

Configure timeout in config:

```ini
[generation]
; seconds
timeout = 10
```

Placeholder tiles are not cached and will be retried on next request.

## Running as a Background Service

### Using systemd

Create `/etc/systemd/user/xearthlayer.service`:

```ini
[Unit]
Description=XEarthLayer Streaming Service
After=network.target

[Service]
Type=simple
ExecStart=/path/to/xearthlayer run
Restart=on-failure
# `systemctl stop` sends SIGTERM, and XEarthLayer exits 143 after unmounting.
SuccessExitStatus=143

[Install]
WantedBy=default.target
```

Enable and start:

```bash
systemctl --user enable xearthlayer
systemctl --user start xearthlayer
```

### Auto-start on Login

Add to your shell profile (`~/.bashrc` or `~/.zshrc`):

```bash
# Start XEarthLayer if not already running
pgrep -x xearthlayer > /dev/null || xearthlayer run &
```

## Upgrading from v0.2.10 or Earlier

Skip this section unless you are upgrading from 0.2.10 or earlier.

Version 0.2.11 introduces **consolidated mounting**, which changes how scenery is presented to X-Plane.

### What Changed

| Before (≤0.2.10) | After (≥0.2.11) |
|------------------|-----------------|
| Multiple mounts: `zzXEL_na_ortho`, `zzXEL_eu_ortho`, etc. | Single mount: `zzXEL_ortho` |
| Separate patches mount: `zzyXEL_patches_ortho` | Patches included in `zzXEL_ortho` |
| Multiple overlay folders: `yzXEL_na_overlay`, `yzXEL_eu_overlay` | Single folder: `yzXEL_overlay` |

### Benefits

- **Reduced resource usage**: Single FUSE session instead of N sessions
- **Simpler scenery_packs.ini**: Only two entries needed
- **Unified caching**: Shared memory and disk cache across all regions
- **Better patches integration**: Patches automatically have highest priority

### Upgrade Steps

1. **Stop XEarthLayer** if running:
   ```bash
   # Press Ctrl+C in the terminal running XEarthLayer
   ```

2. **Clean up old mount points** in X-Plane's Custom Scenery:
   ```bash
   cd "/path/to/X-Plane 12/Custom Scenery"
   rm -rf zzXEL_*_ortho zzyXEL_patches_ortho yzXEL_*_overlay
   ```

3. **Update `scenery_packs.ini`**: Remove old XEL entries and add the new consolidated ones:
   ```
   SCENERY_PACK Custom Scenery/yzXEL_overlay/
   SCENERY_PACK Custom Scenery/zzXEL_ortho/
   ```

4. **Run the new version**:
   ```bash
   xearthlayer run
   ```

### Automatic Cleanup

XEarthLayer removes the old per-region overlay links (`yzXEL_<region>_overlay`) when it builds `yzXEL_overlay`. Remove the old ortho mount folders yourself, as in step 2.

## Logging

View logs in real-time:

```bash
tail -f ~/.local/state/xearthlayer/xearthlayer.log
```

On macOS the log is `~/Library/Logs/XEarthLayer/xearthlayer.log`.

Log location can be configured:

```ini
[logging]
file = ~/.local/state/xearthlayer/xearthlayer.log
```

## Diagnostics

`xearthlayer diagnostics` prints a report to attach to bug reports: operating system, hardware, GPUs and the adapters XEarthLayer can encode on, disk space, network, your XEarthLayer configuration and, on macOS, macFUSE. It reads the system, not the running service, so it also works while `xearthlayer run` is up.

## Common Issues

### Mount point busy

```
Error: Mount point is busy or already mounted
```

Solution: Stop any existing XEarthLayer instance or unmount manually:

```bash
fusermount3 -u "/path/to/X-Plane 12/Custom Scenery/zzXEL_ortho"
```

Use `fusermount -u` on systems with only the FUSE 2 tools, and `umount` on macOS.

### Permission denied

```
Error: Permission denied when creating mount
```

Solution: Ensure you have FUSE permissions:

```bash
# Add yourself to the fuse group
sudo usermod -aG fuse $USER
# Log out and back in
```

### X-Plane doesn't see the scenery

Ensure:
1. The mount point is in your `scenery_packs.ini`
2. X-Plane was restarted after adding the entry
3. The service is running before starting X-Plane

### Magenta tiles everywhere

This indicates network or timeout issues:

1. Check your internet connection
2. Try a different provider
3. Increase the timeout in config
4. Check logs for specific errors
