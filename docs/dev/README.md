# Developer Documentation

Technical documentation for XEarthLayer developers and contributors.

## Architecture

| Document | Description |
|----------|-------------|
| [Architecture](architecture.md) | **Start here**: the crates, each component and its design document, threading, memory, key files and crates |
| [Design Principles](design-principles.md) | SOLID principles, TDD approach, code guidelines |
| [Consolidated Mounting](consolidated-mounting-design.md) | Single FUSE mount for all ortho sources (v0.2.12+) |
| [Service-UI Decoupling](service-ui-decoupling-design.md) | **Draft**: the service as a daemon with a gRPC API and separate TUI (#140 to #147, v0.6.0) |

## Core Systems

| Document | Description |
|----------|-------------|
| [Job Executor Design](job-executor-design.md) | Job/task framework, daemon architecture, resource pools (v0.3.0+) |
| [Preflight Design](preflight-design.md) | Startup prerequisite registry, bootstrap context, adding a check (v0.5.0+) |
| [Configuration Design](configuration-design.md) | How `config.ini` is read, checked, written and upgraded; adding, retiring and moving settings |
| [FUSE Filesystem](fuse-filesystem.md) | Virtual filesystem, consolidated mounting, Direct I/O for DDS |
| [Coordinate System](coordinate-system.md) | Web Mercator projection, tile math, zoom levels |
| [DDS Implementation](dds-implementation.md) | BC1 texture compression (the only supported format), mipmap generation |
| [GPU Encoding](gpu-encoding-design.md) | wgpu compute shader encoding, channel worker, memory optimization |
| [Chunk-Row Build](chunk-row-build-design.md) | A tile's DDS built one chunk row at a time, helper threads on borrowed CPU permits (#449, #450, v0.5.2) |
| [Compute Scheduling](compute-scheduling-design.md) | Tiles routed between the CPU and several GPUs by measured finish time, `texture.compressor = auto`, the Processors pane (#475, v0.5.2) |
| [Night Lighting Design](night-lighting-design.md) | Lit textures generated from OXO night recipes and Laminar art, with road lights (implemented, from v0.5.0) |
| [GeoIndex Design](geo-index-design.md) | Geospatial reference database, patch region ownership |
| [Cache Design](cache-design.md) | Memory, DDS disk and chunk disk tiers, plus the lit disk tier; TinyLFU in memory, LRU on disk |
| [Cache Service Design](cache-service-design.md) | The proposal the cache layer was built from (implemented with changes: see Cache Design) |
| [Cache Integrity](cache-integrity-design.md) | Bounded reads, atomic writes and discard-on-reject, shared by every on-disk cache (#253) |
| [Cache Load Transition Ramp](cache-load-transition-ramp-design.md) | TransitionThrottle design for takeoff phase management |
| [Index Building Optimization](index-building-optimization.md) | OrthoUnionIndex caching and parallel scanning |
| [Imagery Downloads](imagery-download-design.md) | Chunk downloads and providers: retries, hedging, cancellation, the connect limit, HTTP/2, credentials kept out of logs, metrics (v0.5.2) |

## Package System

| Document | Description |
|----------|-------------|
| [Scenery Overview](scenery-overview.md) | The scenery package system at a glance: formats, manager, publisher |
| [Scenery Packages](scenery-packages.md) | File formats, naming conventions, metadata specs |
| [Package Manager Design](package-manager-design.md) | Download, install, update architecture (parallel downloads, retry) |
| [Package Publisher Design](package-publisher-design.md) | Build, archive, release pipeline |
| [Publisher Separation Design](publisher-separation-design.md) | Publishing in its own crates and binary, package format as a contract crate (#284) |
| [GitHub Releases Publishing](github-releases-publishing.md) | Multi-part upload workflow |
| [World Rebuild Runbook](world-rebuild-runbook.md) | The rebuild of every regional package as library generation v2 (completed for 0.5.0) |
| [Zoom Level Overlap](zoom-level-overlap-design.md) | Dedupe and gap analysis tools |

## Patches & Prefetch

| Document | Description |
|----------|-------------|
| [Scenery Patches](scenery-patches.md) | Bring-your-own-scenery patches with GeoIndex region ownership |
| [Airport Scenery Integration](airport-scenery-integration.md) | **Partly implemented** (0.3.1, #51): textures a patch lacks are generated on demand; prefetch of patch textures, seams and hot reload are not built |
| [Adaptive Prefetch Design](adaptive-prefetch-design.md) | Sliding prefetch box, region lifecycle, flight phases, frame-rate governor |
| [Prefetch V4](prefetch-v4-streaming-design.md) | **Proposed**: a streaming prefetch feeder driven by completions, replacing the coordinator's cycles (#488) |
| [GPU JPEG Decode](gpu-jpeg-decode-design.md) | **Not planned** (#489 closed): chunk decode on the GPU, kept for its spike findings |
| [X-Plane Scenery Loading Whitepaper](xplane-scenery-loading-whitepaper.md) | Research on X-Plane 12's scenery loading behaviour |
| [Prefetch Flight Test Plan](prefetch-flight-test-plan.md) | Flight test data and empirical findings |
| [Aircraft Telemetry Architecture](aircraft-telemetry-architecture.md) | X-Plane Web API telemetry integration (v0.4.0); the Scene Tracker it describes was removed in #204 |

## Debugging & Operations

| Document | Description |
|----------|-------------|
| [Debug Map](debug-map.md) | Live browser map for prefetch observability (`--features debug-map`) |
| [Memory Profiling](memory-profiling.md) | Heaptrack profiling guide for memory optimization |
| [Memory Telemetry](memory-telemetry.md) | Periodic in-process memory sampling for long-flight diagnosis (v0.4.7+) |
| [CI/CD Pipeline](cicd.md) | Build pipeline, merge strategy, release channels, platform tiers |
| [macOS Signing Runbook](macos-signing-runbook.md) | What signing needs: Developer ID certificate, notary key, release secrets, renewal, troubleshooting |
| [Application Release Runbook](app-release-runbook.md) | Release workflow, versioning, and troubleshooting |

## Root Cause Analysis

| Document | Description |
|----------|-------------|
| [Memory Cache Deadlock](rca-memory-cache-deadlock.md) | Investigation of async Mutex cache deadlock (2025-12-25) |

## Archive

Historical documents including superseded designs, completed implementation plans, and implemented specs are archived in [archive/](archive/), among them [Network Statistics](archive/network-stats.md), which described download metrics removed in v0.3.0.

## Module Dependencies

The crates, the library's modules and how they depend on each other are in
[Architecture](architecture.md) "Module dependencies". In short:
`xearthlayer-cli` (the `xearthlayer` binary) depends on the `xearthlayer`
library and on `xearthlayer-package`, the package format, which the library
uses too; `xearthlayer-publish` depends on `xearthlayer-publisher` and
`xearthlayer-package`; the runtime does not link the publisher
([Publisher Separation Design](publisher-separation-design.md)).

## Getting Started

```bash
# Clone and build
git clone https://github.com/samsoir/xearthlayer.git
cd xearthlayer
make init      # Installs toolchain components + git hooks
make verify

# Run tests
make test

# Generate docs
make doc-open
```

## Code Standards

- **TDD**: Write tests first
- **SOLID**: Use traits for abstraction, dependency injection
- **Coverage**: Maintain 80%+ test coverage
- **Formatting**: `make format` (the hook and CI run `make format-check`)
- **Linting**: `make lint` (clippy, warnings as errors)
- **Pre-commit hook**: Installed by `make init` (or `make setup-hooks`), runs `make pre-commit` automatically before each commit. Skips commits that stage no `.rs` or `.toml` file, `Cargo.lock` or `Makefile`. Bypass with `git commit --no-verify`.
