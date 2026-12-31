//! The chunk-row build (#449): a 4096 tile's DDS built one chunk row at a
//! time, never as one 4096 x 4096 image.
//!
//! A chunk row is one row of the tile's 16 x 16 chunks: 4096 x 256 pixels at
//! level 0. (Issues #449 and #450 call it a band.) A [`ChunkRowSource`]
//! fills it; it is compressed into its slice of level 0, downsampled and
//! compressed into its slice of level 1, and so on down to level 6, where it
//! is 64 x 4, one row of BC1 blocks. A DDS level stores its blocks row by
//! row, so a chunk row's blocks are one contiguous slice of each level, and
//! nothing reads across a chunk row's edge: the 2x2 box reads one 2x2 block
//! of the level above and BC1 one 4x4 block. Level 6's chunk rows make the
//! 64 x 64 level 6, from which levels 7 to 12 are built as the whole-image
//! chain builds them. The file is byte for byte the one
//! [`DdsEncoder::encode`](super::DdsEncoder::encode) makes of
//! [`assemble_canvas`]'s image.
//!
//! Held while a tile is built: the DDS file (10.67 MiB), one chunk row at
//! each of levels 0 to 6 (5.33 MiB), the 64 x 64 level 6 (16 KiB) and
//! whatever the source holds. The whole-image encode held a 64 MiB canvas
//! besides.
//!
//! A GPU encodes the whole image, so a tile routed to one is assembled as
//! a canvas, a chunk row at a time all the same ([`CanvasAssembly`]): its
//! owner and the threads lent to it take chunk rows from the same hand-out
//! as a build's ([`RowsToTake`]) and each fills its rows of the one
//! canvas in place.

use super::compressor::{compress_level_into, ImageCompressor};
use super::encoder::compress_chain_into;
use super::layout;
use super::mipmap::{MipmapGenerator, MipmapStream};
use super::types::{DdsError, DdsFormat};
use crate::coord::{CHUNKS_PER_TILE_SIDE, CHUNK_PIXELS};
use bytes::BytesMut;
use image::RgbaImage;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Chunk rows in a tile, top to bottom.
pub const CHUNK_ROWS: u32 = CHUNKS_PER_TILE_SIDE;

/// A tile's width and height in pixels: 4096.
pub const TILE_PIXELS: u32 = CHUNKS_PER_TILE_SIDE * CHUNK_PIXELS;

/// Bytes of one chunk row's RGBA pixels at level 0: 4096 x 256 x 4.
pub const CHUNK_ROW_LEN: usize = TILE_PIXELS as usize * CHUNK_PIXELS as usize * 4;

/// Levels built a chunk row at a time: 0 to 6. A chunk row at level 6 is
/// 64 x 4, one row of BC1 blocks; at level 7 it would be half a block row.
pub const CHUNK_ROW_LEVELS: usize = 7;

const _: () = assert!(CHUNK_PIXELS >> (CHUNK_ROW_LEVELS - 1) == layout::BLOCK_DIM);

/// Where a tile's pixels come from, one chunk row at a time.
pub trait ChunkRowSource: Send + Sync {
    /// Writes chunk row `chunk_row` (0 to 15, top to bottom) into `pixels`:
    /// [`TILE_PIXELS`] x [`CHUNK_PIXELS`] RGBA texels, row-major,
    /// [`CHUNK_ROW_LEN`] bytes, every byte written. Called once for each
    /// chunk row of a build, from any thread.
    fn fill(&self, chunk_row: u32, pixels: &mut [u8]);

    /// From here on, keeps what the chunk rows are filled from, so that a
    /// second build can fill every chunk row again with the same pixels
    /// (#531): called before a tile is assembled for a GPU, whose canvas
    /// goes with the tile to the GPU. A tile the GPU fails, or holds in a
    /// stuck worker (#529), is then built again on the CPU from the same
    /// chunks. Called before the first fill; a source that holds its pixels
    /// anyway needs nothing, which is the default.
    fn keep_for_rebuild(&self) {}
}

/// The tile as one 4096 x 4096 image, its chunk rows filled top to bottom
/// on the calling thread: the image a GPU encodes, the one
/// [`CanvasAssembly`] makes with helpers, and the one the chunk-row build's
/// bytes are checked against.
pub fn assemble_canvas(source: &dyn ChunkRowSource) -> RgbaImage {
    let mut canvas = RgbaImage::new(TILE_PIXELS, TILE_PIXELS);
    let bytes: &mut [u8] = &mut canvas;
    for (chunk_row, pixels) in bytes.chunks_exact_mut(CHUNK_ROW_LEN).enumerate() {
        source.fill(chunk_row as u32, pixels);
    }
    canvas
}

/// Bytes of a tile's canvas: its 16 chunk rows.
const CANVAS_LEN: usize = CHUNK_ROW_LEN * CHUNK_ROWS as usize;

/// An assembled canvas, and the time spent filling its chunk rows, summed
/// over every thread that filled one.
pub struct AssembledCanvas {
    pub image: RgbaImage,
    pub fill: Duration,
}

impl std::fmt::Debug for AssembledCanvas {
    /// The image by its size: its pixels would fill the screen.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssembledCanvas")
            .field(
                "image",
                &format_args!("{}x{}", self.image.width(), self.image.height()),
            )
            .field("fill", &self.fill)
            .finish()
    }
}

/// How a canvas assembly ended.
#[derive(Debug)]
pub enum CanvasOutcome {
    Assembled(AssembledCanvas),
    /// The assembly's stop token was cancelled (the executor's shutdown):
    /// it stopped between chunk rows and made no canvas.
    Stopped,
}

/// One chunk row of a canvas, filled: the row and its part of the canvas.
type FilledRow = (u32, BytesMut);

/// What the threads of one canvas assembly share.
struct CanvasShared {
    source: Arc<dyn ChunkRowSource>,
    rows: RowsToTake,
    /// The canvas cut into its chunk rows, each an owned part of the one
    /// allocation, taken by the thread that fills it. A blocking closure is
    /// `'static`, so a helper cannot borrow the owner's canvas; it can own
    /// a part of it.
    parts: Vec<Mutex<Option<BytesMut>>>,
    fill_ns: AtomicU64,
}

impl CanvasShared {
    /// Takes the next chunk row and fills its part of the canvas; `None`
    /// once no row is left or the assembly is stopped.
    fn fill_next(&self) -> Option<FilledRow> {
        let chunk_row = self.rows.take()?;
        // Each row is handed out once, so its part is there. The lock is
        // held for the take only, never while a row is filled.
        let mut part = self.parts[chunk_row as usize]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let started = Instant::now();
        self.source.fill(chunk_row, &mut part);
        self.fill_ns
            .fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        Some((chunk_row, part))
    }
}

