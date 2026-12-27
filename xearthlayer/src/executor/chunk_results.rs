//! Chunk download results for tile generation.
//!
//! This module provides types for tracking successful and failed chunk downloads
//! during tile generation. A tile consists of 256 chunks (16×16 grid), and each
//! chunk is downloaded independently with retry logic.

use bytes::Bytes;

/// Result of downloading chunks for a tile.
///
/// Tracks successful and failed chunks separately to enable partial
/// results with magenta placeholders for failures.
#[derive(Debug, Clone)]
pub struct ChunkResults {
    /// Successfully downloaded chunks: (row, col) -> JPEG data
    pub successes: Vec<ChunkSuccess>,

    /// Failed chunks: (row, col) with error info
    pub failures: Vec<ChunkFailure>,
}

/// A successfully downloaded chunk.
#[derive(Debug, Clone)]
pub struct ChunkSuccess {
    /// Chunk row within tile (0-15)
    pub row: u8,
    /// Chunk column within tile (0-15)
    pub col: u8,
    /// Raw image data (JPEG)
    pub data: Bytes,
}

/// A chunk that failed to download after all retries.
#[derive(Debug, Clone)]
pub struct ChunkFailure {
    /// Chunk row within tile (0-15)
    pub row: u8,
    /// Chunk column within tile (0-15)
    pub col: u8,
    /// Number of attempts made
    pub attempts: u32,
    /// Last error message
    pub last_error: String,
    /// The provider has no imagery here (HTTP 404, #301): the chunk can
    /// never be downloaded, as over open water (#523).
    pub no_imagery: bool,
}

impl ChunkResults {
    /// Creates a new empty ChunkResults.
    pub fn new() -> Self {
        Self {
            successes: Vec::with_capacity(256),
            failures: Vec::new(),
        }
    }

    /// Adds a successful chunk download.
    pub fn add_success(&mut self, row: u8, col: u8, data: Bytes) {
        self.successes.push(ChunkSuccess { row, col, data });
    }

    /// Adds a failed chunk download.
    pub fn add_failure(&mut self, row: u8, col: u8, attempts: u32, last_error: String) {
        self.failures.push(ChunkFailure {
            row,
            col,
            attempts,
            last_error,
            no_imagery: false,
        });
    }

    /// Adds a chunk the provider has no imagery for (HTTP 404, #301, #523).
    pub fn add_no_imagery(&mut self, row: u8, col: u8, attempts: u32, last_error: String) {
        self.failures.push(ChunkFailure {
            row,
            col,
            attempts,
            last_error,
            no_imagery: true,
        });
    }

    /// Returns the number of successful downloads.
    #[inline]
    pub fn success_count(&self) -> usize {
        self.successes.len()
    }

    /// Returns the number of failed downloads.
    #[inline]
    pub fn failure_count(&self) -> usize {
        self.failures.len()
    }

    /// Returns the total number of chunks processed (should be 256).
    #[inline]
    pub fn total_count(&self) -> usize {
        self.successes.len() + self.failures.len()
    }

    /// Returns true if all 256 chunks were successful.
    #[inline]
    pub fn is_complete(&self) -> bool {
        self.successes.len() == 256 && self.failures.is_empty()
    }

    /// Whether every chunk the provider has imagery for was downloaded:
    /// each of the 256 either downloaded or answered "no imagery here"
    /// (HTTP 404, #301). A tile missing only such chunks (water, mostly) is
    /// as whole as it will ever be, so it does not count as served
    /// incomplete (#523). It is still not [`is_complete`](Self::is_complete),
    /// which alone decides caching (#180).
    pub fn has_all_available_imagery(&self) -> bool {
        self.total_count() == 256 && self.failures.iter().all(|f| f.no_imagery)
    }

    /// Returns the success rate as a percentage (0.0 - 100.0).
    pub fn success_rate(&self) -> f64 {
        let total = self.total_count();
        if total == 0 {
            return 0.0;
        }
        (self.successes.len() as f64 / total as f64) * 100.0
    }

    /// Gets the data for a specific chunk position, if it was successful.
    pub fn get(&self, row: u8, col: u8) -> Option<&[u8]> {
        self.successes
            .iter()
            .find(|c| c.row == row && c.col == col)
            .map(|c| c.data.as_ref())
    }

    /// Returns the total bytes downloaded across all successful chunks.
    ///
    /// This is useful for tracking network throughput in metrics.
    pub fn total_bytes_downloaded(&self) -> u64 {
        self.successes.iter().map(|c| c.data.len() as u64).sum()
    }
}

