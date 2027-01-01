//! The executor's null disk caches: every read misses, every write is
//! dropped, no I/O (`run --no-cache`, #400, and test doubles).

use bytes::Bytes;

/// A no-op disk cache that never caches anything.
///
/// Every read misses and every write is dropped; it holds no path and
/// performs no I/O. The executor's chunk cache with disk caching off
/// (`run --no-cache`, #400), and a test double.
pub struct NullDiskCache;

impl crate::executor::DiskCache for NullDiskCache {
    async fn get(
        &self,
        _tile_row: u32,
        _tile_col: u32,
        _zoom: u8,
        _chunk_row: u8,
        _chunk_col: u8,
    ) -> Option<Bytes> {
        None
    }

    async fn put(
        &self,
        _tile_row: u32,
        _tile_col: u32,
        _zoom: u8,
        _chunk_row: u8,
        _chunk_col: u8,
        _data: Bytes,
    ) -> Result<(), std::io::Error> {
        Ok(())
    }

    async fn discard(
        &self,
        _tile_row: u32,
        _tile_col: u32,
        _zoom: u8,
        _chunk_row: u8,
        _chunk_col: u8,
    ) {
    }
}

/// A no-op DDS disk cache that never caches anything.
///
/// Every read and `contains` misses and every write is dropped; it holds no
/// path and performs no I/O. The executor's DDS disk cache with disk caching
/// off (`run --no-cache`, #400), including the prefetch lane's cached tile
/// probe, and a test double.
pub struct NullDdsDiskCache;

impl crate::executor::DdsDiskCache for NullDdsDiskCache {
    async fn get(&self, _row: u32, _col: u32, _zoom: u8) -> Option<Bytes> {
        None
    }

    async fn put(&self, _row: u32, _col: u32, _zoom: u8, _data: Bytes) {}

    async fn contains(&self, _row: u32, _col: u32, _zoom: u8) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::DiskCache;

    #[tokio::test]
    async fn test_null_disk_cache_always_misses() {
        let cache = NullDiskCache;

        let result = cache.get(100, 200, 16, 0, 0).await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_null_disk_cache_put_succeeds() {
        let cache = NullDiskCache;

        let result = cache.put(100, 200, 16, 0, 0, vec![1, 2, 3].into()).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_null_disk_cache_no_persistence() {
        let cache = NullDiskCache;

        // Put data
        cache
            .put(100, 200, 16, 0, 0, vec![1, 2, 3].into())
            .await
            .unwrap();

        // Should still miss
        let result = cache.get(100, 200, 16, 0, 0).await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_null_disk_cache_discard_is_a_no_op() {
        NullDiskCache.discard(100, 200, 16, 0, 0).await;
        assert!(NullDiskCache.get(100, 200, 16, 0, 0).await.is_none());
    }
}
