# XEarthLayer Package Publisher Design

This document describes the design of the XEarthLayer Package Publisher component.

## Overview

The Package Publisher creates distributable XEarthLayer Scenery Packages from Ortho4XP output, manages versioning, and maintains the package library index. It enables anyone to create and host their own scenery libraries.

## Responsibilities

1. **Initialize** a new package repository
2. **Process** Ortho4XP output into regional packages
3. **Create** package archives with proper structure
4. **Split** large archives into downloadable parts
5. **Generate** checksums and metadata files
6. **Manage** library index (add, update, remove packages)
7. **Version** packages with semantic versioning
8. **Delete** a package the library no longer offers

## Architecture

```
┌─────────────────────────────────────────────────────────────────┐
│                      Package Publisher                           │
├─────────────────────────────────────────────────────────────────┤
│                                                                  │
│  ┌──────────────┐  ┌──────────────┐  ┌──────────────────────┐  │
│  │  Repository  │  │   Ortho4XP   │  │      Archive         │  │
│  │  Manager     │  │   Processor  │  │      Builder         │  │
│  │              │  │              │  │                      │  │
│  │ Init repo    │  │ Parse output │  │ Create tar.gz        │  │
│  │ Track state  │  │ Filter files │  │ Split into parts     │  │
│  │ Generations  │  │ Organize     │  │ Generate checksums   │  │
│  └──────────────┘  └──────────────┘  └──────────────────────┘  │
│                                                                  │
│  ┌──────────────┐  ┌──────────────┐  ┌──────────────────────┐  │
│  │   Metadata   │  │   Library    │  │      Version         │  │
│  │   Generator  │  │   Index      │  │      Manager         │  │
│  │              │  │              │  │                      │  │
│  │ Package meta │  │ Add/remove   │  │ Semver handling      │  │
│  │ Checksums    │  │ Update refs  │  │ Sequence numbers     │  │
│  │ URLs         │  │ Publish      │  │                      │  │
│  └──────────────┘  └──────────────┘  └──────────────────────┘  │
│                                                                  │
│  ┌──────────────────────────────────────────────────────────┐  │
│  │               Zoom Level Dedupe Module                    │  │
│  │                                                           │  │
│  │ Detector: Find overlapping tiles across zoom levels      │  │
│  │ Resolver: Apply priority-based removal (highest/lowest)  │  │
│  │ Gap Analysis: Find incomplete coverage, export to O4XP   │  │
│  └──────────────────────────────────────────────────────────┘  │
│                                                                  │
│  ┌──────────────────────────────────────────────────────────┐  │
│  │                    Deletion Module                        │  │
│  │                                                           │  │
│  │ plan_deletion:    Pure. What would go, and how much.     │  │
│  │ execute_deletion: Acts on a plan, index entry first.     │  │
│  │ Never touches assets already uploaded to a host.         │  │
│  └──────────────────────────────────────────────────────────┘  │
│                                                                  │
└─────────────────────────────────────────────────────────────────┘
```

## Repository Structure

