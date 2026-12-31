//! A tile's downloaded chunks as the chunk rows the DDS build reads (#449).
//!
//! Each chunk row's chunk bodies are held until the build fills that row,
//! then decoded through [`chunk_image::decode_into`] into place and dropped,
//! so a tile's JPEG bytes are freed a chunk row at a time. A chunk that
//! failed to download is magenta; one that arrived but is not a usable image
//! is magenta and listed in [`TileChunks::rejected`] (#388).
//!
//! A tile assembled for a GPU keeps its bodies instead
//! ([`ChunkRowSource::keep_for_rebuild`], #531): its canvas goes to the
//! GPU, and a tile the GPU fails is built again on the CPU from the same
//! chunks. The bodies are then freed with the source, once the tile's build
//! task is done with it.
//!
//! [`TileChunks::is_whole`] is the one statement of a whole tile: what the
//! memory and DDS disk tiers keep and what X-Plane is told is whole (#180,
//! #388, #523, #541).

use super::chunk_image::{self, ChunkPixels, CHUNK_PIXEL_ROW_BYTES};
use crate::coord::CHUNKS_PER_TILE_SIDE;
use crate::dds::{ChunkRowSource, CHUNK_ROW_LEN, TILE_PIXELS};
use crate::executor::ChunkResults;
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tracing::warn;

const SIDE: usize = CHUNKS_PER_TILE_SIDE as usize;

/// A chunk that failed to download or is not a usable image.
pub(crate) const MAGENTA: [u8; 4] = [255, 0, 255, 255];

/// One pixel row of a magenta chunk.
const MAGENTA_ROW: [u8; CHUNK_PIXEL_ROW_BYTES] = {
    let mut row = [0; CHUNK_PIXEL_ROW_BYTES];
    let mut i = 0;
    while i < CHUNK_PIXEL_ROW_BYTES {
        row[i] = MAGENTA[i % 4];
        i += 1;
    }
    row
};

/// A tile's chunks, a chunk row at a time.
pub(crate) struct TileChunks {
    /// Each chunk row's bodies by column, taken by the fill that decodes
    /// them.
    rows: Vec<Mutex<Option<Vec<Option<Bytes>>>>>,
    /// Each chunk row's rejected columns, in column order, recorded when
    /// the row's fill ends: `None` until then. Each fill replaces its row's,
    /// so a second build from kept chunks (#531) lists them once.
    rejected: Vec<Mutex<Option<Vec<u8>>>>,
    /// Every chunk the provider has imagery for was downloaded
    /// ([`ChunkResults::has_all_available_imagery`], #523).
    all_available_imagery: bool,
    /// Whether a fill keeps the row's bodies, for a second build (#531).
    keep: AtomicBool,
}

impl TileChunks {
    pub(crate) fn new(chunks: ChunkResults) -> Self {
        let all_available_imagery = chunks.has_all_available_imagery();
        let mut rows = vec![vec![None; SIDE]; SIDE];
        for success in chunks.successes {
            let (row, col) = (success.row as usize, success.col as usize);
            if row < SIDE && col < SIDE && rows[row][col].is_none() {
                // The first body for a position, as `ChunkResults::get`
                // answers.
                rows[row][col] = Some(success.data);
            }
        }
        Self {
            rows: rows.into_iter().map(|row| Mutex::new(Some(row))).collect(),
            rejected: (0..SIDE).map(|_| Mutex::new(None)).collect(),
            all_available_imagery,
            keep: AtomicBool::new(false),
        }
    }

    /// Whether the built tile is whole: every chunk the provider has
    /// imagery for was downloaded (a chunk it answered 404 for, #301, can
    /// never be, and counts as there, #523) and decoded to a 256x256 image
    /// (no reject, #388), every chunk row filled. Where the provider has no
    /// imagery the tile is magenta, as it will always be.
    ///
    /// The one statement of which built tiles the memory and DDS disk
    /// tiers keep (#180, #541) and which X-Plane is told are whole (#523).
    /// A tile not fully built is not known to be whole: a row not filled
    /// lists no reject yet.
    pub(crate) fn is_whole(&self) -> bool {
        self.all_available_imagery
            && self.rejected.iter().all(|cols| {
                cols.lock()
                    .expect("rejects lock")
                    .as_ref()
                    .is_some_and(Vec::is_empty)
            })
    }