/// One tile's canvas, assembled a chunk row at a time (#475): what
/// [`assemble_canvas`] makes, byte for byte, by the calling thread and any
/// [`CanvasHelper`]s, whatever their number and whichever thread fills
/// which row. Each thread decodes into its own rows of the one canvas:
/// the canvas is one allocation, cut into its 16 chunk rows before any is
/// filled and joined again when all are, neither of which copies a pixel.
///
/// Chunk rows are handed out as the chunk-row build's are
/// ([`RowsToTake`]), so the assembly stops between chunk rows on the same
/// token. Make it, then its helpers, then [`run`](Self::run) it on a
/// blocking thread.
pub struct CanvasAssembly {
    shared: Arc<CanvasShared>,
    /// Rows the helpers filled.
    filled: Receiver<FilledRow>,
    /// Cloned into each helper; dropped by [`run`](Self::run) before it
    /// waits, so the channel closes once every helper has ended.
    sender: Sender<FilledRow>,
}

impl CanvasAssembly {
    /// An assembly of the canvas `source` fills, which `stop` ends between
    /// chunk rows: the executor's shutdown token, never a job's.
    pub fn new(source: Arc<dyn ChunkRowSource>, stop: CancellationToken) -> Self {
        // Zeroed pages are mapped untouched: each is first written by the
        // thread that fills its row.
        let mut rest = BytesMut::zeroed(CANVAS_LEN);
        let parts = (0..CHUNK_ROWS)
            .map(|_| Mutex::new(Some(rest.split_to(CHUNK_ROW_LEN))))
            .collect();
        let (sender, filled) = channel();
        Self {
            shared: Arc::new(CanvasShared {
                source,
                rows: RowsToTake::new(stop),
                parts,
                fill_ns: AtomicU64::new(0),
            }),
            filled,
            sender,
        }
    }

    /// A helper for this assembly. Make every helper before calling
    /// [`run`](Self::run), and run each on a thread of its own.
    pub fn helper(&self) -> CanvasHelper {
        CanvasHelper {
            shared: Arc::clone(&self.shared),
            filled: self.sender.clone(),
        }
    }

    /// Assembles the canvas on the calling thread: fills chunk rows until
    /// none is left, waits for the rows its helpers took, and joins the 16
    /// into the image. CPU work for a blocking thread.
    ///
    /// # Errors
    ///
    /// A helper ended with its chunk row unfilled (its source panicked).
    pub fn run(self) -> Result<CanvasOutcome, DdsError> {
        let Self {
            shared,
            filled,
            sender,
        } = self;
        let mut parts: Vec<Option<BytesMut>> = (0..CHUNK_ROWS).map(|_| None).collect();
        let mut rows_done = 0;
        while let Some((chunk_row, part)) = shared.fill_next() {
            parts[chunk_row as usize] = Some(part);
            rows_done += 1;
        }
        // A stop with rows still out ends the assembly here; rows a helper
        // is filling are dropped with its send.
        if rows_done < CHUNK_ROWS && shared.rows.stopped() {
            return Ok(CanvasOutcome::Stopped);
        }
        drop(sender);
        while rows_done < CHUNK_ROWS {
            match filled.recv() {
                Ok((chunk_row, part)) => {
                    parts[chunk_row as usize] = Some(part);
                    rows_done += 1;
                }
                Err(_) if shared.rows.stopped() => return Ok(CanvasOutcome::Stopped),
                Err(_) => {
                    return Err(DdsError::CompressionFailed(
                        "a canvas helper ended with a chunk row unfilled".into(),
                    ))
                }
            }
        }

        // The rows are consecutive parts of one allocation, joined in
        // order, so each join only moves an index, and the whole, held by
        // nobody else by then, gives its allocation back as the `Vec`.
        let mut canvas = BytesMut::new();
        for part in parts.into_iter().flatten() {
            canvas.unsplit(part);
        }
        let image = RgbaImage::from_raw(TILE_PIXELS, TILE_PIXELS, Vec::from(canvas))
            .ok_or(DdsError::InvalidDimensions(TILE_PIXELS, TILE_PIXELS))?;
        Ok(CanvasOutcome::Assembled(AssembledCanvas {
            image,
            fill: Duration::from_nanos(shared.fill_ns.load(Ordering::Relaxed)),
        }))
    }
}

/// A thread lent to a canvas assembly: takes chunk rows from the same
/// hand-out as the owner and fills each in its own part of the canvas,
/// which it sends back for the owner to join. Made by
/// [`CanvasAssembly::helper`].
pub struct CanvasHelper {
    shared: Arc<CanvasShared>,
    filled: Sender<FilledRow>,
}

impl CanvasHelper {
    /// Fills chunk rows until none is left, the assembly is stopped, or
    /// the owner is gone. Blocking.
    pub fn run(self) {
        while let Some(row) = self.shared.fill_next() {
            if self.filled.send(row).is_err() {
                return;
            }
        }
    }
}

/// A finished build: the DDS file, and the time spent filling chunk rows and
/// downsampling and compressing, each summed over every thread that worked
/// on the tile.
pub struct BuiltTile {
    pub dds: Vec<u8>,
    pub fill: Duration,
    pub compress: Duration,
}

impl std::fmt::Debug for BuiltTile {
    /// The file by its length: its bytes would fill the screen.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltTile")
            .field("dds", &format_args!("{} bytes", self.dds.len()))
            .field("fill", &self.fill)
            .field("compress", &self.compress)
            .finish()
    }
}

/// How a build ended.
#[derive(Debug)]
pub enum ChunkRowOutcome {
    Built(BuiltTile),
    /// The build's stop token was cancelled (the executor's shutdown): it
    /// stopped between chunk rows and made no file.
    Stopped,
}

/// A tile's chunk rows, handed out to the threads that work on the tile:
/// each row to one thread, top to bottom, until none is left or the work is
/// stopped. The chunk-row build and the canvas assembly both take their
/// rows here, so both stop between chunk rows, on the same token.
struct RowsToTake {
    next: AtomicU32,
    /// The executor's shutdown token, never a job's.
    stop: CancellationToken,
}

impl RowsToTake {
    fn new(stop: CancellationToken) -> Self {
        Self {
            next: AtomicU32::new(0),
            stop,
        }
    }

