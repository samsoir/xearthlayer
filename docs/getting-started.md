# Getting Started with XEarthLayer

This guide will help you get XEarthLayer up and running with X-Plane. By the end, you'll have satellite imagery scenery streaming in your simulator.

## How It Works

XEarthLayer provides satellite imagery through two components that work together:

1. **Regional Scenery Packages** - Small packages containing terrain definitions (what textures go where)
2. **Streaming Service** - Generates the actual textures on-demand from satellite imagery

You need **both**: the package tells X-Plane what to display, and the streaming service provides the imagery.

See [How It Works](how-it-works.md) for a detailed architectural explanation.

## Prerequisites

- **X-Plane 12** (X-Plane 11 may work but is untested)
- **Linux** with FUSE support, or **macOS** with [macFUSE](https://macfuse.io) — see the [macOS guide](macos.md) (Windows support planned)
- **Internet connection** for streaming imagery
- Basic familiarity with the command line

## Automatic Telemetry

XEarthLayer connects to X-Plane automatically via the **Web API** -- no configuration required. When X-Plane is running, XEarthLayer reads aircraft position, heading, and speed directly from the simulator.

This enables:

- **Adaptive prefetching**: Tiles ahead of your flight path are pre-downloaded before you need them
- **A prefetch box ahead of you**: in cruise it grows with ground speed and leans ahead along your track; on the ground it is centred on the aircraft
- **Flight phase detection**: Different strategies for ground ops vs cruise flight
- **Smoother scenery loading**: Tiles are often ready before X-Plane requests them

If X-Plane is not running yet, prefetch waits until the Web API connection is made. XEarthLayer still serves every texture X-Plane asks for.

## Installation

### From a Binary Release

The simplest option. Download the package for your distribution from the
[latest release](https://github.com/samsoir/xearthlayer/releases/latest):

| Distribution | Asset |
|---|---|
| Debian, Ubuntu | `xearthlayer_<version>-1_amd64.deb` |
| Fedora, RHEL | `xearthlayer-<version>-1.<dist>.x86_64.rpm` (for example `xearthlayer-0.5.2-1.fc44.x86_64.rpm`) |
| Anything else | `xearthlayer-v<version>-x86_64-linux.tar.gz` |
| Arch, CachyOS | Build the package from the release's `aur-package.zip` with `makepkg` |

Prebuilt binaries require **glibc 2.34 or newer**. That covers Ubuntu 22.04 LTS,
Debian 12 and RHEL 9 onwards. Check yours with `ldd --version`. On anything
older, build from source.

Verify with:

```bash
xearthlayer --version
```

### From Source

Building needs **Rust 1.97.1 or newer** and the FUSE 3 development headers.

Install Rust through [rustup](https://rustup.rs) rather than your
distribution's package manager. Several dependencies require a recent
compiler, and most distributions ship one that is too old to build this
project at all. rustup also reads the repository's `rust-toolchain.toml` and
selects the correct version for you.

```bash
# Rust toolchain
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# FUSE 3 headers
sudo apt install libfuse3-dev      # Debian, Ubuntu
sudo dnf install fuse3-devel       # Fedora, RHEL

# Clone, build and install
git clone https://github.com/samsoir/xearthlayer.git
cd xearthlayer
make install  # Builds, then installs every binary to ~/.local/bin (no sudo required)

# Verify installation
xearthlayer --version
```

**Custom install location:**
```bash
make install PREFIX=/usr/local  # Requires sudo for /usr/local/bin
```

`make install` installs everything the workspace builds. To install one binary, use its own target, for example `make install-xearthlayer` for the runtime alone or `make install-xearthlayer-publish` for the publishing tools; `make help` lists the current set.

If the build stops with `rustc <version> is not supported by the following
packages`, your Rust is too old. Install rustup as above and start a new
shell so it takes precedence.

### GPU Encoding

GPU-accelerated DDS encoding offloads texture compression from the CPU,
freeing it for X-Plane. It needs no special build and is included in every
binary. Select it at runtime:

```ini
[texture]
compressor = auto
```

With `auto`, each tile goes to the CPU or to a GPU other than the one X-Plane
renders with, whichever is expected to finish it first. On a machine with two GPUs or more,
the setup wizard asks which one renders X-Plane.

Then confirm your hardware is detected:

```bash
xearthlayer diagnostics
```

The output lists the detected GPU adapters and, with `auto`, measures each GPU
XEarthLayer would use. Any wgpu-compatible GPU works,
which is most modern hardware from AMD, NVIDIA and Intel.

GPU encoding helps most when you have an idle integrated GPU, such as AMD
Radeon graphics on a Ryzen or Intel UHD, while your discrete card handles
X-Plane. See the [texture configuration](configuration.md#texture) for the
full list of compressor backends.

## Initial Setup

### Run the Setup Wizard (Recommended)

The easiest way to configure XEarthLayer is with the interactive setup wizard:

```bash
xearthlayer setup
```

The wizard will guide you through:

1. **X-Plane Custom Scenery** - Auto-detects your X-Plane 12 installation or lets you specify the path
2. **Package Location** - Where to store scenery packages (default: `~/.local/share/xearthlayer/packages`)
3. **Imagery Provider** - Which satellite imagery to stream. Most options need no account; the wizard prompts for a key or token only for Google Maps and Mapbox
4. **Network Connections** - How many connections to open at once: High (the default) for capable home routers, Max only for prosumer or enterprise network hardware, Low for older or low spec routers
5. **Cache Configuration** - Where to store cached tiles, with storage type detection (NVMe/SSD/HDD), and recommended memory and disk cache sizes based on your hardware
6. **DDS Encoding** - Chooses the texture encoder, and which GPU to use if you have more than one
7. **Third-party Scenery** - Whether SimHeaven X-World Pro takes priority over XEarthLayer's overlays, when it is installed

The wizard detects your system's CPU, memory, and storage type to recommend the best settings.

### Alternative: Manual Configuration

If you prefer manual setup:

```bash
xearthlayer init  # Creates config.ini with defaults
```

Then edit it (`xearthlayer config path` shows where):

```ini
[xplane]
scenery_dir = /path/to/X-Plane 12/Custom Scenery

[packages]
# library_url defaults to https://xearthlayer.app/packages/v2/xearthlayer_package_library.txt
auto_install_overlays = true

[provider]
# Options: bing, go2, google, apple, arcgis, mapbox, usgs
type = bing
```

A comment must be on a line of its own: XEarthLayer reads everything after `=` as the value.

See the [Configuration Guide](configuration.md) for all available options.

## Step 1: Install a Regional Package

First, install a scenery package for the region you want to fly:

```bash
# Check available packages
xearthlayer packages check
```

```
Checking for package updates...

  EU (ortho) v0.1.0 - Not installed
  NA (ortho) v0.1.1 - Not installed

2 package(s) available for installation.
```

```bash
# Install a package
xearthlayer packages install eu
```

```
Installing eu (ortho)...

Fetching library index...
Fetching package metadata...
Package: EU v0.1.0

Success: Installed EU (ortho) v0.1.0 to /home/user/.local/share/xearthlayer/packages/zzXEL_eu_ortho
Downloaded <size>, extracted <count> files
```

**Note:** The package is smaller than a regular Ortho4XP tile because it only contains terrain definitions, not textures.

## Step 2: Start XEarthLayer

Now start XEarthLayer to mount your packages and provide the textures:

```bash
xearthlayer  # Defaults to 'run' when no command specified
```

Or explicitly:

```bash
xearthlayer run
```

In a terminal, XEarthLayer opens its dashboard. See [Running the Service](running-service.md) for the text it prints without one.

The `run` command automatically:
- Mounts every installed ortho package and tile patch as one FUSE filesystem, `Custom Scenery/zzXEL_ortho`
- Links the DSFs of every overlay package into one folder, `Custom Scenery/yzXEL_overlay`
- Generates DDS textures on demand when X-Plane requests them

## Step 3: Fly!

Start X-Plane and load a flight over the region you installed.

**First visit:** There may be a brief delay (1-2 seconds per tile) as textures are downloaded and encoded. You might see magenta placeholder tiles momentarily.

**Subsequent visits:** Textures load instantly from cache.

## Stopping the Service

Complete your flight in X-Plane and close down the simulator. Once the sim has exited fully, press `q` on the dashboard, then `q` or `y` to confirm.

Always stop XEarthLayer cleanly before shutting down. Terminating the XEarthLayer process while X-Plane 12 is running will cause X-Plane to crash to desktop.

## Managing Multiple Regions

Install additional packages for other regions:

```bash
xearthlayer packages install na
xearthlayer packages install eu
```

All installed packages are mounted automatically when you run `xearthlayer run`.

## Updating Packages

Check for and install package updates:

```bash
# Check what's available
xearthlayer packages check

# Update a specific package
xearthlayer packages update eu

# Update all packages
xearthlayer packages update --all
```

## Next Steps

- [How It Works](how-it-works.md) - Understand the architecture
- [Configuration Guide](configuration.md) - Customize cache sizes, providers, and more
- [Package Management](package-management.md) - Detailed package operations
- [Running the Service](running-service.md) - Advanced streaming options
- [Content Publishing](content-publishing.md) - Create and share your own packages

## Quick Reference

```bash
# Setup
xearthlayer setup                     # Interactive setup wizard (recommended)
xearthlayer init                      # Create config file with defaults

# Packages
xearthlayer packages check            # Check for updates and new packages
xearthlayer packages install <region> # Install a package
xearthlayer packages list             # List installed packages

# Running
xearthlayer                           # Start streaming (defaults to 'run')
xearthlayer run                       # Mount all packages with dashboard
xearthlayer run --airport KJFK        # Pre-warm cache around airport

# Cache
xearthlayer cache stats               # View cache usage
xearthlayer cache clear               # Delete cached tiles and imagery
```