    /// Chunks `(row, col)` that arrived but are not usable images, row-major:
    /// the order a whole-tile assembly lists them in, whatever order the
    /// chunk rows were filled in. Rows not filled yet list nothing.
    pub(crate) fn rejected(&self) -> Vec<(u8, u8)> {
        self.rejected
            .iter()
            .enumerate()
            .flat_map(|(row, cols)| {
                let cols = cols
                    .lock()
                    .expect("rejects lock")
                    .clone()
                    .unwrap_or_default();
                cols.into_iter().map(move |col| (row as u8, col))
            })
            .collect()
    }
}

impl ChunkRowSource for TileChunks {
    fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
        assert_eq!(pixels.len(), CHUNK_ROW_LEN, "one chunk row's pixels");
        let row = chunk_row as usize;
        let bodies = {
            let mut bodies = self.rows[row].lock().expect("chunk row lock");
            if self.keep.load(Ordering::Acquire) {
                // Kept for a second build: a clone of each body is a
                // reference count.
                bodies.clone()
            } else {
                bodies.take()
            }
        }
        .expect("each chunk row is filled once, unless its chunks are kept");
        let stride = TILE_PIXELS as usize * 4;
        let mut decoded = ChunkPixels::new();
        let mut rejected = Vec::new();
        for (col, body) in bodies.into_iter().enumerate() {
            let usable = match body {
                Some(data) => match chunk_image::decode_into(&data, &mut decoded) {
                    Ok(()) => true,
                    Err(e) => {
                        warn!(
                            chunk_row = row,
                            chunk_col = col,
                            error = %e,
                            "Chunk is not a usable image, using magenta placeholder"
                        );
                        rejected.push(col as u8);
                        false
                    }
                },
                None => false,
            };
            let left = col * CHUNK_PIXEL_ROW_BYTES;
            let lines = pixels
                .chunks_exact_mut(stride)
                .map(|line| &mut line[left..left + CHUNK_PIXEL_ROW_BYTES]);
            if usable {
                for (line, source) in lines.zip(decoded.rows()) {
                    line.copy_from_slice(source);
                }
            } else {
                for line in lines {
                    line.copy_from_slice(&MAGENTA_ROW);
                }
            }
        }
        *self.rejected[row].lock().expect("rejects lock") = Some(rejected);
    }

    /// Fills keep each chunk row's bodies from here on (#531), so a tile
    /// assembled for a GPU can be built again on the CPU; they are freed
    /// with the source.
    fn keep_for_rebuild(&self) {
        self.keep.store(true, Ordering::Release);
    }
}

/// The reference assembly and a corpus tile, for tests here and in the
/// build task.
#[cfg(test)]
pub(crate) mod reference {
    use super::*;
    use crate::coord::CHUNK_PIXELS;
    use crate::tasks::chunk_image::test_chunks::{self, jpeg};
    use image::{Rgba, RgbaImage};

    /// The assembly before #390: every chunk through [`chunk_image::decode`]
    /// into its own image, then onto the canvas pixel by pixel, magenta
    /// likewise. Returns the canvas and the rejected chunks, row-major.
    pub(crate) fn reference_canvas(chunks: &ChunkResults) -> (RgbaImage, Vec<(u8, u8)>) {
        let mut canvas = RgbaImage::new(TILE_PIXELS, TILE_PIXELS);
        let mut rejected = Vec::new();
        for row in 0..SIDE as u8 {
            for col in 0..SIDE as u8 {
                let (x0, y0) = (col as u32 * CHUNK_PIXELS, row as u32 * CHUNK_PIXELS);
                let chunk = chunks.get(row, col).and_then(|data| {
                    chunk_image::decode(data)
                        .map_err(|_| rejected.push((row, col)))
                        .ok()
                });
                for y in 0..CHUNK_PIXELS {
                    for x in 0..CHUNK_PIXELS {
                        let pixel = chunk.as_ref().map_or(Rgba(MAGENTA), |c| *c.get_pixel(x, y));
                        canvas.put_pixel(x0 + x, y0 + y, pixel);
                    }
                }
            }
        }
        (canvas, rejected)
    }