    /// The next chunk row nobody has taken, or `None` once every one is
    /// taken or the work is stopped.
    fn take(&self) -> Option<u32> {
        if self.stopped() {
            return None;
        }
        let row = self.next.fetch_add(1, Ordering::Relaxed);
        (row < CHUNK_ROWS).then_some(row)
    }

    /// Whether the work was stopped: no row is handed out any more.
    fn stopped(&self) -> bool {
        self.stop.is_cancelled()
    }
}

/// What the threads of one build share.
struct Shared {
    source: Arc<dyn ChunkRowSource>,
    compressor: Arc<dyn ImageCompressor>,
    format: DdsFormat,
    /// Levels each chunk row is built to: the chain's, at most
    /// [`CHUNK_ROW_LEVELS`].
    row_levels: usize,
    rows: RowsToTake,
    fill_ns: AtomicU64,
    compress_ns: AtomicU64,
}

impl Shared {
    /// Fills chunk row `chunk_row` into `scratch` and compresses each of its
    /// levels into `slots[level]`, downsampling between them.
    fn build_row(
        &self,
        chunk_row: u32,
        scratch: &mut RowScratch,
        slots: &mut [&mut [u8]],
    ) -> Result<(), DdsError> {
        let started = Instant::now();
        self.source.fill(chunk_row, &mut scratch.levels[0]);
        let filled = Instant::now();
        self.fill_ns
            .fetch_add(nanos(filled - started), Ordering::Relaxed);
        for level in 0..self.row_levels {
            if level > 0 {
                let (above, below) = scratch.levels.split_at_mut(level);
                MipmapGenerator::downsample_box_2x_into(&above[level - 1], &mut below[0]);
            }
            compress_level_into(
                self.compressor.as_ref(),
                &scratch.levels[level],
                self.format,
                &mut *slots[level],
            )?;
        }
        self.compress_ns
            .fetch_add(nanos(filled.elapsed()), Ordering::Relaxed);
        Ok(())
    }
}

/// One chunk row at each level a thread builds, allocated once per thread
/// and reused for every chunk row it takes.
struct RowScratch {
    /// Level `k`: `(TILE_PIXELS >> k)` x `(CHUNK_PIXELS >> k)`.
    levels: Vec<RgbaImage>,
}

impl RowScratch {
    fn new(row_levels: usize) -> Self {
        Self {
            levels: (0..row_levels)
                .map(|level| RgbaImage::new(TILE_PIXELS >> level, CHUNK_PIXELS >> level))
                .collect(),
        }
    }
}

/// One tile's chunk-row build. Made by
/// [`DdsEncoder::chunk_row_build`](super::DdsEncoder::chunk_row_build);
/// [`run`](Self::run) it on a blocking thread.
pub struct ChunkRowBuild {
    shared: Arc<Shared>,
    /// The chain's level count, 13 for a full 4096 chain.
    levels: usize,
    /// The DDS file, header written, levels to fill.
    file: Vec<u8>,
    /// Rows the helpers built, or a helper's error.
    results: Receiver<Result<HelperRow, DdsError>>,
    /// Cloned into each helper; dropped by [`run`](Self::run) before it
    /// waits, so the channel closes once every helper has ended.
    sender: Sender<Result<HelperRow, DdsError>>,
}

impl ChunkRowBuild {
    pub(crate) fn new(
        source: Arc<dyn ChunkRowSource>,
        compressor: Arc<dyn ImageCompressor>,
        format: DdsFormat,
        levels: usize,
        file: Vec<u8>,
        stop: CancellationToken,
    ) -> Self {
        let (sender, results) = channel();
        Self {
            shared: Arc::new(Shared {
                source,
                compressor,
                format,
                row_levels: levels.min(CHUNK_ROW_LEVELS),
                rows: RowsToTake::new(stop),
                fill_ns: AtomicU64::new(0),
                compress_ns: AtomicU64::new(0),
            }),
            levels,
            file,
            results,
            sender,
        }
    }

    /// Builds the tile on the calling thread: takes chunk rows until none is
    /// left, writing each into the file in place, then levels 7 and below
    /// from the 64 x 64 level 6. CPU work for a blocking thread.
    ///
    /// # Errors
    ///
    /// The compressor's.
    pub fn run(self) -> Result<ChunkRowOutcome, DdsError> {
        let Self {
            shared,
            levels,
            mut file,
            results,
            sender,
        } = self;
        let format = shared.format;
        let payload = &mut file[layout::HEADER_LEN..];
        let mut level6 =
            (levels > CHUNK_ROW_LEVELS).then(|| RgbaImage::new(TILE_PIXELS >> 6, TILE_PIXELS >> 6));
        let mut scratch = RowScratch::new(shared.row_levels);
        let mut rows_done = 0;

        while let Some(chunk_row) = shared.rows.take() {
            let mut slots = row_slots(payload, chunk_row, shared.row_levels, format);
            shared.build_row(chunk_row, &mut scratch, &mut slots)?;
            if let Some(level6) = level6.as_mut() {
                place_level6(level6, chunk_row, &scratch.levels[CHUNK_ROW_LEVELS - 1]);
            }
            rows_done += 1;
            // A helper's finished row waits no longer than one of ours, and
            // its error ends the build here.
            while let Ok(message) = results.try_recv() {
                place_helper_row(message, payload, level6.as_mut(), &shared)?;
                rows_done += 1;
            }
        }
        // Rows the helpers took: wait for each, copy it into place.
        // A tile whose rows are all placed is complete, stopped or not; a
        // stop with rows still missing ends the build here.
        if rows_done < CHUNK_ROWS && shared.rows.stopped() {
            return Ok(ChunkRowOutcome::Stopped);
        }
        drop(sender);
        while rows_done < CHUNK_ROWS {
            match results.recv() {
                Ok(message) => {
                    place_helper_row(message, payload, level6.as_mut(), &shared)?;
                    rows_done += 1;
                }
                Err(_) if shared.rows.stopped() => return Ok(ChunkRowOutcome::Stopped),
                Err(_) => {
                    return Err(DdsError::CompressionFailed(
                        "a chunk-row helper ended with a chunk row unbuilt".into(),
                    ))
                }
            }
        }

        if let Some(level6) = level6 {
            let started = Instant::now();
            let tail = &mut payload[level_offset(CHUNK_ROW_LEVELS, format)..];
            compress_chain_into(
                shared.compressor.as_ref(),
                MipmapStream::new(
                    MipmapGenerator::downsample_box_2x(&level6),
                    levels - CHUNK_ROW_LEVELS,
                ),
                format,
                tail,
            )?;
            shared
                .compress_ns
                .fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        }

        Ok(ChunkRowOutcome::Built(BuiltTile {
            dds: file,
            fill: Duration::from_nanos(shared.fill_ns.load(Ordering::Relaxed)),
            compress: Duration::from_nanos(shared.compress_ns.load(Ordering::Relaxed)),
        }))
    }
}