A Publisher repository is a local directory holding one or more **library
generations** (#333). Each generation is a complete scenery world in its own
folder: its library index, region metadata, coverage map, package working
directories and archives. The marker records which generation is current, and
every command works in it unless `--library <gen>` names another.

```
xearthlayer-packages/
├── .xearthlayer-repo                    # Repository marker (format 2.0.0)
├── staging/                             # Work area shared by every generation
├── v1/                                  # Library generation v1
│   ├── xearthlayer_package_library.txt  # Library index
│   ├── region_metadata.json
│   ├── coverage.png, coverage.geojson
│   ├── packages/                        # Package working directories
│   │   ├── zzXEL_na_ortho/
│   │   │   ├── xearthlayer_scenery_package.txt
│   │   │   ├── Earth nav data/
│   │   │   ├── terrain/
│   │   │   └── textures/
│   │   └── yzXEL_na_overlay/
│   └── dist/                            # Published archives
│       └── na/                          # Region subdirectory
│           └── ortho/                   # Type subdirectory
│               ├── zzXEL_na_ortho-1.0.0.tar.gz.aa
│               └── ...
└── v2/                                  # Library generation v2, same shape
```

**Why generations.** A published library URL must never change meaning.
Replacing a library's packages with a rebuilt world hands it to every client
reading that URL, including releases that cannot use it: pre-0.5 clients reading
the night-lit rebuild get missing resource warnings in X-Plane at best. So a new
world is a new generation, published at its own URL. The generation versions
the library's contents; the index format, `spec_version`, is unchanged. Release
tags need no generation: each package's version is in its tag, and semver keeps
generations apart. Working folders live per generation, so a later rebuild can
reuse a region code, and a patch release to an older world stays possible.

**Repositories from before generations** (format 1.x) kept the library at the
root. `upgrade --root-as v1` copies the root index, region metadata and coverage
map into `v1/` and moves in the working folders the index lists. The root files
stay, frozen: clients from before generations read them, so nothing in format
2.0.0 writes them. `Repository::open` refuses a 1.x repository with
`UpgradeRequired`, so no other command can touch one. `library import <gen>
--from <dir>` adds a generation from library files kept elsewhere, such as another
branch. Both are in `xearthlayer-publisher/src/generation.rs` and copy before
they move, plan before they change anything (so `--dry-run` and a real run
agree), and refuse a move onto an existing folder.

### Repository Marker

`.xearthlayer-repo` contains repository metadata, the current generation, and
optional configuration:

```
XEARTHLAYER PACKAGE REPOSITORY
2.0.0
2025-12-20T10:00:00Z
current v1

[config]
part_size = 1073741824
```

Rewriting the marker (`library use`, `upgrade`) replaces the header lines only
and keeps every section after them.

The `[config]` section is optional and stores repository-wide settings.
`init` writes it only when `--part-size` is not the default (the example is
`init --part-size 1G`):

| Key | Description | Default |
|-----|-------------|---------|
| `part_size` | Archive split size in bytes | 524288000 (500 MiB, `DEFAULT_PART_SIZE`) |

A part size is from 10 MiB to 2 GiB (`MIN_PART_SIZE`, `MAX_PART_SIZE`).
`parse_size` (`config.rs`) reads a number of bytes, or a number followed by
`K`, `M` or `G` in either case, in multiples of 1024: `500M`, `1G`. A trailing
`B`, as in `500MB`, is refused.

## Workflow

### 1. Initialize Repository

Create a new package repository:

```bash
xearthlayer-publish init /path/to/repo

# Or in current directory
xearthlayer-publish init .
```

Creates:
- `.xearthlayer-repo` marker, format 2.0.0, current generation `v1`
- `v1/` with an empty `xearthlayer_package_library.txt`, a `region_metadata.json`
  stub, and `packages/` and `dist/` directories
- `staging/`, the shared work area

### 2. Process Ortho4XP Output

Import Ortho4XP tiles into a regional package:

```bash
xearthlayer-publish add \
  --source /path/to/Ortho4XP/Tiles \
  --region na \
  --type ortho \
  --version 1.0.0
```

Processing steps:

1. **Scan source**: Find the tile directories (a folder named for a tile,
   such as `zOrtho4XP_+37-118`, holding at least one DSF; other folders are
   passed over, and no tile at all is an error)
2. **Filter files**:
   - Copy: DSF files (7z-compressed), `terrain/*.ter`, `textures/*.png`
     (water masks) and the tile's night recipe
   - Skip: DDS textures (XEarthLayer generates these)
3. **Organize**: Place files in correct package structure
4. **Generate metadata**: Create `xearthlayer_scenery_package.txt` (without URLs yet)

### 3. Build Archives

Create distributable archives:

```bash
xearthlayer-publish build --region na --type ortho
```

Steps, in one pass and in process (no `tar` or `split` binary, #274):

1. Archive the package directory as `tar.gz`, entries in sorted order
2. Stream the archive straight into parts of `part_size` bytes, named
   `.aa`, `.ab`, ... exactly as `split -b` would cut them
3. Hash each part with SHA-256 as it is written, so no part is read back
4. Store the parts in `dist/`

The same tree always produces the same parts and checksums: entries are
sorted and the gzip header carries no timestamp. File modification times
are kept as `tar` keeps them, because the runtime's ortho union index
invalidates its cache by mtime.

### 4. Configure URLs

Set download URLs for the package:

```bash
xearthlayer-publish urls \
  --region na \
  --type ortho \
  --base-url https://dl.example.com/packages/na/ortho/
```

Updates metadata file with actual download URLs.

### 5. Publish

Finalize and update library index:

```bash
xearthlayer-publish release \
  --region na \
  --type ortho \
  --metadata-url https://dl.example.com/packages/na/ortho/xearthlayer_scenery_package.txt
```

`release` releases one package (`release.rs` `release_package`):

1. Validate the region code
2. Check the package's metadata for release (`ValidationContext::Release`):
   at least one part, and every part has a checksum and a URL
3. Validate the metadata URL (`validate_url`)
4. Add or update the package's entry in `xearthlayer_package_library.txt`,
   with the SHA-256 of the metadata file (`LibraryManager::add_or_update`)
5. Save the index, which increments the sequence number and sets the
   publication time (`LibraryManager::save`)
6. Record the sizes (below)

Nothing else marks the repository as published.

`release` also measures the package and records the result in
`region_metadata.json`, under the region's `size.ortho` or `size.overlay` block:
`download_bytes` from the archive parts in `dist/` and `installed_bytes` from
the package working directory. That file is edited as JSON rather than through
a typed model, so fields the publisher does not model, including the ones the
website reads, survive the write.

Updating the library index is the release. A size that cannot be measured, or a
metadata file that is missing or has no entry for the region, is reported as a
warning on an otherwise successful release rather than an error. An error here
would invite a retry, and a second `release` bumps the library sequence again
for a release that already happened.

### 6. Upload (Manual)

The Publisher creates files but doesn't upload. User uploads:

```bash
# Example using rclone
rclone sync v1/dist/ remote:bucket/packages/

# Or rsync
rsync -avz v1/dist/ user@server:/var/www/packages/

# Or any other method
```

### 7. Delete

Retire a package that the library should no longer offer:

```bash
xearthlayer-publish delete --region na --dry-run   # plan only
xearthlayer-publish delete --region na             # both package types
```

Inspection is split from action. `plan_deletion` is pure: it resolves the
library entry, the package working directory and the dist directory, sums their
apparent size, and changes nothing. `execute_deletion` acts on that plan. A dry
run is the inspection on its own, which is what makes it impossible for the
preview to describe something different from what the real run does.

Three behaviours are deliberate:

- **The index entry is removed first.** If a directory removal then fails, the
  package is already unadvertised, which is the safe half to have completed:
  nobody is offered a package whose archives are being removed underneath them.
- **A region with nothing to delete is an error.** No index entry, no package
  directory and no archives almost always means a mistyped region code. A
  package that was built but never released is not an error, since reclaiming
  its archives is one of the reasons the command exists. Omitting `--type`
  tolerates a region that has only one of the two package types and reports the
  other as skipped.
- **Assets already uploaded to a hosting provider are never touched.** The
  publisher has no model of the hosting, and those files must outlive the index
  entry while users are still installing from them. Taking them down is a
  separate, manual step.

A region code containing a path separator is rejected before any path is built
from it. Both directory paths are formed by joining the region into a path that
is eventually handed to a recursive delete, and a region code is a directory
name under Custom Scenery, so no legitimate code contains a separator.

## Ortho4XP Processing Details

### Input Structure (Ortho4XP Output)

```
Tiles/
├── +37-118/
│   ├── Earth nav data/
│   │   └── +37-118.dsf
│   ├── terrain/
│   │   ├── 25264_10912_BI16.ter
│   │   └── ...
│   └── textures/
│       ├── 25264_10912_BI16.dds      # REMOVED (orthophoto)
│       ├── 25264_10912_ZL16.png      # KEPT (water mask)
│       └── ...
└── +37-119/
    └── ...
```

### Output Structure (XEarthLayer Package)

```
zzXEL_na_ortho/
├── xearthlayer_scenery_package.txt
├── Earth nav data/
│   └── +30-120/
│       ├── +37-118.dsf
│       └── +37-119.dsf
├── terrain/
│   ├── 25264_10912_BI16.ter
│   └── ...
└── textures/
    ├── 25264_10912_ZL16.png
    └── ...
```

### File Filtering Rules

| File Type | Action | Reason |
|-----------|--------|--------|
| `*.dsf` | Keep, compressed | Terrain mesh, written as a single-entry 7z container (see DSF Compression) |
| `*.ter` | Keep | Terrain definitions |
| `textures/*.png` | Keep | Water masks. Every PNG under a tile's `textures/` is a mask, named `{x}_{y}_ZL{n}.png` with nothing marking it as a mask, so the processor matches on the extension and keeps all of them |
| `*.dds` | Skip (counted as `DDS skipped`) | Generated on-demand |
| `yOrtho4XP_Night/<block>/<tile>.oxn` | Keep | Night recipes (see Night Recipes) |

Nothing else is copied: a file of any other type in the tile folder is left
behind. The source is read only; a skipped file is not deleted.

### Night Recipes

The processor also carries OXO night recipes from `yOrtho4XP_Night/<block>/<tile>.oxn` beside the tile folders into the package at `night/<block>/<tile>.oxn`, where `<tile>` is the Ortho4XP tile name (`+37-118`) and `<block>` its 10 degree block (`+30-120`). It checks only the `OXN1` magic, because the publisher does not link the runtime; XEL validates the rest. A recipe of another version, or one with no matching tile, is not copied; the processor records a warning in its `ProcessSummary`, which `add` does not print today. A source without the night tree publishes exactly as before. See [night-lighting-design.md](night-lighting-design.md).

### DSF Compression

`DsfCompressor` (`xearthlayer-publisher/src/dsf_compress.rs`) writes each DSF as a 7z archive with one entry named after the file, using LZMA with a 16 MiB dictionary and a plain header. That is the profile of Laminar's own Global Scenery DSF files, and X-Plane has decoded it natively since version 10. The dictionary size is chosen for the consumer rather than the producer: X-Plane allocates the dictionary for every DSF it decodes, so matching Laminar keeps packages inside a memory budget the sim already carries.

Both processors queue their DSF copies and hand the list to `compress_dsf_files`, which runs the batch across rayon's pool because LZMA at this dictionary size is CPU bound and a region holds around two thousand files. A source that already begins with the 7z signature is copied unchanged, so processing a directory twice is a no-op. `ProcessSummary` reports raw and stored bytes, which `publish add` prints as a percentage.

The tar.gz archive around the package is unchanged. Once the DSF files are compressed, only the water masks remain compressible, and moving the container to zstd was measured at 1.1% of download, which did not justify a format change.

### Region Assignment

`add --region` decides the region. `scan` only suggests one, a continent from
the tiles' positions (`region.rs` `SuggestedRegion`, printed as `AFR`, `ANT`,
`ASIA`, `AUS`, `EUR`, `NA` or `SA`), using these boxes:

| Region | Latitude Range | Longitude Range |
|--------|---------------|-----------------|
| Africa | -35 to 37 | -18 to 52 |
| Antarctica | -90 to -60 | -180 to 180 |
| Asia | 0 to 80 | 52 to 180, -180 to -170 |
| Australia | -50 to 0 | 110 to 180 |
| Europe | 35 to 72 | -25 to 52 |
| North America | 15 to 85 | -170 to -50 |
| South America | -60 to 15 | -90 to -30 |

Boundaries are approximate and overlap. When the tiles fall in more than one
box, `scan` lists them all and suggests processing them separately. Published
region codes follow `<CONTINENT>-<TERRITORIES>` (see
[Selecting Packages by Region Code](../package-management.md#selecting-packages-by-region-code));
the single-segment codes in this document's examples are accepted too.

## Version Management

### Package Versioning

Each package has independent semantic version:

- **Major**: Breaking changes (rare for scenery)
- **Minor**: New tiles added to region
- **Patch**: Tile corrections, metadata fixes

```bash
# Bump version when adding tiles
xearthlayer-publish version --region na --type ortho --bump minor

# Or set explicitly
xearthlayer-publish version --region na --type ortho --set 2.0.0
```

### Library Sequence

The library index has a sequence number that increments with every save of
the index (`release`, and `delete` when it removes an entry):

```
Sequence: 1 → 2 → 3 → ...
```

No client reads it: the package manager compares each package's version.

## CLI Interface

### Commands

From `xearthlayer-publish/src/args.rs`. `--type` is `ortho` or `overlay`,
default `ortho` wherever it is optional. `--repo` and the positional
`<repo_path>` default to the current directory. The global
`--library <gen>`, before or after the command, runs it in that library
generation instead of the current one.

```bash
# Initialize repository (part size default 500M)
xearthlayer-publish init [<path>] [--part-size <size>]

# Scan Ortho4XP output and report tiles, a suggested region and zoom overlaps
xearthlayer-publish scan --source <ortho4xp_tiles_path> [--type <ortho|overlay>]

# Add Ortho4XP output to a package
xearthlayer-publish add \
  --source <ortho4xp_tiles_path> \
  --region <region_code> \
  [--type <ortho|overlay>] \
  [--version <semver>] \
  [--dedupe] [--priority <highest|lowest|zl##>] \
  [--repo <path>]

# List packages in repository
xearthlayer-publish list [<repo_path>] [-v|--verbose]

# Build archives for a package
xearthlayer-publish build \
  --region <region_code> \
  [--type <ortho|overlay>] \
  [--dedupe] [--priority <highest|lowest|zl##>] \
  [--repo <path>]

# Set download URLs (--verify downloads each part and checks its SHA-256)
xearthlayer-publish urls \
  --region <region_code> \
  [--type <ortho|overlay>] \
  --base-url <url> \
  [--verify] \
  [--repo <path>]

# Bump or set version
xearthlayer-publish version \
  --region <region_code> \
  [--type <ortho|overlay>] \
  <--bump major|minor|patch | --set <version>> \
  [--repo <path>]

# Release one package to the library index
xearthlayer-publish release \
  --region <region_code> \
  [--type <ortho|overlay>] \
  --metadata-url <url> \
  [--repo <path>]

# Show package release status
xearthlayer-publish status \
  [--region <region_code>] \
  [--type <ortho|overlay>] \
  [<repo_path>]

# Check that the generation's packages/ and dist/ directories exist
xearthlayer-publish validate [<repo_path>]

# Draw the coverage map (PNG, or GeoJSON with --geojson)
xearthlayer-publish coverage \
  [-o|--output <file>] \
  [--width <px>] [--height <px>] \
  [--dark] [--geojson] \
  [--metadata <region_metadata.json>] \
  [<repo_path>]

# Analyze coverage gaps (incomplete ZL18 coverage over ZL16)
xearthlayer-publish gaps \
  --region <region_code> \
  [--type <ortho|overlay>] \
  [--tile <lat,lon>] \
  [--report <file>] \
  [--report-format <text|json|ortho4xp|summary>] \
  [--repo <path>]

# Remove overlapping zoom level tiles
xearthlayer-publish dedupe \
  --region <region_code> \
  [--type <ortho|overlay>] \
  [--priority <highest|lowest|zl##>] \
  [--tile <lat,lon>] \
  [--dry-run] \
  [--report <file>] \
  [--report-format <text|json>] \
  [--repo <path>]

# Delete a package: index entry, working directory and archives
# (both types when --type is left out)
xearthlayer-publish delete \
  --region <region_code> \
  [--type <ortho|overlay>] \
  [--dry-run] \
  [--yes] \
  [--repo <path>]

# Upgrade a format 1.x repository to library generations
xearthlayer-publish upgrade --root-as <gen> [--dry-run] [--repo <path>]

# Library generations (#333)
xearthlayer-publish library list [--repo <path>]
xearthlayer-publish library new <gen> [--repo <path>]
xearthlayer-publish library use <gen> [--repo <path>]
xearthlayer-publish library import <gen> --from <dir> [--dry-run] [--repo <path>]
```

### CLI Architecture

The CLI is implemented using the **Command Pattern** with **trait-based dependency injection** for testability and maintainability.

#### Module Structure

```
xearthlayer-publish/src/
├── main.rs       # Binary entry point and command dispatch
├── traits.rs     # Core interfaces (Output, Prompt, PublisherService, CommandHandler)
├── services.rs   # Concrete implementations wrapping xearthlayer-publisher
├── args.rs       # CLI argument types and parsing (clap-derived)
├── handlers.rs   # Command handlers implementing business logic
├── output.rs     # Shared output formatting utilities
├── error.rs      # CliError
└── tests.rs      # Handler tests with mock implementations
```

The binary was split out of `xearthlayer-cli` in #284 so the runtime does not
link the publishing dependencies. See
[Publisher Separation](publisher-separation-design.md).

#### Core Traits

```rust
/// Abstracts console output for testable handlers
pub trait Output: Send + Sync {
    fn println(&self, message: &str);
    fn print(&self, message: &str);
    fn newline(&self);
    fn header(&self, title: &str);
    fn indented(&self, message: &str);
}

/// Abstracts asking the user to confirm an irreversible action.
///
/// Separate from `Output`, which is output only. Keeping confirmation behind
/// its own trait means a handler that deletes data can be tested without a
/// terminal, and a test can assert that declining deletes nothing.
pub trait Prompt: Send + Sync {
    fn confirm(&self, question: &str) -> Result<bool, CliError>;
}

/// Abstracts all publisher operations
pub trait PublisherService: Send + Sync {
    fn init_repository(&self, path: &Path) -> Result<Box<dyn RepositoryOperations>, CliError>;
    fn open_repository(&self, path: &Path) -> Result<Box<dyn RepositoryOperations>, CliError>;
    fn scan_scenery(&self, source: &Path) -> Result<SceneryScanResult, CliError>;
    fn process_tiles(...) -> Result<ProcessSummary, CliError>;
    // ... other operations
}

/// Each command handler implements this trait
pub trait CommandHandler {
    type Args;
    fn execute(args: Self::Args, ctx: &CommandContext<'_>) -> Result<(), CliError>;
}
```

#### Design Benefits

| Benefit | Description |
|---------|-------------|
| **Single Responsibility** | Each handler owns one command's logic |
| **Dependency Injection** | Handlers depend only on trait interfaces |
| **Testability** | Handlers can be tested with mock implementations |
| **Extensibility** | Adding commands means adding a handler |
| **Consistent Interface** | CommandHandler trait enforces uniform API |

#### Testing Example

```rust
// Production usage
let output = ConsoleOutput::new();
let publisher = DefaultPublisherService::new();
let prompt = ConsolePrompt::new();
let ctx = CommandContext::new(&output, &publisher, &prompt);
InitHandler::execute(args, &ctx)?;

// Test usage with mocks
let output = MockOutput::new();
let publisher = MockPublisherService::new();
let prompt = MockPrompt::answering(false);
let ctx = CommandContext::new(&output, &publisher, &prompt);
InitHandler::execute(args, &ctx)?;
assert!(output.contains("Initialized"));
```

### Output Examples

From the handlers' print statements (`xearthlayer-publish/src/handlers.rs`,
`output.rs`); counts, sizes and paths are examples, and `...` marks lines left
out.

```
$ xearthlayer-publish add --source ~/Ortho4XP/Tiles --region na --type ortho --version 1.0.0
Processing Ortho4XP tiles output...
  Source: /home/user/Ortho4XP/Tiles
  Region: NA
  Type:   ortho
  Version: 1.0.0

Scanning...
Found 45 tiles

Processing into package...
Processing Summary
------------------
Tiles processed: 45
DSF files:       45
DSF compressed:  3.1 GB -> 1.2 GB (38%)
TER files:       12456
Mask files:      3120
DDS skipped:     12456

Generating metadata...

Package created successfully!
  Location: /home/user/scenery-repo/v1/packages/zzXEL_na_ortho
...

$ xearthlayer-publish build --region na --type ortho
Building archive for NA ortho...
  Part size: 500 MB

Archive created successfully!

  Archive: zzXEL_na_ortho-1.0.0.tar.gz
  Parts:   2
  Size:    812.4 MB

Archive parts:
  zzXEL_na_ortho-1.0.0.tar.gz.aa (500 MB)
  zzXEL_na_ortho-1.0.0.tar.gz.ab (312.4 MB)
...

$ xearthlayer-publish urls --region na --type ortho --base-url https://dl.example.com/na/ortho/
Configuring URLs for NA ortho...
  Base URL: https://dl.example.com/na/ortho/

Generated URLs:
  https://dl.example.com/na/ortho/zzXEL_na_ortho-1.0.0.tar.gz.aa
  https://dl.example.com/na/ortho/zzXEL_na_ortho-1.0.0.tar.gz.ab

URLs configured successfully!
...

$ xearthlayer-publish release --region na --type ortho --metadata-url https://dl.example.com/na/ortho/xearthlayer_scenery_package.txt
Releasing NA ortho to library index...

Package released successfully!

  Region:    NA
  Type:      ortho
  Version:   1.0.0
  Sequence:  1
  Download:  812.4 MB
  Installed: 2.3 GB
...
```

The archive parts are in `v1/dist/na/ortho/`.

## Package Release States

Each package in the repository has a release status that tracks its position in the publish workflow:

### Release Status

| Status | Description | Next Action |
|--------|-------------|-------------|
| `NotBuilt` | Package exists but no archive built | Run `build` command |
| `AwaitingUrls` | Archive built, parts have checksums but no URLs | Run `urls` command |
| `Ready` | URLs configured and verified, ready for release | Run `release` command |
| `Released` | Package is in the library index | Upload files to hosting |

### Status Detection

The status is determined automatically by examining package metadata:

1. **NotBuilt**: No parts defined in metadata (part count = 0)
2. **AwaitingUrls**: Parts exist but one or more has empty URL
3. **Ready**: All parts have URLs, package not in library index
4. **Released**: Package entry exists in library index

### Context-Aware Validation

Package metadata validation adapts to the release status:

- **Initial context**: Parts optional, URLs not required (post-processing)
- **AwaitingUrls context**: Parts required, URLs may be empty (post-build)
- **Release context**: Parts and URLs required (pre-release validation)

This separation of parsing (lenient) from validation (context-aware) enables the multi-phase workflow while ensuring only complete packages are published.

## Representational State

The Publisher maintains working state in the repository:

### Uncommitted Changes

After `add` or `version` but before `release`:
- Package directories are updated
- Metadata files reflect new state
- Library index is NOT updated yet

### Published State

After `release`:
- Library index updated with all changes
- Sequence number incremented
- Ready for upload

### Workflow Example

```
1. add --region na       → packages/zzXEL_na_ortho/ created
2. add --region eur      → packages/zzXEL_eur_ortho/ created
3. build --region na     → dist/na/ortho/zzXEL_na_ortho-*.tar.gz.* created
4. build --region eur    → dist/eur/ortho/zzXEL_eur_ortho-*.tar.gz.* created
5. urls --region na      → metadata updated
6. urls --region eur     → metadata updated
7. (manual upload of the parts and metadata files)
8. release --region na   → library index updated, seq++
9. release --region eur  → library index updated, seq++
10. (manual upload of the library index)
```

## Library Interface

There is no single publisher trait. `xearthlayer-publisher` exposes free
functions and types, re-exported from `lib.rs`:

- Repository: `Repository` (`init`, `open`, `create_generation`,
  `use_generation`, `generations`, `package_dir`, `dist_dir`), and the
  `generation` module's `upgrade` and `import`
- Processing: the `SceneryProcessor` trait (`scan`, `process`) with
  `Ortho4XPProcessor` and `OverlayProcessor`; `analyze_tiles` and
  `suggest_region` for `scan`'s suggestion
- Metadata: `generate_initial_metadata`, `read_metadata`, `write_metadata`,
  `bump_package_version`, `update_version`
- Release workflow (`release.rs`): `build_package`, `configure_urls`,
  `release_package`, `get_release_status`, `validate_repository`
- Deletion: `plan_deletion`, `execute_deletion`
- `LibraryManager` (the library index), and the `dedupe` and `coverage`
  modules

The binary's seam for its handlers and their tests is `PublisherService`
(`xearthlayer-publish/src/traits.rs`, above), which wraps these one method
each.

## Error Handling

### Source Validation

- A source path that does not exist or is not a directory is an error
- A folder that is not a tile (no tile name, or no DSF) is passed over without
  a warning; no tile at all is an error (`NoTilesFound`)
- Tiles are not checked against the region given to `add`; `scan`'s
  suggestion is the only hint

### Archive Building

- There is no disk space check before building
- Each part is hashed with SHA-256 as it is written and not read back

### URL Configuration

- `validate_url` (`urls.rs`) refuses an empty URL, one that does not start
  with `http://` or `https://`, and one containing a space; `http://` is
  accepted without a warning
- The number of URLs must equal the number of parts
- `urls --verify` downloads each part and compares its SHA-256 with the
  metadata, the only check against the hosted files. A part that fails is
  reported, and the URLs are written to the metadata all the same

### Release Validation

- The metadata must have at least one part, and every part a checksum and a
  URL (`ValidationContext::Release`); the metadata URL goes through
  `validate_url`
- Whether the archives exist is not checked

## Version Control Integration

While not required, Git integration is recommended:

```bash
cd ~/scenery-repo
git init
git add .
git commit -m "Initial repository"

# After changes
xearthlayer-publish release --region na --type ortho --metadata-url <url>
git add .
git commit -m "Release: NA ortho 1.0.0"
git push
```

Benefits:
- Track changes over time
- Collaborate with multiple contributors
- Rollback if needed
- History of what changed when

## Security Considerations

- `build`, `release` and `delete` check the region code before building a
  path from it (`xearthlayer_package::validate_region`: not empty, no path
  separator, not `.` or `..`); `add`, `urls`, `version`, `dedupe` and `gaps`
  do not
- Generate checksums for integrity, not security
- HTTPS recommended for download URLs (not enforced)
- No secrets stored in repository (URLs are public)

## Related Documentation

- **Zoom Level Overlap Management**: See `docs/dev/zoom-level-overlap-design.md` for detailed design of the dedupe module, gap analysis algorithm, and gap protection mechanisms.