    /// Every kind of chunk body at its own position (JPEGs of every mode,
    /// damaged JPEGs, PNGs, wrong sizes, non-images), failed downloads at
    /// 200, 230 and 255, and flat JPEGs everywhere else.
    pub(crate) fn corpus_chunks() -> ChunkResults {
        let corpus = test_chunks::corpus();
        assert!(corpus.len() + 3 <= 256, "{} bodies", corpus.len());
        let mut chunks = ChunkResults::new();
        for (index, (_, body)) in corpus.into_iter().enumerate() {
            chunks.add_success(index as u8 / 16, index as u8 % 16, body);
        }
        for index in 0..256usize {
            let (row, col) = (index as u8 / 16, index as u8 % 16);
            if chunks.get(row, col).is_some() {
                continue;
            }
            if [200, 230, 255].contains(&index) {
                chunks.add_failure(row, col, 3, "network".to_string());
            } else {
                chunks.add_success(row, col, jpeg());
            }
        }
        chunks
    }
}

#[cfg(test)]
mod tests {
    use super::reference::{corpus_chunks, reference_canvas};
    use super::*;
    use crate::dds::assemble_canvas;
    use crate::tasks::chunk_image::test_chunks::{error_page, jpeg};

    /// A canvas assembled by an owner and one, two or four helpers (the
    /// GPU route, #475) is the reference's, magenta included, and lists the
    /// same rejects in the same order, whichever thread fills which row.
    /// Catches: rejects listed in fill order, a row decoded twice, a
    /// failed chunk's magenta lost.
    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    fn a_canvas_assembled_with_helpers_matches_the_reference_and_its_rejects() {
        use crate::dds::chunk_row::test_sources::canvas_with_helpers;
        use std::sync::Arc;

        let (want, want_rejected) = reference_canvas(&corpus_chunks());
        assert!(!want_rejected.is_empty(), "the corpus has unusable chunks");
        for helpers in [0, 1, 2, 4] {
            let tile = Arc::new(TileChunks::new(corpus_chunks()));
            let canvas = canvas_with_helpers(Arc::clone(&tile) as Arc<dyn ChunkRowSource>, helpers);
            assert!(
                canvas.image.as_raw() == want.as_raw(),
                "canvas bytes differ from the reference with {helpers} helpers"
            );
            assert_eq!(tile.rejected(), want_rejected, "{helpers} helpers");
        }
    }

    /// Kept for a rebuild (#531), a tile's chunks fill every chunk row a
    /// second time with the same bytes, the reference's, and list the same
    /// rejects once. Catches: the bodies taken by the first fill anyway (the
    /// second would panic), rejects listed twice.
    #[test]
    fn kept_chunks_fill_a_second_build_with_the_same_bytes() {
        let (want, want_rejected) = reference_canvas(&corpus_chunks());
        let tile = TileChunks::new(corpus_chunks());
        tile.keep_for_rebuild();
        for build in ["first", "second"] {
            let canvas = assemble_canvas(&tile);
            assert!(canvas.as_raw() == want.as_raw(), "{build} build differs");
            assert_eq!(tile.rejected(), want_rejected, "{build} build");
        }
    }

    /// Not kept, a chunk row's bodies go with its fill: a second fill is a
    /// broken invariant, never a silent magenta row.
    #[test]
    #[should_panic(expected = "each chunk row is filled once")]
    fn chunks_not_kept_fill_each_chunk_row_once() {
        let tile = TileChunks::new(corpus_chunks());
        let mut pixels = vec![0; CHUNK_ROW_LEN];
        tile.fill(0, &mut pixels);
        tile.fill(0, &mut pixels);
    }

    fn assert_fills_as_the_reference_does(chunks: ChunkResults) {
        let (want, want_rejected) = reference_canvas(&chunks);
        let tile = TileChunks::new(chunks);
        let canvas = assemble_canvas(&tile);
        let differing = canvas
            .as_raw()
            .iter()
            .zip(want.as_raw())
            .filter(|(got, want)| got != want)
            .count();
        assert_eq!(differing, 0, "canvas bytes differing from the reference");
        assert_eq!(tile.rejected(), want_rejected);
    }

    #[test]
    fn chunk_rows_are_byte_identical_to_the_reference_assembly() {
        assert_fills_as_the_reference_does(corpus_chunks());
    }

    #[test]
    fn a_tile_with_no_chunk_is_all_magenta() {
        let mut chunks = ChunkResults::new();
        for index in 0..256u32 {
            chunks.add_failure((index / 16) as u8, (index % 16) as u8, 3, "network".into());
        }
        let tile = TileChunks::new(chunks);
        let canvas = assemble_canvas(&tile);
        assert!(canvas.pixels().all(|p| p.0 == MAGENTA));
        assert!(tile.rejected().is_empty());
    }

