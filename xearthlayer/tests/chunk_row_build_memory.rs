//! How much memory a tile's build holds (#449): the chunk-row build against
//! the whole-image encode it replaces on the CPU path.
//!
//! A binary of its own, because the counting allocator
//! (`support/counting_alloc.rs`) must be the global allocator of the process
//! it measures. Counts are per thread, so the build runs with no helper, all on
//! the measuring thread.

#[path = "support/counting_alloc.rs"]
mod counting_alloc;

use counting_alloc::{held_at_peak, CountingAllocator};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use xearthlayer::dds::{
    assemble_canvas, layout, ChunkRowOutcome, ChunkRowSource, DdsEncoder, DdsFormat,
};

#[global_allocator]
static COUNTING: CountingAllocator = CountingAllocator;

const MIB: usize = 1 << 20;

/// The 13-level DDS file of a 4096 tile (11,184,952 bytes).
const FILE: usize = layout::file_len(4096, 4096, 13, DdsFormat::BC1);

/// Each chunk row a shade of its own.
struct Shades;

impl ChunkRowSource for Shades {
    fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
        pixels.fill(40 + chunk_row as u8 * 8);
    }
}

/// The file (10.67 MiB), one chunk row at each of levels 0 to 6 (5.33 MiB)
/// and the 64 x 64 level 6: about 16 MiB, at most 20.
#[test]
fn a_chunk_row_build_holds_about_16_mib() {
    let encoder = DdsEncoder::new(DdsFormat::BC1);
    let (outcome, peak) = held_at_peak(|| {
        encoder
            .chunk_row_build(Arc::new(Shades), CancellationToken::new())
            .unwrap()
            .run()
            .unwrap()
    });
    assert!(matches!(outcome, ChunkRowOutcome::Built(_)));
    println!("chunk-row build peak: {:.2} MiB", peak as f64 / MIB as f64);
    assert!(peak >= FILE, "{peak} bytes: less than the file it returns");
    assert!(peak <= 20 * MIB, "{peak} bytes");
}

/// The comparison: the whole-image encode holds the 64 MiB canvas.
#[test]
fn the_whole_image_encode_holds_the_canvas() {
    let encoder = DdsEncoder::new(DdsFormat::BC1);
    let (_, peak) = held_at_peak(|| encoder.encode(assemble_canvas(&Shades)).unwrap());
    println!(
        "whole-image encode peak: {:.2} MiB",
        peak as f64 / MIB as f64
    );
    assert!(peak >= 64 * MIB, "{peak} bytes");
}