/// A chunk row a helper built: its blocks for levels 0 to `row_levels - 1`
/// back to back, and its level 6 pixels whenever rows are built to level 6
/// (`row_levels == CHUNK_ROW_LEVELS`), a 7-level chain, where the owner does
/// not keep it, included.
struct HelperRow {
    chunk_row: u32,
    blocks: Vec<u8>,
    level6: Option<Vec<u8>>,
}

/// A thread lent to a build (#450): takes chunk rows from the same counter
/// as the owner and builds each into buffers of its own (a blocking closure
/// is `'static`, so it cannot borrow the owner's file); the owner copies
/// them into place. Made by [`ChunkRowBuild::helper`].
pub struct ChunkRowHelper {
    shared: Arc<Shared>,
    results: Sender<Result<HelperRow, DdsError>>,
}

impl ChunkRowBuild {
    /// A helper for this build. Make every helper before calling
    /// [`run`](Self::run), and run each on a thread of its own.
    pub fn helper(&self) -> ChunkRowHelper {
        ChunkRowHelper {
            shared: Arc::clone(&self.shared),
            results: self.sender.clone(),
        }
    }
}

impl ChunkRowHelper {
    /// Builds chunk rows until none is left, the build is stopped, or the
    /// owner is gone. Allocates nothing when it finds no row (its row lengths are
    /// on the stack). Blocking.
    pub fn run(self) {
        let shared = &self.shared;
        let lengths = row_lengths(shared.row_levels, shared.format);
        let lengths = &lengths[..shared.row_levels];
        let mut scratch = None;
        while let Some(chunk_row) = shared.rows.take() {
            let scratch = scratch.get_or_insert_with(|| RowScratch::new(shared.row_levels));
            let mut blocks = vec![0u8; lengths.iter().sum::<usize>()];
            let built = {
                let mut slots = split_lengths(&mut blocks, lengths);
                shared.build_row(chunk_row, scratch, &mut slots)
            };
            let row = built.map(|()| HelperRow {
                chunk_row,
                blocks,
                level6: (shared.row_levels == CHUNK_ROW_LEVELS)
                    .then(|| scratch.levels[CHUNK_ROW_LEVELS - 1].as_raw().clone()),
            });
            let failed = row.is_err();
            if self.results.send(row).is_err() || failed {
                return;
            }
        }
    }
}

/// Places one helper message: a built row goes into its slots of the file
/// (and its level 6 into the 64 x 64 image when one is kept); a helper's
/// error is returned.
fn place_helper_row(
    message: Result<HelperRow, DdsError>,
    payload: &mut [u8],
    level6: Option<&mut RgbaImage>,
    shared: &Shared,
) -> Result<(), DdsError> {
    let row = message?;
    let lengths = row_lengths(shared.row_levels, shared.format);
    let mut blocks = row.blocks;
    let from = split_lengths(&mut blocks, &lengths[..shared.row_levels]);
    let slots = row_slots(payload, row.chunk_row, shared.row_levels, shared.format);
    for (slot, built) in slots.into_iter().zip(from) {
        slot.copy_from_slice(built);
    }
    if let (Some(level6), Some(pixels)) = (level6, row.level6.as_ref()) {
        place_level6(level6, row.chunk_row, pixels);
    }
    Ok(())
}

/// `blocks` cut into consecutive slices of `lengths`.
fn split_lengths<'a>(blocks: &'a mut [u8], lengths: &[usize]) -> Vec<&'a mut [u8]> {
    let mut slots = Vec::with_capacity(lengths.len());
    let mut rest = blocks;
    for &len in lengths {
        let (slot, tail) = std::mem::take(&mut rest).split_at_mut(len);
        slots.push(slot);
        rest = tail;
    }
    slots
}

/// [`row_len`] of levels 0 to `row_levels - 1` (the rest are zero), on the
/// stack.
fn row_lengths(row_levels: usize, format: DdsFormat) -> [usize; CHUNK_ROW_LEVELS] {
    let mut lengths = [0; CHUNK_ROW_LEVELS];
    for (level, len) in lengths.iter_mut().enumerate().take(row_levels) {
        *len = row_len(level, format);
    }
    lengths
}

/// Bytes of one chunk row's blocks at `level`.
fn row_len(level: usize, format: DdsFormat) -> usize {
    layout::level_len(TILE_PIXELS >> level, CHUNK_PIXELS >> level, format)
}

/// Where level `level` starts in a 4096 tile's payload.
fn level_offset(level: usize, format: DdsFormat) -> usize {
    layout::chain_len(TILE_PIXELS, TILE_PIXELS, level as u32, format)
}

/// The slots chunk row `chunk_row` fills in levels 0 to `row_levels - 1`
/// of `payload`: in each level, the chunk rows' blocks lie one after another.
fn row_slots(
    payload: &mut [u8],
    chunk_row: u32,
    row_levels: usize,
    format: DdsFormat,
) -> Vec<&mut [u8]> {
    let mut slots = Vec::with_capacity(row_levels);
    let mut rest = payload;
    let mut at = 0;
    for level in 0..row_levels {
        let len = row_len(level, format);
        let start = level_offset(level, format) + chunk_row as usize * len;
        let (_, tail) = std::mem::take(&mut rest).split_at_mut(start - at);
        let (slot, tail) = tail.split_at_mut(len);
        slots.push(slot);
        rest = tail;
        at = start + len;
    }
    slots
}

