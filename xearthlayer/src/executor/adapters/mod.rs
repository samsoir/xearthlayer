//! Adapters for connecting executor traits to existing implementations.
//!
//! This module provides adapter types that bridge the executor's abstract traits
//! to the concrete implementations in other modules. This follows the Adapter
//! pattern, allowing the executor to work with existing code without modification.
//!
//! # Adapters
//!
//! - [`AsyncProviderAdapter`] - Adapts `AsyncProvider` to `ChunkProvider`
//! - `dds_encoder` - `TextureEncoderAsync` on `DdsEncoder` (the awaited encode)
//! - [`NullDiskCache`], [`NullDdsDiskCache`] - No-op disk caches (`run --no-cache`, tests)

mod dds_encoder;
mod disk_cache;
mod provider;

pub use disk_cache::{NullDdsDiskCache, NullDiskCache};
pub use provider::AsyncProviderAdapter;