    #[test]
    fn rejects_are_listed_row_major_whatever_order_rows_are_filled_in() {
        let mut chunks = ChunkResults::new();
        for index in 0..256u32 {
            let (row, col) = ((index / 16) as u8, (index % 16) as u8);
            let body = if [(2, 5), (9, 1), (9, 3)].contains(&(row, col)) {
                error_page()
            } else {
                jpeg()
            };
            chunks.add_success(row, col, body);
        }
        let tile = TileChunks::new(chunks);
        let mut pixels = vec![0; CHUNK_ROW_LEN];
        for chunk_row in (0..16).rev() {
            tile.fill(chunk_row, &mut pixels);
        }
        assert_eq!(tile.rejected(), vec![(2, 5), (9, 1), (9, 3)]);
    }

    #[test]
    fn a_chunk_rows_bodies_are_released_once_it_is_filled() {
        let mut chunks = ChunkResults::new();
        for index in 0..256u32 {
            chunks.add_success((index / 16) as u8, (index % 16) as u8, jpeg());
        }
        let tile = TileChunks::new(chunks);
        tile.fill(3, &mut vec![0; CHUNK_ROW_LEN]);
        for (row, slot) in tile.rows.iter().enumerate() {
            assert_eq!(slot.lock().unwrap().is_none(), row == 3, "chunk row {row}");
        }
    }

    // ------------------------------------------------------------------
    // Whole tiles: what the caches keep and X-Plane is told (#523, #541)
    // ------------------------------------------------------------------