impl Default for ChunkResults {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chunk_results_new() {
        let results = ChunkResults::new();
        assert_eq!(results.success_count(), 0);
        assert_eq!(results.failure_count(), 0);
        assert!(!results.is_complete());
    }

    #[test]
    fn test_chunk_results_add_success() {
        let mut results = ChunkResults::new();
        results.add_success(0, 0, vec![1, 2, 3].into());
        results.add_success(0, 1, vec![4, 5, 6].into());

        assert_eq!(results.success_count(), 2);
        assert_eq!(results.get(0, 0), Some(&[1u8, 2, 3][..]));
        assert_eq!(results.get(0, 1), Some(&[4u8, 5, 6][..]));
        assert_eq!(results.get(0, 2), None);
    }

    #[test]
    fn test_chunk_results_add_failure() {
        let mut results = ChunkResults::new();
        results.add_failure(5, 10, 3, "timeout".to_string());

        assert_eq!(results.failure_count(), 1);
        assert_eq!(results.failures[0].row, 5);
        assert_eq!(results.failures[0].col, 10);
        assert_eq!(results.failures[0].attempts, 3);
    }

    #[test]
    fn test_chunk_results_success_rate() {
        let mut results = ChunkResults::new();

        // Add 200 successes
        for i in 0..200 {
            results.add_success((i / 16) as u8, (i % 16) as u8, vec![0].into());
        }

        // Add 56 failures
        for i in 200..256 {
            results.add_failure((i / 16) as u8, (i % 16) as u8, 1, "error".to_string());
        }

        assert_eq!(results.total_count(), 256);
        assert!((results.success_rate() - 78.125).abs() < 0.001);
    }

    #[test]
    fn test_chunk_results_is_complete() {
        let mut results = ChunkResults::new();

        // Add all 256 chunks as successes
        for row in 0..16u8 {
            for col in 0..16u8 {
                results.add_success(row, col, vec![0].into());
            }
        }

        assert!(results.is_complete());
        assert_eq!(results.success_rate(), 100.0);
    }

    /// 256 chunks: every one downloaded except those given, which failed
    /// with no imagery (`true`) or for a reason that may clear (`false`).
    fn tile_with<const N: usize>(failed: [((u8, u8), bool); N]) -> ChunkResults {
        let mut results = ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                match failed.iter().find(|(at, _)| *at == (row, col)) {
                    Some((_, true)) => results.add_no_imagery(row, col, 1, "HTTP 404".into()),
                    Some((_, false)) => results.add_failure(row, col, 3, "timeout".into()),
                    None => results.add_success(row, col, vec![0].into()),
                }
            }
        }
        results
    }

    #[test]
    fn a_no_imagery_failure_is_recorded_as_one() {
        let mut results = ChunkResults::new();
        results.add_no_imagery(5, 10, 1, "HTTP 404".to_string());
        results.add_failure(6, 11, 3, "timeout".to_string());

        assert_eq!(results.failure_count(), 2);
        assert!(results.failures[0].no_imagery);
        assert!(!results.failures[1].no_imagery);
    }

    /// #523: a chunk the provider has no imagery for (HTTP 404) can never be
    /// downloaded, so a tile missing only such chunks has all the imagery
    /// there is. It is still not complete: the cache rule is unchanged.
    #[test]
    fn a_tile_missing_only_no_imagery_chunks_has_all_available_imagery() {
        let results = tile_with([((0, 0), true), ((15, 15), true)]);

        assert!(results.has_all_available_imagery());
        assert!(!results.is_complete(), "never cached (#180)");
    }

    #[test]
    fn a_tile_over_open_water_has_all_available_imagery() {
        let mut results = ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                results.add_no_imagery(row, col, 1, "HTTP 404".into());
            }
        }

        assert!(results.has_all_available_imagery());
    }

    #[test]
    fn one_failure_that_may_clear_leaves_imagery_missing() {
        let results = tile_with([((0, 0), true), ((7, 3), false)]);

        assert!(!results.has_all_available_imagery());
    }

    #[test]
    fn a_complete_tile_has_all_available_imagery() {
        assert!(tile_with([]).has_all_available_imagery());
    }

    /// A chunk with no result at all (its download task panicked, or the
    /// job was cancelled) is imagery missing, not imagery absent.
    #[test]
    fn a_chunk_without_a_result_leaves_imagery_missing() {
        let mut results = ChunkResults::new();
        for index in 0..255u32 {
            results.add_success((index / 16) as u8, (index % 16) as u8, vec![0].into());
        }

        assert!(!results.has_all_available_imagery());
    }
}