/// Copies chunk row `chunk_row`'s level 6 (64 x 4) into its rows of the
/// 64 x 64 level 6: 4 whole rows, so one contiguous run.
fn place_level6(level6: &mut RgbaImage, chunk_row: u32, row: &[u8]) {
    let len = row.len();
    let bytes: &mut [u8] = level6;
    bytes[chunk_row as usize * len..(chunk_row as usize + 1) * len].copy_from_slice(row);
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Sources for tests here and in the executor's encode port.
#[cfg(test)]
pub(crate) mod test_sources {
    use super::*;

    /// Every chunk row filled with texels of a seeded xorshift, alpha
    /// included, three in four opaque, so blocks differ and both opaque and
    /// translucent blocks occur (#495). Counts the fills of each row.
    pub(crate) struct NoiseSource {
        seed: u32,
        fills: Vec<AtomicU32>,
    }

    impl NoiseSource {
        pub(crate) fn new(seed: u32) -> Self {
            Self {
                seed,
                fills: (0..CHUNK_ROWS).map(|_| AtomicU32::new(0)).collect(),
            }
        }

        /// How many times each chunk row was filled, top to bottom.
        pub(crate) fn fill_counts(&self) -> Vec<u32> {
            self.fills
                .iter()
                .map(|c| c.load(Ordering::SeqCst))
                .collect()
        }
    }

    impl ChunkRowSource for NoiseSource {
        fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
            self.fills[chunk_row as usize].fetch_add(1, Ordering::SeqCst);
            let mut state = (self.seed ^ (chunk_row + 1).wrapping_mul(0x9E37_79B9)) | 1;
            for texel in pixels.chunks_exact_mut(4) {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                texel.copy_from_slice(&state.to_le_bytes());
                if state & 3 != 0 {
                    texel[3] = 255;
                }
            }
        }
    }

    /// Fills like `NoiseSource`, but as `TileChunks` does: each chunk row
    /// once, a second fill panics, unless the source was asked to keep its
    /// chunks before the first ([`ChunkRowSource::keep_for_rebuild`]).
    pub(crate) struct FillOnce {
        pub(crate) inner: NoiseSource,
        kept: std::sync::atomic::AtomicBool,
    }

    impl FillOnce {
        pub(crate) fn new(seed: u32) -> Self {
            Self {
                inner: NoiseSource::new(seed),
                kept: Default::default(),
            }
        }
    }

    impl ChunkRowSource for FillOnce {
        fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
            let kept = self.kept.load(Ordering::SeqCst);
            assert!(
                kept || self.inner.fill_counts()[chunk_row as usize] == 0,
                "chunk row {chunk_row} filled twice from chunks that were not kept"
            );
            self.inner.fill(chunk_row, pixels);
        }

        fn keep_for_rebuild(&self) {
            self.kept.store(true, Ordering::SeqCst);
        }
    }

    /// A source that runs `hook` after filling chunk row `at_row`.
    pub(crate) struct Hooked {
        pub(crate) inner: NoiseSource,
        pub(crate) at_row: u32,
        pub(crate) hook: Box<dyn Fn() + Send + Sync>,
    }

    impl ChunkRowSource for Hooked {
        fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
            self.inner.fill(chunk_row, pixels);
            if chunk_row == self.at_row {
                (self.hook)();
            }
        }
    }

    /// Fills like `NoiseSource` and keeps where each chunk row was written:
    /// the rows of a canvas lie one after another in one allocation, while
    /// a chunk-row build fills every row into a thread's one scratch row.
    pub(crate) struct Placed {
        pub(crate) inner: NoiseSource,
        at: Vec<AtomicU64>,
    }

    impl Placed {
        pub(crate) fn new(seed: u32) -> Self {
            Self {
                inner: NoiseSource::new(seed),
                at: (0..CHUNK_ROWS).map(|_| AtomicU64::new(0)).collect(),
            }
        }

        /// Where chunk row `chunk_row` was last filled; 0 if it never was.
        pub(crate) fn row_address(&self, chunk_row: usize) -> u64 {
            self.at[chunk_row].load(Ordering::SeqCst)
        }

        /// Whether every chunk row was filled in its place in one canvas.
        pub(crate) fn in_one_canvas(&self) -> bool {
            let base = self.row_address(0);
            base != 0
                && (0..CHUNK_ROWS as usize)
                    .all(|row| self.row_address(row) == base + (row * CHUNK_ROW_LEN) as u64)
        }

        /// Whether the tile was assembled as a canvas: every chunk row
        /// filled, once, in its place in one canvas.
        pub(crate) fn assembled(&self) -> bool {
            self.in_one_canvas() && self.inner.fill_counts().iter().all(|&fills| fills == 1)
        }

        /// Whether no chunk row was filled at all.
        pub(crate) fn untouched(&self) -> bool {
            self.inner.fill_counts().iter().all(|&fills| fills == 0)
        }
    }

    impl ChunkRowSource for Placed {
        fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
            self.at[chunk_row as usize].store(pixels.as_ptr() as u64, Ordering::SeqCst);
            self.inner.fill(chunk_row, pixels);
        }
    }

    /// The canvas `source`'s chunk rows make, assembled by an owner and
    /// `helpers` threads beside it.
    pub(crate) fn canvas_with_helpers(
        source: Arc<dyn ChunkRowSource>,
        helpers: usize,
    ) -> AssembledCanvas {
        let assembly = CanvasAssembly::new(source, CancellationToken::new());
        let handles: Vec<CanvasHelper> = (0..helpers).map(|_| assembly.helper()).collect();
        std::thread::scope(|scope| {
            for helper in handles {
                scope.spawn(move || helper.run());
            }
            match assembly.run().expect("the assembly") {
                CanvasOutcome::Assembled(canvas) => canvas,
                CanvasOutcome::Stopped => panic!("the assembly stopped"),
            }
        })
    }

    /// Fails with the first differing offset rather than printing 11 MB.
    pub(crate) fn assert_same_bytes(got: &[u8], want: &[u8]) {
        assert_eq!(got.len(), want.len(), "file length");
        if let Some(at) = got.iter().zip(want).position(|(g, w)| g != w) {
            panic!("the files differ first at byte {at}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_sources::{
        assert_same_bytes, canvas_with_helpers, Hooked, NoiseSource, Placed,
    };
    use super::*;
    use crate::dds::{DdsEncoder, IspcCompressor, SoftwareCompressor};

    fn built(outcome: ChunkRowOutcome) -> BuiltTile {
        match outcome {
            ChunkRowOutcome::Built(tile) => tile,
            ChunkRowOutcome::Stopped => panic!("the build stopped"),
        }
    }

    /// The bytes the whole-image encode makes of `seed`'s noise.
    fn reference(encoder: &DdsEncoder, seed: u32) -> Vec<u8> {
        encoder
            .encode(assemble_canvas(&NoiseSource::new(seed)))
            .unwrap()
    }

    fn build(encoder: &DdsEncoder, source: Arc<dyn ChunkRowSource>) -> ChunkRowOutcome {
        encoder
            .chunk_row_build(source, CancellationToken::new())
            .unwrap()
            .run()
            .unwrap()
    }

    #[test]
    fn the_canvas_holds_each_chunk_row_in_its_place() {
        struct RowNumbers;
        impl ChunkRowSource for RowNumbers {
            fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
                pixels.fill(chunk_row as u8);
            }
        }
        let canvas = assemble_canvas(&RowNumbers);
        assert_eq!(canvas.dimensions(), (TILE_PIXELS, TILE_PIXELS));
        for chunk_row in 0..CHUNK_ROWS {
            for y in [chunk_row * CHUNK_PIXELS, (chunk_row + 1) * CHUNK_PIXELS - 1] {
                assert_eq!(canvas.get_pixel(17, y).0, [chunk_row as u8; 4], "y {y}");
            }
        }
    }

    #[test]
    fn the_build_makes_the_whole_image_encode_bytes() {
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_compressor(Arc::new(IspcCompressor));
        let source = Arc::new(NoiseSource::new(449));
        let tile = built(build(
            &encoder,
            Arc::clone(&source) as Arc<dyn ChunkRowSource>,
        ));
        assert_same_bytes(&tile.dds, &reference(&encoder, 449));
        assert_eq!(source.fill_counts(), vec![1; CHUNK_ROWS as usize]);
    }

    /// The build times its fills and its compresses. A real-clock verdict
    /// (it needs the clock to have advanced), so a system test.
    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn the_build_times_its_fills_and_compresses() {
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_compressor(Arc::new(IspcCompressor));
        let tile = built(build(&encoder, Arc::new(NoiseSource::new(449))));
        assert!(tile.fill > Duration::ZERO && tile.compress > Duration::ZERO);
    }

    #[test]
    fn the_build_makes_the_whole_image_encode_bytes_with_the_software_compressor() {
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_compressor(Arc::new(SoftwareCompressor));
        let tile = built(build(&encoder, Arc::new(NoiseSource::new(7))));
        assert_same_bytes(&tile.dds, &reference(&encoder, 7));
    }

    /// Shorter chains: rows only (5, 7) and rows plus a short tail (9).
    #[test]
    fn shorter_chains_make_the_whole_image_encode_bytes() {
        for count in [5, 7, 9] {
            let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(count);
            let tile = built(build(&encoder, Arc::new(NoiseSource::new(count as u32))));
            assert_same_bytes(&tile.dds, &reference(&encoder, count as u32));
        }
    }

    #[test]
    fn a_build_stopped_before_it_starts_fills_nothing() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let source = Arc::new(NoiseSource::new(1));
        let stop = CancellationToken::new();
        stop.cancel();
        let outcome = encoder
            .chunk_row_build(Arc::clone(&source) as Arc<dyn ChunkRowSource>, stop)
            .unwrap()
            .run()
            .unwrap();
        assert!(matches!(outcome, ChunkRowOutcome::Stopped));
        assert_eq!(source.fill_counts(), vec![0; CHUNK_ROWS as usize]);
    }

    /// A stop lands while chunk row 3 is filled: that row is finished, no
    /// other is started.
    #[test]
    fn a_stop_ends_the_build_between_chunk_rows() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let stop = CancellationToken::new();
        let source = Arc::new(Hooked {
            inner: NoiseSource::new(2),
            at_row: 3,
            hook: Box::new({
                let stop = stop.clone();
                move || stop.cancel()
            }),
        });
        let outcome = encoder
            .chunk_row_build(Arc::clone(&source) as Arc<dyn ChunkRowSource>, stop)
            .unwrap()
            .run()
            .unwrap();
        assert!(matches!(outcome, ChunkRowOutcome::Stopped));
        let filled: u32 = source.inner.fill_counts().iter().sum();
        assert_eq!(filled, 4, "rows 0 to 3");
    }

    #[test]
    fn an_unsupported_format_is_refused_before_any_row_is_filled() {
        let source = Arc::new(NoiseSource::new(3));
        let result = DdsEncoder::new(DdsFormat::BC3).chunk_row_build(
            Arc::clone(&source) as Arc<dyn ChunkRowSource>,
            CancellationToken::new(),
        );
        assert!(matches!(result, Err(DdsError::UnsupportedFormat(_))));
        assert_eq!(source.fill_counts(), vec![0; CHUNK_ROWS as usize]);
    }

    /// A helper that takes every chunk row before the owner starts: the
    /// owner places all 16 from the channel.
    #[test]
    fn rows_built_by_a_helper_are_placed_by_the_owner() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let source = Arc::new(NoiseSource::new(450));
        let build = encoder
            .chunk_row_build(
                Arc::clone(&source) as Arc<dyn ChunkRowSource>,
                CancellationToken::new(),
            )
            .unwrap();
        build.helper().run();
        let tile = built(build.run().unwrap());
        assert_same_bytes(&tile.dds, &reference(&encoder, 450));
        assert_eq!(source.fill_counts(), vec![1; CHUNK_ROWS as usize]);
    }

    /// A helper takes rows while the owner is in the middle of one: hooked
    /// into the owner's fill of chunk row 3, it takes rows 4 to 15 before
    /// the owner has finished row 3, and the owner places them as they
    /// come. The file is the whole-image encode's, each row built once.
    /// Catches: a row built twice or not at all when the owner and a helper
    /// share the rows, a helper's row in another's place.
    #[test]
    fn rows_split_between_the_owner_and_a_helper_make_the_same_bytes() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let slot: Arc<std::sync::Mutex<Option<ChunkRowHelper>>> = Arc::default();
        let source = Arc::new(Hooked {
            inner: NoiseSource::new(451),
            at_row: 3,
            hook: Box::new({
                let slot = Arc::clone(&slot);
                move || {
                    let helper = slot.lock().unwrap().take();
                    if let Some(helper) = helper {
                        helper.run();
                    }
                }
            }),
        });
        let build = encoder
            .chunk_row_build(
                Arc::clone(&source) as Arc<dyn ChunkRowSource>,
                CancellationToken::new(),
            )
            .unwrap();
        *slot.lock().unwrap() = Some(build.helper());
        let tile = built(build.run().unwrap());
        assert!(slot.lock().unwrap().is_none(), "the helper ran");
        assert_same_bytes(&tile.dds, &reference(&encoder, 451));
        assert_eq!(source.inner.fill_counts(), vec![1; CHUNK_ROWS as usize]);
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn helpers_on_their_own_threads_make_the_same_bytes() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let want = reference(&encoder, 451);
        for helpers in [1, 2, 4] {
            let source = Arc::new(NoiseSource::new(451));
            let build = encoder
                .chunk_row_build(
                    Arc::clone(&source) as Arc<dyn ChunkRowSource>,
                    CancellationToken::new(),
                )
                .unwrap();
            let handles: Vec<ChunkRowHelper> = (0..helpers).map(|_| build.helper()).collect();
            let tile = std::thread::scope(|scope| {
                for helper in handles {
                    scope.spawn(move || helper.run());
                }
                built(build.run().unwrap())
            });
            assert_same_bytes(&tile.dds, &want);
            assert_eq!(
                source.fill_counts(),
                vec![1; CHUNK_ROWS as usize],
                "{helpers} helpers"
            );
        }
    }

    /// The owner finished every row before the helper ran: it fills nothing.
    #[test]
    fn a_helper_with_no_row_left_does_nothing() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let source = Arc::new(NoiseSource::new(452));
        let build = encoder
            .chunk_row_build(
                Arc::clone(&source) as Arc<dyn ChunkRowSource>,
                CancellationToken::new(),
            )
            .unwrap();
        let helper = build.helper();
        built(build.run().unwrap());
        helper.run();
        assert_eq!(source.fill_counts(), vec![1; CHUNK_ROWS as usize]);
    }

    /// A helper that panics in the middle of chunk row 5 fails the build;
    /// the owner does not wait for that row forever. The helper dies on
    /// this thread, its unwind dropping what it held, as a helper's thread
    /// does when it dies.
    #[test]
    fn a_helper_that_panics_fails_the_build() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let source = Arc::new(Hooked {
            inner: NoiseSource::new(453),
            at_row: 5,
            hook: Box::new(|| panic!("source failed (test)")),
        });
        let build = encoder
            .chunk_row_build(source, CancellationToken::new())
            .unwrap();
        let helper = build.helper();
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| helper.run()));
        assert!(died.is_err(), "the helper panicked");
        assert!(matches!(build.run(), Err(DdsError::CompressionFailed(_))));
    }

    /// A stop while a helper fills chunk row 2: it finishes that row, takes
    /// no other, and the owner reports the build stopped.
    #[test]
    fn a_stop_reaches_helpers_between_chunk_rows() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let stop = CancellationToken::new();
        let source = Arc::new(Hooked {
            inner: NoiseSource::new(454),
            at_row: 2,
            hook: Box::new({
                let stop = stop.clone();
                move || stop.cancel()
            }),
        });
        let build = encoder
            .chunk_row_build(Arc::clone(&source) as Arc<dyn ChunkRowSource>, stop)
            .unwrap();
        build.helper().run();
        assert!(matches!(build.run().unwrap(), ChunkRowOutcome::Stopped));
        let filled: u32 = source.inner.fill_counts().iter().sum();
        assert_eq!(filled, 3, "rows 0 to 2");
    }

    /// Fails its first call, then compresses as ISPC does.
    struct FailsFirst(AtomicU32);

    impl ImageCompressor for FailsFirst {
        fn compress(&self, image: &RgbaImage, format: DdsFormat) -> Result<Vec<u8>, DdsError> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(DdsError::CompressionFailed("refused (test)".into()));
            }
            IspcCompressor.compress(image, format)
        }
        fn name(&self) -> &str {
            "fails-first"
        }
    }

    /// A compressor error fails the build, on the owner and on a helper:
    /// here the helper's first row fails, the owner's rows succeed, and the
    /// owner reports the helper's error.
    #[test]
    fn a_compressor_error_fails_the_build_on_the_owner_and_on_a_helper() {
        let owner_only = DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(FailsFirst(AtomicU32::new(0))));
        let result = owner_only
            .chunk_row_build(Arc::new(NoiseSource::new(5)), CancellationToken::new())
            .unwrap()
            .run();
        assert_eq!(
            result.unwrap_err(),
            DdsError::CompressionFailed("refused (test)".into())
        );

        let with_helper = DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(FailsFirst(AtomicU32::new(0))));
        let build = with_helper
            .chunk_row_build(Arc::new(NoiseSource::new(5)), CancellationToken::new())
            .unwrap();
        build.helper().run();
        assert_eq!(
            build.run().unwrap_err(),
            DdsError::CompressionFailed("refused (test)".into())
        );
    }

    /// A helper's error ends the owner's build within one of its own rows:
    /// the helper fails chunk row 0 and stops, the owner builds row 1, finds
    /// the error waiting and returns it with 14 rows still to take.
    #[test]
    fn a_helpers_error_stops_the_owner_within_one_row() {
        let encoder = DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(FailsFirst(AtomicU32::new(0))));
        let source = Arc::new(NoiseSource::new(6));
        let build = encoder
            .chunk_row_build(
                Arc::clone(&source) as Arc<dyn ChunkRowSource>,
                CancellationToken::new(),
            )
            .unwrap();
        build.helper().run();
        assert_eq!(
            build.run().unwrap_err(),
            DdsError::CompressionFailed("refused (test)".into())
        );
        let filled: u32 = source.fill_counts().iter().sum();
        assert_eq!(filled, 2, "the helper's row 0 and the owner's row 1");
    }

    // ------------------------------------------------------------------
    // The canvas, assembled a chunk row at a time (#475)
    // ------------------------------------------------------------------

    /// The owner alone, and the owner with one, two and four helpers on
    /// threads of their own, make the canvas `assemble_canvas` makes, each
    /// chunk row filled once. Catches: a row filled twice or not at all, a
    /// row in another row's place, the rows joined out of order.
    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn a_canvas_assembled_with_helpers_is_the_one_assemble_canvas_makes() {
        let want = assemble_canvas(&NoiseSource::new(455));
        for helpers in [0, 1, 2, 4] {
            let source = Arc::new(NoiseSource::new(455));
            let canvas =
                canvas_with_helpers(Arc::clone(&source) as Arc<dyn ChunkRowSource>, helpers);
            assert_eq!(canvas.image.dimensions(), (TILE_PIXELS, TILE_PIXELS));
            assert_same_bytes(canvas.image.as_raw(), want.as_raw());
            assert_eq!(
                source.fill_counts(),
                vec![1; CHUNK_ROWS as usize],
                "{helpers} helpers"
            );
            assert!(canvas.fill > Duration::ZERO, "{helpers} helpers");
        }
    }

    /// A canvas helper takes rows while the owner is in the middle of one:
    /// hooked into the owner's fill of chunk row 3, it fills rows 4 to 15
    /// before the owner has finished row 3. The canvas is the one
    /// `assemble_canvas` makes, each row filled once.
    /// Catches: a row filled twice or not at all when the owner and a
    /// helper share the rows, a helper's row joined out of place.
    #[test]
    fn rows_split_between_the_owner_and_a_canvas_helper_make_the_assemble_canvas_bytes() {
        let slot: Arc<std::sync::Mutex<Option<CanvasHelper>>> = Arc::default();
        let source = Arc::new(Hooked {
            inner: NoiseSource::new(455),
            at_row: 3,
            hook: Box::new({
                let slot = Arc::clone(&slot);
                move || {
                    let helper = slot.lock().unwrap().take();
                    if let Some(helper) = helper {
                        helper.run();
                    }
                }
            }),
        });
        let assembly = CanvasAssembly::new(
            Arc::clone(&source) as Arc<dyn ChunkRowSource>,
            CancellationToken::new(),
        );
        *slot.lock().unwrap() = Some(assembly.helper());
        let CanvasOutcome::Assembled(canvas) = assembly.run().unwrap() else {
            panic!("the assembly stopped");
        };
        assert!(slot.lock().unwrap().is_none(), "the helper ran");
        assert_same_bytes(
            canvas.image.as_raw(),
            assemble_canvas(&NoiseSource::new(455)).as_raw(),
        );
        assert_eq!(source.inner.fill_counts(), vec![1; CHUNK_ROWS as usize]);
    }

    /// A helper that takes every chunk row before the owner starts: the
    /// owner joins all 16 from the channel.
    #[test]
    fn rows_filled_by_a_canvas_helper_are_joined_by_the_owner() {
        let source = Arc::new(NoiseSource::new(456));
        let assembly = CanvasAssembly::new(
            Arc::clone(&source) as Arc<dyn ChunkRowSource>,
            CancellationToken::new(),
        );
        assembly.helper().run();
        assert_eq!(
            source.fill_counts(),
            vec![1; CHUNK_ROWS as usize],
            "the helper filled every row before the owner ran"
        );
        let CanvasOutcome::Assembled(canvas) = assembly.run().unwrap() else {
            panic!("the assembly stopped");
        };
        assert_same_bytes(
            canvas.image.as_raw(),
            assemble_canvas(&NoiseSource::new(456)).as_raw(),
        );
        assert_eq!(source.fill_counts(), vec![1; CHUNK_ROWS as usize]);
    }

    /// Every chunk row is filled where it lies in the canvas that comes
    /// out, by the owner and by a helper alike: nothing is copied into
    /// place, and the canvas is the one allocation the rows were cut from.
    /// Catches: rows filled into buffers of their own, the canvas copied
    /// when its rows are joined.
    #[test]
    fn each_chunk_row_is_filled_in_its_place_in_the_canvas() {
        for helper_first in [false, true] {
            let source = Arc::new(Placed::new(457));
            let assembly = CanvasAssembly::new(
                Arc::clone(&source) as Arc<dyn ChunkRowSource>,
                CancellationToken::new(),
            );
            if helper_first {
                assembly.helper().run();
                assert_eq!(
                    source.inner.fill_counts(),
                    vec![1; CHUNK_ROWS as usize],
                    "the helper filled every row before the owner ran"
                );
            }
            let CanvasOutcome::Assembled(canvas) = assembly.run().unwrap() else {
                panic!("the assembly stopped");
            };
            assert_eq!(source.inner.fill_counts(), vec![1; CHUNK_ROWS as usize]);
            assert!(source.in_one_canvas(), "helper first: {helper_first}");
            assert_eq!(
                source.row_address(0),
                canvas.image.as_raw().as_ptr() as u64,
                "the canvas that came out, helper first: {helper_first}"
            );
            assert_eq!(canvas.image.as_raw().capacity(), CANVAS_LEN);
        }
    }

    #[test]
    fn an_assembly_stopped_before_it_starts_fills_nothing() {
        let source = Arc::new(NoiseSource::new(458));
        let stop = CancellationToken::new();
        stop.cancel();
        let outcome = CanvasAssembly::new(Arc::clone(&source) as Arc<dyn ChunkRowSource>, stop)
            .run()
            .unwrap();
        assert!(matches!(outcome, CanvasOutcome::Stopped));
        assert_eq!(source.fill_counts(), vec![0; CHUNK_ROWS as usize]);
    }

    /// A stop lands while the owner fills chunk row 3, and in a second
    /// assembly while a helper fills chunk row 2: that row is finished, no
    /// other is started, and the owner reports the assembly stopped.
    #[test]
    fn a_stop_ends_the_assembly_between_chunk_rows() {
        for (at_row, helper_first) in [(3, false), (2, true)] {
            let stop = CancellationToken::new();
            let source = Arc::new(Hooked {
                inner: NoiseSource::new(459),
                at_row,
                hook: Box::new({
                    let stop = stop.clone();
                    move || stop.cancel()
                }),
            });
            let assembly =
                CanvasAssembly::new(Arc::clone(&source) as Arc<dyn ChunkRowSource>, stop);
            let filled = || source.inner.fill_counts().iter().sum::<u32>();
            if helper_first {
                assembly.helper().run();
                assert_eq!(filled(), at_row + 1, "the helper filled rows 0 to {at_row}");
            }
            assert!(matches!(assembly.run().unwrap(), CanvasOutcome::Stopped));
            assert_eq!(filled(), at_row + 1, "rows 0 to {at_row}");
        }
    }

    /// The owner filled every row before the helper ran: it fills nothing.
    #[test]
    fn a_canvas_helper_with_no_row_left_does_nothing() {
        let source = Arc::new(NoiseSource::new(460));
        let assembly = CanvasAssembly::new(
            Arc::clone(&source) as Arc<dyn ChunkRowSource>,
            CancellationToken::new(),
        );
        let helper = assembly.helper();
        assert!(matches!(
            assembly.run().unwrap(),
            CanvasOutcome::Assembled(_)
        ));
        helper.run();
        assert_eq!(source.fill_counts(), vec![1; CHUNK_ROWS as usize]);
    }

    /// A helper that panics in the middle of chunk row 5 fails the
    /// assembly; the owner does not wait for that row forever. The helper
    /// dies on this thread, its unwind dropping what it held.
    #[test]
    fn a_canvas_helper_that_panics_fails_the_assembly() {
        let source = Arc::new(Hooked {
            inner: NoiseSource::new(461),
            at_row: 5,
            hook: Box::new(|| panic!("source failed (test)")),
        });
        let assembly = CanvasAssembly::new(source, CancellationToken::new());
        let helper = assembly.helper();
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| helper.run()));
        assert!(died.is_err(), "the helper panicked");
        assert!(matches!(
            assembly.run(),
            Err(DdsError::CompressionFailed(_))
        ));
    }
}
