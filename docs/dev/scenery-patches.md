# Scenery Patches (Bring Your Own Scenery)

**Status**: Implemented
**Created**: 2026-02-17
**Issue**: #51

## Overview

Scenery patches allow users to install pre-built ortho scenery (from Ortho4XP or similar tools) alongside XEarthLayer's regional packages. A patch provides a DSF mesh and terrain definitions for a specific airport area, and may bring its own DDS textures. XEarthLayer serves the patch's files as they are on disk and uses the [GeoIndex](geo-index-design.md) to give patch sources priority over packages in the 1x1 regions the patch covers.

Textures are optional. A texture the patch holds is served from the patch; any other texture X-Plane asks for is generated on demand with the configured provider, as in any other region (since 0.3.1, #51). Prefetch and prewarm skip patched regions, so those textures are generated only when X-Plane asks for them. What remains of the wider design is in [Airport Scenery Integration](airport-scenery-integration.md).

### How It Works

1. User places Ortho4XP tile folders in the patches directory (`patches.directory`, default `paths::patches_dir()`: `~/.local/share/xearthlayer/patches` on Linux, `~/Library/Application Support/XEarthLayer/patches` on macOS)
2. At startup, XEL scans patch folders for DSF files to determine which 1x1 regions are covered
3. These regions are registered in GeoIndex as `PatchCoverage` entries
4. FUSE resolves files in those regions from patch sources first; packages fill the gaps, and a texture no source holds is generated
5. Prewarm and prefetch skip patched regions entirely

### Why Patches Need Region-Level Ownership

Patches and packages use **different filenames** for the same geographic area. A patch might contain `terrain/1234_5678_GO218.ter` while a package has `terrain/1234_5678_BI16.ter` — both covering DSF region `+45+011`. Filename-based merging cannot detect this overlap.

The GeoIndex tracks which regions are owned by patches, and FUSE searches patch sources first for any file in such a region. The patch's DSF wins by name (the union index sorts patches before packages), so X-Plane loads the patch's mesh and follows its `.ter` references; the package's `.ter` files for that region are no longer referenced. A file the patch does not have still comes from a package: a `.ter` referenced from a neighbouring package's DSF across the boundary, for example, is served from that package, and its texture is generated.

The first version hid every package file in a patched region and generated no texture there. Live testing at LFMN broke cross-region references (a non-patched DSF using `_sea.ter` terrain in a patched region), and once packages could fill gaps, the boundary `.ter` files they served referenced textures the generation gate refused, which X-Plane reported as "could not locate image file for terrain". The two fixes of the same day (67c625cc, 4eddc2a2, released in 0.3.1) gave the region this patch-first, package-fallback resolution and removed the gate on generation.

---

## Architecture

### Data Flow

```
Startup:
  MountManager
    └── build OrthoUnionIndex (patches + packages)
    └── scan patch sources for DSF regions
    └── geo_index.populate::<PatchCoverage>(regions)
    └── pass Arc<GeoIndex> to FUSE, prewarm, prefetch

FUSE lookup (e.g., terrain/1234_5678_GO218.ter), resolve_lazy_geo():
  Fuse3OrthoUnionFS
    ├── is_geo_filtered("1234_5678_GO218.ter")?
    │   └── parse filename → DsfRegion(+45, +011)
    │   └── geo_index.contains::<PatchCoverage>(region) → true
    │
    ├── Yes (patched region):
    │   └── resolve_lazy_filtered(path, |source| source.is_patch())
    │   └── not in any patch → resolve_lazy(path): packages fill the gap
    │
    └── No (normal region):
        └── resolve_lazy(path)
        └── serves file from any source (normal priority)

FUSE lookup (.dds), any region:
  ├── resolve_lazy_geo() finds a real .dds (patch first) → served from disk
  ├── a .png of the same name resolves → ENOENT, X-Plane uses the mask (#68)
  └── otherwise, a name that parses as a tile → virtual DDS, generated on demand
```

### Component Responsibilities

```
GeoIndex                          OrthoUnionIndex
──────────────                    ──────────────────
"Is +45+011 patched?"             "Where is GO218.ter on disk?"
contains::<PatchCoverage>()       resolve_lazy_filtered(predicate)
                    \               /
                     \             /
                      ↓           ↓
               FUSE (composition)
               ──────────────────
               is_geo_filtered() → GeoIndex
               resolve_lazy_geo() → OrthoUnionIndex
```

### Prewarm and Prefetch

Both systems query GeoIndex independently to skip patched regions:

```rust
// Before submitting tiles for generation:
if geo_index.contains::<PatchCoverage>(&DsfRegion::new(lat, lon)) {
    // Skip — patch provides its own textures
}
```

This keeps prefetch from generating textures for a region whose DSF and terrain come from a patch. Textures there are generated only on demand, when X-Plane asks for one no source holds.

---

## Patch Directory Structure

Patches live in `patches.directory`, default `paths::patches_dir()` (`~/.local/share/xearthlayer/patches` on Linux, `~/Library/Application Support/XEarthLayer/patches` on macOS; see [directory-layout.md](../directory-layout.md)). Each subfolder is an Ortho4XP tile output:

```
~/.local/share/xearthlayer/patches/
├── A_KDEN_Mesh/                        # 'A' prefix → highest priority
│   ├── Earth nav data/
│   │   └── +30-110/
│   │       └── +39-105.dsf             # Custom mesh for KDEN area
│   ├── terrain/
│   │   ├── 24800_13648_USA_216.ter
│   │   └── ...
│   └── textures/
│       ├── 24800_13648_USA_216.dds     # Pre-built textures (optional)
│       └── ...
│
└── B_KLAX_Mesh/                        # 'B' prefix → second priority
    ├── Earth nav data/
    │   └── +30-120/
    │       └── +33-119.dsf
    ├── terrain/
    │   └── ...
    └── textures/
        └── ...                          # Pre-built textures (optional)
```

### Key Requirements

- **DSF files are mandatory** — they define which 1x1 regions the patch covers. `patches validate` (`PatchDiscovery::validate_patch`) requires `Earth nav data/` and at least one DSF; `terrain/` and `textures/` are counted but optional.
- **Textures are optional** — a texture the patch holds is served from the patch; any other is generated on demand with the configured provider.
- **Folder naming controls priority** — alphabetical ordering determines which patch wins when multiple patches cover the same file. Prefix with `A_`, `B_`, etc.

---

## GeoIndex Integration

### Population

During startup, `MountManager` scans patch sources for DSF files using `extract_dsf_regions()`:

```rust
for source in index.sources() {
    if source.is_patch() {
        for (lat, lon) in extract_dsf_regions(&source.source_path) {
            entries.push((
                DsfRegion::new(lat, lon),
                PatchCoverage { patch_name: source.display_name.clone() },
            ));
        }
    }
}
geo_index.populate(entries);  // Atomic bulk load
```

### Query Pattern

All consumers use the same pattern:

```rust
geo_index.contains::<PatchCoverage>(&DsfRegion::new(lat, lon))
```

This returns `true` if any patch provides a DSF file covering the given 1x1 region.

---

## Configuration

```ini
[patches]
; Enable/disable patches functionality (default: true)
enabled = true

; Directory containing patch tiles
; (default: paths::patches_dir(), ~/.local/share/xearthlayer/patches on Linux,
; ~/Library/Application Support/XEarthLayer/patches on macOS)
directory =
```

---

## Limitations

### No Prefetch of Patch Textures

A texture a patch lacks is generated when X-Plane asks for it, never ahead of time: prefetch and prewarm skip patched regions. A texture the patch holds is served as it is and never regenerated. Prefetch of patch textures and seam handling are described, not built, in [Airport Scenery Integration](airport-scenery-integration.md).

### Region Granularity

Ownership is tracked at 1x1 DSF region granularity. If a patch provides a DSF for region `+45+011`, patch sources come first for every file in that entire 1x1 region, and prefetch skips all of it, even if the patch only covers a small airport area within the region. This is consistent with how X-Plane's scenery system works (DSF files are 1x1).

### No Hot Reload

Patches are scanned at startup only. Adding or removing patches requires restarting XEL.

---

## Related Documents

| Document | Description |
|----------|-------------|
| [GeoIndex Design](geo-index-design.md) | Thread-safe geospatial reference database |
| [Airport Scenery Integration](airport-scenery-integration.md) | Partly implemented (0.3.1): textures a patch lacks are generated on demand; prefetch, prewarm and seam handling are not |
| [Consolidated Mounting](consolidated-mounting-design.md) | Single FUSE mount architecture |

---

## Revision History

| Date | Change |
|------|--------|
| 2026-02-17 | Initial document — describes BYOS patch model with GeoIndex region ownership (#51) |
| 2027-01-01 | Brought up to the code: patches first with packages filling gaps, textures a patch lacks generated on demand (67c625cc, 4eddc2a2, #51, 0.3.1), water-mask guard (#68), platform default directories |
