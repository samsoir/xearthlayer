# XEarthLayer Scenery System Overview

This document provides a high-level overview of the XEarthLayer Scenery Package system. For detailed specifications, see the linked documents below.

## Related Documentation

- [Scenery Package Specification](scenery-packages.md) - Package formats and conventions
- [Package Manager Design](package-manager-design.md) - Consuming and installing packages
- [Package Publisher Design](package-publisher-design.md) - Creating and publishing packages
- [Implementation Plan](archive/scenery-package-plan.md) - Development roadmap and progress (archived)

## System Overview

XEarthLayer Scenery Packages are pre-built X-Plane 12 scenery containers that work with the XEarthLayer FUSE filesystem to provide streaming orthophoto imagery. The system consists of three main components:

```
┌─────────────────────────────────────────────────────────────────────────┐
│                        Package Ecosystem                                │
├─────────────────────────────────────────────────────────────────────────┤
│                                                                         │
│   ┌──────────────┐         ┌──────────────┐         ┌──────────────┐    │
│   │   Publisher  │         │   Library    │         │   Manager    │    │
│   │              │ ──────► │   (Remote)   │ ──────► │              │    │
│   │ Creates and  │ publish │              │  fetch  │ Downloads &  │    │
│   │ uploads pkgs │         │ Index of all │         │ installs     │    │
│   └──────────────┘         │ available    │         └──────┬───────┘    │
│         ▲                  │ packages     │                │            │
│         │                  └──────────────┘                │            │
│         │                                                  ▼            │
│   ┌─────┴────────┐                                 ┌──────────────┐     │
│   │  Ortho4XP    │                                 │ Local        │     │
│   │  Output      │                                 │ Packages     │     │
│   └──────────────┘                                 └──────┬───────┘     │
│                                                           │             │
└───────────────────────────────────────────────────────────┼─────────────┘
                                                            │
                                                            ▼
                                              ┌─────────────────────────┐
                                              │   XEarthLayer FUSE      │
                                              │                         │
                                              │ Mounts zzXEL_ortho      │
                                              │ Links yzXEL_overlay     │
                                              └────────────┬────────────┘
                                                           │
                                                           ▼
                                              ┌─────────────────────────┐
                                              │   X-Plane 12            │
                                              │   Custom Scenery/       │
                                              └─────────────────────────┘
```

## Terminology

- **XEarthLayer Application**: The XEarthLayer binary providing streaming orthophoto scenery for X-Plane 12. Requires one or more regional scenery packages to operate.

- **Regional Scenery Package**: A container encapsulating X-Plane 12 scenery files for a specific region. A region is part of a continent, named by a code such as `EU-WEST` (see Region Codes).

- **Package Manager**: Component responsible for discovering, downloading, installing, updating, and removing scenery packages on the user's system.

- **Package Publisher**: Component responsible for creating publishable packages from Ortho4XP output, managing versioning, and maintaining the package library index.

- **Package Library**: A remote index file listing all available packages, their versions, and download locations.

- **Ortho Package**: Contains orthophoto scenery (satellite imagery textures). Served, with every other ortho package and patch, through XEarthLayer's one FUSE mount, `zzXEL_ortho`, for on-demand texture generation.

- **Overlay Package**: Contains roads, railways, powerlines, and other objects that render above orthophoto scenery. Linked into `yzXEL_overlay` in Custom Scenery, one symlink per DSF (no FUSE needed).

## Package Types

### Orthophoto Packages (Type: Z)

Orthophoto packages contain:
- DSF files defining terrain mesh
- `.ter` terrain files referencing textures
- Water mask PNG files

The actual DDS textures are NOT included - XEarthLayer generates them on-demand via the FUSE filesystem when X-Plane requests them.

**Naming**: `zzXEL_<region>_ortho` (e.g., `zzXEL_eu-west_ortho`)

**Installation**: installed under `packages.install_location`; X-Plane sees it through `Custom Scenery/zzXEL_ortho`, the one FUSE mount of every ortho package and patch

### Overlay Packages (Type: Y)

Overlay packages contain:
- DSF files with roads, railways, powerlines, objects
- All required static resources