    /// 256 chunks: usable JPEGs except those given, which failed with no
    /// imagery (`Some(true)`, HTTP 404), for a reason that may clear
    /// (`Some(false)`), or arrived as an error page (`None`).
    fn tile_of<const N: usize>(odd: [((u8, u8), Option<bool>); N]) -> TileChunks {
        let mut chunks = ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                match odd.iter().find(|(at, _)| *at == (row, col)) {
                    Some((_, Some(true))) => chunks.add_no_imagery(row, col, 1, "HTTP 404".into()),
                    Some((_, Some(false))) => chunks.add_failure(row, col, 3, "timeout".into()),
                    Some((_, None)) => chunks.add_success(row, col, error_page()),
                    None => chunks.add_success(row, col, jpeg()),
                }
            }
        }
        TileChunks::new(chunks)
    }

    /// Whether `tile` is whole once every chunk row is filled.
    fn whole_once_built(tile: TileChunks) -> bool {
        assemble_canvas(&tile);
        tile.is_whole()
    }

    #[test]
    fn a_complete_tile_is_whole() {
        assert!(whole_once_built(tile_of([])));
    }

    /// A 404 is a chunk the provider has no imagery for (#301): the tile
    /// has all the imagery there is (#523), so it is whole (#541).
    #[test]
    fn a_tile_missing_only_no_imagery_chunks_is_whole() {
        assert!(whole_once_built(tile_of([
            ((0, 0), Some(true)),
            ((15, 15), Some(true)),
        ])));
    }

    /// A tile over open water: every chunk a 404. It has all the imagery
    /// there is, all magenta, and nothing in it was rejected (#541).
    #[test]
    fn a_tile_of_only_no_imagery_chunks_is_whole() {
        let mut water = ChunkResults::new();
        for row in 0..16u8 {
            for col in 0..16u8 {
                water.add_no_imagery(row, col, 1, "HTTP 404".into());
            }
        }
        let tile = TileChunks::new(water);

        assemble_canvas(&tile);

        assert!(tile.is_whole());
        assert!(tile.rejected().is_empty());
    }

    #[test]
    fn a_chunk_that_may_clear_leaves_the_tile_not_whole() {
        assert!(!whole_once_built(tile_of([
            ((0, 0), Some(true)),
            ((7, 3), Some(false)),
        ])));
    }

    /// A rejected chunk is known only once its row is filled (#388).
    #[test]
    fn a_rejected_chunk_leaves_the_tile_not_whole() {
        assert!(!whole_once_built(tile_of([
            ((0, 0), Some(true)),
            ((4, 11), None),
        ])));
    }

    /// Before its last chunk row is filled, a tile is not known to be
    /// whole: a row not filled lists no reject yet.
    #[test]
    fn a_tile_not_fully_built_is_not_whole() {
        let tile = tile_of([((4, 11), None)]);
        assert!(!tile.is_whole(), "nothing filled");
        let mut pixels = vec![0; CHUNK_ROW_LEN];
        for chunk_row in 0..15 {
            tile.fill(chunk_row, &mut pixels);
        }
        assert!(!tile.is_whole(), "one row left");

        let tile = tile_of([]);
        for chunk_row in 0..15 {
            tile.fill(chunk_row, &mut pixels);
        }
        assert!(!tile.is_whole(), "one row left of a complete tile");
        tile.fill(15, &mut pixels);
        assert!(tile.is_whole());
    }

    /// Two bodies for one position: the first is used, as
    /// `ChunkResults::get` answers.
    #[test]
    fn a_duplicate_chunk_uses_the_first_body() {
        let mut chunks = ChunkResults::new();
        chunks.add_success(0, 0, jpeg());
        chunks.add_success(0, 0, error_page());
        let tile = TileChunks::new(chunks);
        tile.fill(0, &mut vec![0; CHUNK_ROW_LEN]);
        assert!(tile.rejected().is_empty());
    }

    /// Build timings for #449 and #450 on 256 distinct textured JPEG
    /// chunks: the whole-image encode, the chunk-row build with 0, 1, 2 and
    /// 4 helper threads, and every thread building tiles back to back. Run
    /// with `cargo test --release -p xearthlayer --features measurement-tests --lib chunk_row_build_timing
    /// -- --nocapture`.
    #[test]
    #[cfg_attr(
        not(feature = "measurement-tests"),
        ignore = "measurement: make test-measurements"
    )]
    fn chunk_row_build_timing() {
        use crate::dds::{DdsEncoder, DdsFormat};
        use crate::tasks::chunk_image::test_chunks;
        use std::hint::black_box;
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use tokio_util::sync::CancellationToken;

        let mut chunks = ChunkResults::new();
        for seed in 0..256u32 {
            let image = image::DynamicImage::ImageRgb8(test_chunks::textured(seed));
            chunks.add_success(
                (seed / 16) as u8,
                (seed % 16) as u8,
                test_chunks::jpeg_of(&image, 85),
            );
        }
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let whole = || {
            black_box(
                encoder
                    .encode(assemble_canvas(&TileChunks::new(chunks.clone())))
                    .unwrap(),
            );
        };
        let by_chunk_row = |helpers: usize| {
            let build = encoder
                .chunk_row_build(
                    Arc::new(TileChunks::new(chunks.clone())),
                    CancellationToken::new(),
                )
                .unwrap();
            let handles: Vec<_> = (0..helpers).map(|_| build.helper()).collect();
            std::thread::scope(|scope| {
                for helper in handles {
                    scope.spawn(move || helper.run());
                }
                black_box(build.run().unwrap());
            });
        };
        let median = |f: &dyn Fn()| {
            let mut samples: Vec<f64> = (0..15)
                .map(|_| {
                    let start = Instant::now();
                    f();
                    start.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            samples.sort_by(f64::total_cmp);
            samples[7]
        };
        println!("lone tile, median of 15:");
        println!("  whole image          {:>7.2} ms", median(&whole));
        for helpers in [0, 1, 2, 4] {
            println!(
                "  chunk rows, {helpers} helpers {:>7.2} ms",
                median(&|| by_chunk_row(helpers))
            );
        }

        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let saturated = |f: &(dyn Fn() + Sync)| {
            let window = Duration::from_secs(3);
            let start = Instant::now();
            let tiles: usize = std::thread::scope(|scope| {
                let workers: Vec<_> = (0..threads)
                    .map(|_| {
                        scope.spawn(|| {
                            let mut n = 0;
                            while start.elapsed() < window {
                                f();
                                n += 1;
                            }
                            n
                        })
                    })
                    .collect();
                workers.into_iter().map(|w| w.join().unwrap()).sum()
            });
            tiles as f64 / start.elapsed().as_secs_f64()
        };
        println!("{threads} threads building back to back, 3 s:");
        println!("  whole image          {:>7.1} tiles/s", saturated(&whole));
        println!(
            "  chunk rows, 0 helpers {:>6.1} tiles/s",
            saturated(&|| by_chunk_row(0))
        );
    }
}
