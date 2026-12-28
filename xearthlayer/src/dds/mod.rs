//! DDS (DirectX Surface) texture encoding for X-Plane compatibility.
//!
//! This module provides functionality to encode RGBA images into DDS format
//! with BC1 (DXT1) compression and mipmap generation.
//!
//! # Features
//!
//! - **BC1/DXT1 Compression**: 4:1 compression for RGB(A) textures
//! - **Mipmap Generation**: Automatic mipmap chain creation with box filtering
//! - **Flexible API**: Support for custom mipmap chains and various configurations
//!
//! # Example
//!
//! ```no_run
//! use xearthlayer::dds::{DdsEncoder, DdsFormat};
//! use image::RgbaImage;
//!
//! // Create a test image
//! let image = RgbaImage::new(256, 256);
//!
//! // Encode to BC1 with mipmaps
//! let encoder = DdsEncoder::new(DdsFormat::BC1);
//! let dds_data = encoder.encode(image).unwrap();
//!
//! // Save to file
//! std::fs::write("output.dds", dds_data).unwrap();
//! ```
//!
//! # Format Details
//!
//! ## BC1 (DXT1)
//!
//! - Block size: 8 bytes per 4×4 pixels (0.5 bytes per pixel)
//! - Color: Two RGB565 endpoints + 2-bit indices
//! - Alpha: 1-bit or none
//! - Best for: Opaque textures, simple transparency
//!
//! ## Other formats
//!
//! Every encoder interface takes a [`DdsFormat`], the extension point for
//! future formats, but only BC1 is implemented: any other format is rejected
//! with [`DdsError::UnsupportedFormat`] (see [`DdsFormat`]). BC3 (DXT5) was
//! retired in #395.
//!
//! # File geometry
//!
//! [`layout`] owns the arithmetic of a DDS file: the header length, the bytes
//! of a level, the levels of a full chain and the length of a file. Every
//! site that sizes a DDS takes its numbers from there.
//!
//! # Performance
//!
//! The default ISPC SIMD encoder compresses a 4096×4096 image with its full
//! 13-level mipmap chain significantly faster than the pure-Rust fallback, using AVX2/SSE4
//! SIMD instructions to process multiple blocks simultaneously.
//!
//! Two backend models:
//!
//! [`ImageCompressor`] — single-level compression (caller manages mipmap iteration):
//! - [`IspcCompressor`] — SIMD-optimized (default, recommended)
//! - [`SoftwareCompressor`] — Pure-Rust fallback
//!
//! [`compress_level_into`] pads a level of any size to whole blocks and
//! compresses it with a given [`ImageCompressor`] straight into a slice of
//! the level's exact size: the per-level entry point used by [`DdsEncoder`],
//! which writes a whole file into one buffer allocated at its size, and by
//! night lighting, which names [`IspcCompressor`]. [`compress_level`] is the
//! same into a buffer of its own.
//!
//! A GPU unit ([`gpu_channel`]), the full pipeline of a tile: its worker
//! builds the mip chain and compresses every level of a tile sent through
//! its [`GpuEncoderChannel`](gpu_channel::GpuEncoderChannel). Which unit
//! encodes a tile is the compute scheduler's decision ([`compute`]), and
//! the session's units, with their scheduler, are held by their registry
//! ([`units`]), which `DdsEncoder` is given
//! ([`DdsEncoder::with_scheduler`]). The dependency points one way:
//! [`units`] names [`gpu_channel`] and [`compute`], [`gpu_channel`] names
//! [`compute`]'s load and routing types, and [`compute`] names neither;
//! a tile's lane ([`GpuLane`]) is below them all.
//!
//! A GPU may leave a tile to the CPU instead of encoding it
//! ([`gpu_channel::TileEnd::Cpu`]): when its worker has failed (#420,
//! health in [`gpu_health`]), or when the tile waited past the worker's
//! deadline. [`DdsEncoder`] then encodes the image with its
//! [`ImageCompressor`] through the same in-place loop, so the file is byte
//! for byte that compressor's. A tile the GPU took and failed has no image
//! left ([`gpu_channel::TileEnd::Rebuild`], #531): the encode port builds
//! it again on the CPU from the chunks it kept, the same bytes.
//!
//! # Compatibility
//!
//! Generated DDS files are compatible with:
//! - X-Plane flight simulator
//! - DirectX 9+ texture loaders
//! - OpenGL texture compression extensions
//! - Most DDS viewing/editing tools

pub(crate) mod bc1;
pub mod calibration;
pub(crate) mod chunk_row;
mod compressor;
pub mod compute;
mod conversion;
mod encoder;
#[cfg(test)]
// The ignored GPU tests' way to a real GPU: the support the hardware suites
// under `tests/` use to select an adapter, compiled here from the same
// source, so the crate's tests and the suites select it in one way. (Kept
// inside the attributes: rustfmt sorts the modules and would leave a
// comment above them behind.)
#[path = "../../tests/support/gpu_adapter.rs"]
pub(crate) mod gpu_adapter;
mod gpu_bc1;
pub mod gpu_channel;
pub mod gpu_health;
mod gpu_mips;
pub mod gpu_stats;
pub mod gpu_timestamps;
#[cfg(test)]
// The ignored GPU tests' way to a real GPU unit: the support the hardware
// suites under `tests/` use to start one, compiled here from the same
// source (`gpu_adapter` is its sibling), so the crate's tests and the
// suites start a unit in one way.
#[path = "../../tests/support/gpu_unit.rs"]
pub(crate) mod gpu_unit;
pub mod gpu_upload;
mod header;
mod lane;
pub mod layout;
mod mipmap;
mod types;
pub mod units;

// Public API
pub use chunk_row::{
    assemble_canvas, AssembledCanvas, BuiltTile, CanvasAssembly, CanvasHelper, CanvasOutcome,
    ChunkRowBuild, ChunkRowHelper, ChunkRowOutcome, ChunkRowSource, CHUNK_ROWS, CHUNK_ROW_LEN,
    CHUNK_ROW_LEVELS, TILE_PIXELS,
};
pub use compressor::{
    compress_level, compress_level_into, create_gpu_device, default_compressor, ImageCompressor,
    IspcCompressor, SoftwareCompressor,
};
pub use encoder::DdsEncoder;
pub use gpu_bc1::Bc1Kernel;
pub use lane::GpuLane;
pub use types::{DdsError, DdsFormat, DdsHeader};

// Public for the integration tests (`tests/gpu_*.rs`), which compare the GPU
// chain against the CPU one; production reaches them inside `dds` only.
pub use mipmap::{MipFilter, MipmapGenerator, MipmapStream};