No dynamic generation needed - these are purely static files.

**Naming**: `yzXEL_<region>_overlay` (e.g., `yzXEL_eu-west_overlay`)

**Installation**: installed under `packages.install_location`; its DSFs are linked into `Custom Scenery/yzXEL_overlay`, real 10° folders holding one symlink per DSF, rebuilt at each start (the first package by region code wins a DSF both hold)

## Region Codes

A region code is `<CONTINENT>-<TERRITORIES>`, for example `EU-WEST` or
`NA-CANADA-WEST`, the continent one of `AF`, `AN`, `AS`, `EU`, `NA`, `OC`
(Oceania) and `SA`. Folders use the code in lower case: `zzXEL_eu-west_ortho`,
`yzXEL_eu-west_overlay`. See [Scenery Package Specification](scenery-packages.md#region-codes)
and [Selecting Packages by Region Code](../package-management.md#selecting-packages-by-region-code).

## Data Flow

### Package Creation (Publisher)

1. User runs Ortho4XP to generate scenery tiles
2. Publisher processes Ortho4XP output:
   - Packages the tiles `--source` names into the package `--region` names
   - Copies DSF (7z-compressed), `.ter`, water masks and night recipes; DDS textures are not copied (the source is not changed)
   - Generates package metadata
   - Splits into downloadable parts with checksums
3. Publisher updates library index
4. Packages uploaded to hosting (manual or automated)

### Package Installation (Manager)

1. Manager fetches library index from `packages.library_url`
2. User selects region to install
3. Manager downloads package parts in parallel; a failed part is deleted and downloaded again from its first byte, at most 3 attempts
4. Each part verified via SHA256 checksum
5. Parts extracted in order into a `.xel-staging-*` folder beside the destination under `packages.install_location`, then swapped into place
6. For ortho: nothing to register; `xearthlayer run` serves the package from its next start
7. For overlay: the CLI or the package manager TUI rebuilds `yzXEL_overlay`

### Runtime (FUSE)

1. XEarthLayer mounts `zzXEL_ortho`, one union of every installed ortho package and patch, and rebuilds `yzXEL_overlay`
2. X-Plane starts and indexes Custom Scenery
3. X-Plane requests texture file (e.g., `101424_42144_BI18.dds`)
4. FUSE intercepts request, XEarthLayer generates texture on-demand
5. Texture served to X-Plane and cached for future requests

## X-Plane Integration

XEarthLayer does not modify `scenery_packs.ini`. The naming convention ensures proper load order:

1. User's custom scenery (airports, landmarks, etc.)
2. `yz*` - XEarthLayer overlays (below user overlays)
3. `zz*` - XEarthLayer ortho (below everything)

X-Plane automatically discovers and indexes mounted folders on startup.

## Versioning

- **Spec Version**: Version of the file format specification (e.g., `1.0.0`)
- **Package Version**: Semantic version of a specific regional package (e.g., `1.2.0`)
- **Library Sequence**: Integer that increments with each library update; not read by clients, which compare package versions

## Configuration

Key settings in `config.ini` (find it with `xearthlayer config path`):

```ini
[packages]
; Remote library index URL (default shown)
library_url = https://xearthlayer.app/packages/v2/xearthlayer_package_library.txt

; Local package storage location (empty: paths::packages_dir())
install_location =

; X-Plane Custom Scenery path, where yzXEL_overlay is built
; (empty: xplane.scenery_dir, else detected)
custom_scenery_path =

; Install the matching overlay with an ortho package (default false)
auto_install_overlays = false
```

Configuration can also be managed via CLI:

```bash
# View all settings
xearthlayer config list

# Get a specific setting
xearthlayer config get packages.library_url

# Set a value (with validation)
xearthlayer config set packages.library_url https://example.com/library.txt
```

See [Configuration Reference](../configuration.md) for all available settings and CLI commands.

## Next Steps

- See [Scenery Package Specification](scenery-packages.md) for detailed file formats
- See [Package Manager Design](package-manager-design.md) for installation workflow
- See [Package Publisher Design](package-publisher-design.md) for creating packages
- See [Implementation Plan](archive/scenery-package-plan.md) for development status (archived)
