//! DDS encoder - main API for encoding images to DDS format.
//!
//! The encoder holds two things:
//! - the CPU compressor, always set: an [`ImageCompressor`] (ISPC, Software)
//!   that compresses one level at a time through [`compress_level_into`],
//!   each straight into its place in one buffer of the file's exact size; the
//!   encoder manages mipmap iteration via [`MipmapStream`].
//! - the GPU backend, optional: a [`MipmapCompressor`] (GPU channel) that owns
//!   the full mipmap pipeline; the encoder only handles DDS header assembly.
//!   The CPU compressor is its fallback: an image the backend hands back
//!   ([`ChainOutcome::Returned`]: a failed GPU, or a tile that waited past
//!   its deadline, #420) is encoded with it through the same in-place loop,
//!   so the file is byte for byte the CPU compressor's.
//!
//! # Waiting without a thread (#422)
//!
//! [`DdsEncoder::encode`] does the whole encode on the calling thread.
//! A job encodes in two steps instead: [`DdsEncoder::encode_awaiting`] awaits
//! the GPU backend (the GPU channel), so no thread waits for it, and
//! answers [`AwaitedEncode::Cpu`] for what is left to compute on the CPU
//! (everything, with no GPU backend; an image the backend handed back),
//! which [`DdsEncoder::encode_on_cpu`] encodes on a blocking thread.

use crate::dds::chunk_row::{ChunkRowBuild, ChunkRowSource, TILE_PIXELS};
use crate::dds::compressor::{
    compress_level_into, default_compressor, ChainOutcome, ImageCompressor, MipmapCompressor,
};
use crate::dds::compute::{GpuTicket, Scheduler};
use crate::dds::gpu_channel::{GpuLane, RequestExtras, TileOutcome, YieldedTile};
use crate::dds::gpu_upload::SlotClaim;
use crate::dds::layout;
use crate::dds::mipmap::MipmapStream;
use crate::dds::types::{DdsError, DdsFormat, DdsHeader};
use image::RgbaImage;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// What [`DdsEncoder::encode_awaiting`] came to (#422).
pub enum AwaitedEncode {
    /// The DDS file: the GPU backend encoded the chain.
    Encoded(Vec<u8>),
    /// CPU work is left: [`DdsEncoder::encode_on_cpu`] encodes this image,
    /// on a blocking thread. The whole encode, with no GPU backend; with a
    /// GPU backend, an image it handed back (#420).
    Cpu(RgbaImage),
    /// The job was cancelled before the backend started on the image, or
    /// before the CPU took over an image it handed back: nothing was
    /// encoded, as nothing is paid for yet.
    Cancelled,
}

/// What [`DdsEncoder::encode_on_gpu`] came to (#475, #486).
pub enum GpuEncode {
    /// Answered, as [`DdsEncoder::encode_awaiting`] answers.
    Done(AwaitedEncode),
    /// The tile gave its upload slot to a demand tile before the GPU began
    /// it (#486), a prefetch tile written ahead only. Nothing was encoded
    /// and nothing failed: with the same ticket, claim a slot again, write
    /// level 0 again and send again.
    Yielded {
        /// The image, as it was sent.
        image: RgbaImage,
        /// The tile's ticket, its place on the GPU kept.
        ticket: GpuTicket,
    },
}

impl std::fmt::Debug for GpuEncode {
    /// A yielded image by its size: its pixels would fill the screen.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Done(awaited) => f.debug_tuple("Done").field(awaited).finish(),
            Self::Yielded { image, ticket } => f
                .debug_struct("Yielded")
                .field(
                    "image",
                    &format_args!("{}x{}", image.width(), image.height()),
                )
                .field("ticket", ticket)
                .finish(),
        }
    }
}

impl std::fmt::Debug for AwaitedEncode {
    /// An image by its size: its pixels would fill the screen.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encoded(data) => f
                .debug_tuple("Encoded")
                .field(&format_args!("{} bytes", data.len()))
                .finish(),
            Self::Cpu(image) => f
                .debug_tuple("Cpu")
                .field(&format_args!("{}x{}", image.width(), image.height()))
                .finish(),
            Self::Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl std::fmt::Debug for DdsEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DdsEncoder")
            .field("format", &self.format)
            .field("mipmap_count", &self.mipmap_count)
            .field("cpu", &self.cpu.name())
            .field("gpu", &self.gpu.as_ref().map(|gpu| gpu.name()))
            .field(
                "scheduled",
                &self.scheduled.as_ref().map(|(_, lane)| lane.name()),
            )
            .finish()
    }
}

/// DDS encoder configuration.
pub struct DdsEncoder {
    format: DdsFormat,
    mipmap_count: Option<usize>,
    /// The CPU compressor: always set, and the GPU backend's fallback.
    cpu: Arc<dyn ImageCompressor>,
    /// The GPU backend, when there is one.
    gpu: Option<Arc<dyn MipmapCompressor>>,
    /// The compute scheduler and this encoder's lane (#475): when set, the
    /// encode port routes each tile to the CPU or a GPU.
    scheduled: Option<(Arc<Scheduler>, GpuLane)>,
}

impl DdsEncoder {
    /// Create a new DDS encoder with the specified format.
    ///
    /// Uses the default ISPC SIMD compressor for block compression.
    /// By default, generates full mipmap chain down to 1×1.
    pub fn new(format: DdsFormat) -> Self {
        Self {
            format,
            mipmap_count: None,
            cpu: default_compressor(),
            gpu: None,
            scheduled: None,
        }
    }

    /// Use a specific CPU compressor (ISPC, Software).
    ///
    /// Called after [`with_mipmap_compressor`](Self::with_mipmap_compressor),
    /// it keeps the GPU backend and replaces its fallback.
    ///
    /// The encoder manages mipmap iteration internally via [`MipmapStream`].
    ///
    /// # Example
    ///
    /// ```ignore
    /// use xearthlayer::dds::{DdsEncoder, DdsFormat, SoftwareCompressor};
    /// use std::sync::Arc;
    ///
    /// let encoder = DdsEncoder::new(DdsFormat::BC1)
    ///     .with_compressor(Arc::new(SoftwareCompressor));
    /// ```
    pub fn with_compressor(mut self, compressor: Arc<dyn ImageCompressor>) -> Self {
        self.cpu = compressor;
        self
    }

    /// Use a GPU backend that owns the full pipeline, and
    /// `fallback` for the images it hands back.
    ///
    /// The backend receives the source image and returns compressed data
    /// for all mipmap levels. This avoids per-level channel round-trips
    /// for GPU-based compression. An image the backend does not take
    /// ([`ChainOutcome::Returned`]: the GPU worker failed, is gone or gave
    /// up on the queue, #420)
    /// is encoded with `fallback` as [`with_compressor`](Self::with_compressor)
    /// would encode it.
    pub fn with_mipmap_compressor(
        mut self,
        compressor: Arc<dyn MipmapCompressor>,
        fallback: Arc<dyn ImageCompressor>,
    ) -> Self {
        self.gpu = Some(compressor);
        self.cpu = fallback;
        self
    }

    /// The size of the DDS file an encode of a `width` x `height` image makes:
    /// what FUSE reports as `st_size` (`XEarthLayerService::expected_dds_size`).
    pub fn expected_size(&self, width: u32, height: u32) -> usize {
        layout::file_len(
            width,
            height,
            self.resolve_mipmap_count(width, height) as u32,
            self.format,
        )
    }

    /// The format this encoder writes.
    pub fn format(&self) -> DdsFormat {
        self.format
    }

    /// Whether a GPU backend is set.
    pub fn has_gpu(&self) -> bool {
        self.gpu.is_some()
    }

    /// Set specific number of mipmap levels to generate.
    pub fn with_mipmap_count(mut self, count: usize) -> Self {
        self.mipmap_count = Some(count);
        self
    }

    /// Encode RGBA image to DDS format.
    ///
    /// Takes ownership of the source image to avoid cloning. Mipmap levels
    /// are generated and compressed incrementally — only one uncompressed
    /// level is held in memory at a time.
    ///
    /// # Arguments
    ///
    /// * `image` - Source RGBA image (ownership transferred)
    ///
    /// # Returns
    ///
    /// Complete DDS file as bytes (header + compressed data). From the
    /// CPU compressor the `Vec` has no spare capacity, so
    /// `Bytes::from` adopts exactly the file (#393).
    ///
    /// # Errors
    ///
    /// Returns error if image dimensions are invalid or compression fails.
    ///
    /// Jobs encode through `TextureEncoderAsync::encode`, which is awaited
    /// so the GPU parks no thread; this synchronous form is for blocking
    /// threads and tests.
    pub fn encode(&self, image: RgbaImage) -> Result<Vec<u8>, DdsError> {
        let (width, height) = image.dimensions();
        let count = self.levels_for(width, height)?;
        match &self.gpu {
            Some(gpu) => self.encode_with_mipmap_compressor(
                gpu,
                self.cpu.as_ref(),
                image,
                width,
                height,
                count,
            ),
            None => self.encode_mipmap_stream(self.cpu.as_ref(), image, width, height, count),
        }
    }

    /// The first step of a job's encode (#422): with a GPU backend, its
    /// chain, awaited ([`MipmapCompressor::submit_mipmap_chain`]) so that no
    /// thread waits for it, with `cancel` the job's token. Answers the file,
    /// the CPU work left ([`AwaitedEncode::Cpu`]: the whole encode with no
    /// GPU backend, or an image the backend handed back), or
    /// [`AwaitedEncode::Cancelled`]: the backend skipped the image for a
    /// cancelled job, or handed it back after the job was cancelled, when
    /// the CPU encode it would need is not paid for either.
    ///
    /// With no GPU backend nothing is checked here: [`encode_on_cpu`]
    /// checks as [`encode`](Self::encode) does.
    ///
    /// [`encode_on_cpu`]: Self::encode_on_cpu
    pub async fn encode_awaiting(
        &self,
        image: RgbaImage,
        cancel: &CancellationToken,
    ) -> Result<AwaitedEncode, DdsError> {
        let Some(compressor) = &self.gpu else {
            return Ok(AwaitedEncode::Cpu(image));
        };
        let (width, height) = image.dimensions();
        let count = self.levels_for(width, height)?;
        debug!(
            width,
            height,
            mipmap_count = count,
            format = ?self.format,
            backend = compressor.name(),
            "Awaiting the mipmap chain from MipmapCompressor"
        );
        let output = self.file_buffer(width, height, count);
        match compressor
            .submit_mipmap_chain(image, self.format, count, output, cancel.clone())
            .await?
        {
            ChainOutcome::Compressed(file) => Ok(AwaitedEncode::Encoded(self.backend_file(
                compressor.name(),
                width,
                height,
                count,
                file,
            )?)),
            ChainOutcome::Returned { image, reason } => {
                debug!(
                    backend = compressor.name(),
                    reason = %reason,
                    cancelled = cancel.is_cancelled(),
                    "MipmapCompressor handed the image back"
                );
                // Handed back unencoded: for a cancelled job the CPU encode
                // is not paid for yet either.
                Ok(if cancel.is_cancelled() {
                    AwaitedEncode::Cancelled
                } else {
                    AwaitedEncode::Cpu(image)
                })
            }
            ChainOutcome::Cancelled => Ok(AwaitedEncode::Cancelled),
        }
    }

    /// The CPU step of a job's encode (#422), for an image
    /// [`encode_awaiting`](Self::encode_awaiting) answered
    /// [`AwaitedEncode::Cpu`]: the CPU compressor's encode, byte for byte what
    /// that compressor alone makes (with no GPU backend, that is
    /// [`encode`](Self::encode)'s). CPU work: run it on a blocking thread.
    pub fn encode_on_cpu(&self, image: RgbaImage) -> Result<Vec<u8>, DdsError> {
        let (width, height) = image.dimensions();
        let count = self.levels_for(width, height)?;
        self.encode_mipmap_stream(self.cpu.as_ref(), image, width, height, count)
    }

    /// Starts the chunk-row build (#449) of a 4096 x 4096 tile whose chunk
    /// rows `source` fills, with the CPU compressor, the GPU backend unused.
    /// `stop` stops it between chunk rows: the executor's shutdown token,
    /// never a job's. Run it with [`ChunkRowBuild::run`] on a blocking thread.
    ///
    /// # Errors
    ///
    /// An unsupported format, before any chunk row is filled.
    pub fn chunk_row_build(
        &self,
        source: Arc<dyn ChunkRowSource>,
        stop: CancellationToken,
    ) -> Result<ChunkRowBuild, DdsError> {
        let count = self.levels_for(TILE_PIXELS, TILE_PIXELS)?;
        let file = self.file_buffer(TILE_PIXELS, TILE_PIXELS, count);
        Ok(ChunkRowBuild::new(
            source,
            Arc::clone(&self.cpu),
            self.format,
            count,
            file,
            stop,
        ))
    }

    /// The same encoder, routing each tile of `lane` through `scheduler`
    /// (#475). Its CPU compressor is the CPU unit's, and the fallback for
    /// anything a GPU hands back.
    pub fn with_scheduler(mut self, scheduler: Arc<Scheduler>, lane: GpuLane) -> Self {
        self.scheduled = Some((scheduler, lane));
        self
    }

    /// The scheduler and lane, when the encoder routes its tiles.
    pub fn scheduled(&self) -> Option<(&Arc<Scheduler>, GpuLane)> {
        self.scheduled
            .as_ref()
            .map(|(scheduler, lane)| (scheduler, *lane))
    }

    /// Sends `image` to the GPU `ticket` names (#475), with its place there
    /// and, when its caller wrote level 0 into it, its upload `slot`
    /// (#486), and awaits it: the file, the image back for the CPU, or
    /// `Cancelled`, as [`encode_awaiting`](Self::encode_awaiting) answers;
    /// or the image and the ticket back, for a prefetch tile whose slot
    /// went to a demand tile ([`GpuEncode::Yielded`]).
    pub async fn encode_on_gpu(
        &self,
        mut ticket: GpuTicket,
        image: RgbaImage,
        slot: Option<SlotClaim>,
        cancel: &CancellationToken,
    ) -> Result<GpuEncode, DdsError> {
        let (width, height) = image.dimensions();
        let count = self.levels_for(width, height)?;
        let output = self.file_buffer(width, height, count);
        let extras = RequestExtras {
            reservation: ticket.take_reservation(),
            slot,
        };
        let channel = ticket.channel();
        let outcome = match channel
            .submit_tile(image, self.format, count, output, cancel.clone(), extras)
            .await?
        {
            TileOutcome::Answered(outcome) => outcome,
            TileOutcome::Yielded(YieldedTile { image, reservation }) => {
                ticket.keep_reservation(reservation);
                return Ok(GpuEncode::Yielded { image, ticket });
            }
        };
        Ok(GpuEncode::Done(match outcome {
            ChainOutcome::Compressed(file) => AwaitedEncode::Encoded(self.backend_file(
                channel.name(),
                width,
                height,
                count,
                file,
            )?),
            ChainOutcome::Returned { image, reason } => {
                debug!(gpu = ticket.gpu(), reason = %reason, "GPU unit handed the tile back");
                if cancel.is_cancelled() {
                    AwaitedEncode::Cancelled
                } else {
                    AwaitedEncode::Cpu(image)
                }
            }
            ChainOutcome::Cancelled => AwaitedEncode::Cancelled,
        }))
    }

    /// The level count of a `width` x `height` encode, after the checks
    /// every encode makes before any downsampling or hand-off to a backend:
    /// a supported format (#395) and a non-empty image.
    fn levels_for(&self, width: u32, height: u32) -> Result<usize, DdsError> {
        self.format.ensure_supported()?;
        if width == 0 || height == 0 {
            return Err(DdsError::InvalidDimensions(width, height));
        }
        Ok(self.resolve_mipmap_count(width, height))
    }

    /// Compress an image with its first `count` mipmap levels using a
    /// streaming pipeline, into one buffer.
    ///
    /// The file's size is known before the first level is compressed
    /// ([`layout::file_len`]), so the output is allocated once at exactly
    /// that size, the header written into its first [`layout::HEADER_LEN`]
    /// bytes and each level compressed straight into its own slice. The
    /// returned `Vec`'s capacity is its length: `Bytes::from` adopts the
    /// allocation whole, so spare capacity would be cached with the tile
    /// (#393: grown by appending, a 4096 tile held 16 MiB for 10.67 MiB,
    /// and every level was compressed to a buffer of its own and copied).
    ///
    /// Each mipmap level is built over the previous one in the source's own
    /// buffer and compressed before the next is built, so only one
    /// uncompressed level lives in memory at a time, in the one buffer of
    /// level 0.
    fn encode_mipmap_stream(
        &self,
        compressor: &dyn ImageCompressor,
        image: RgbaImage,
        width: u32,
        height: u32,
        count: usize,
    ) -> Result<Vec<u8>, DdsError> {
        // `count` is a level count `layout::chain_levels` resolved, a u32.
        let mut output = self.file_buffer(width, height, count);
        let payload = &mut output[layout::HEADER_LEN..];

        debug!(
            width,
            height,
            mipmap_count = count,
            format = ?self.format,
            "Starting fused mipmap encode pipeline"
        );

        compress_chain_into(
            compressor,
            MipmapStream::new(image, count),
            self.format,
            payload,
        )?;

        debug!(
            total_dds_bytes = output.len(),
            "Fused mipmap encode complete"
        );

        Ok(output)
    }

    /// The DDS file of a `width` x `height` encode with `count` levels,
    /// allocated once at its exact size ([`layout::file_len`]) with the
    /// header written: the levels are written into it in place, by the CPU
    /// (#393) or the GPU backend (#423), so its `Vec` has no spare capacity
    /// and `Bytes::from` adopts it whole.
    fn file_buffer(&self, width: u32, height: u32, count: usize) -> Vec<u8> {
        // `count` is a level count `layout::chain_levels` resolved, a u32.
        let levels = count as u32;
        let mut output = vec![0; layout::file_len(width, height, levels, self.format)];
        output[..layout::HEADER_LEN]
            .copy_from_slice(&DdsHeader::new(width, height, levels, self.format).to_bytes());
        output
    }

    /// The file the GPU backend returned: the one it was given, filled.
    /// Any other length is an error, never a file (#423).
    fn backend_file(
        &self,
        backend: &str,
        width: u32,
        height: u32,
        count: usize,
        file: Vec<u8>,
    ) -> Result<Vec<u8>, DdsError> {
        let expected = layout::file_len(width, height, count as u32, self.format);
        if file.len() != expected {
            return Err(DdsError::CompressionFailed(format!(
                "{backend} returned a {}-byte file for a {expected}-byte DDS",
                file.len()
            )));
        }
        debug!(
            backend,
            total_dds_bytes = file.len(),
            "MipmapCompressor encode complete"
        );
        Ok(file)
    }

    /// Resolve the number of mipmap levels to generate for an image of the
    /// given dimensions, respecting any explicit `mipmap_count` override.
    ///
    /// When no explicit count is set, counts levels from full size down to 1×1.
    ///
    /// An explicit override is clamped to the full chain length
    /// ([`layout::chain_levels`]). Without the clamp a caller asking for more
    /// levels than the dimensions allow would write that number into the DDS
    /// header while [`MipmapStream`] silently stopped at 1×1, leaving the
    /// header over-declaring what the payload contains.
    fn resolve_mipmap_count(&self, width: u32, height: u32) -> usize {
        let requested = self
            .mipmap_count
            .map(|count| u32::try_from(count).unwrap_or(u32::MAX));
        layout::chain_levels(width, height, requested) as usize
    }

    /// Delegate compression to a MipmapCompressor backend.
    ///
    /// The backend owns mipmap generation and compression. This method
    /// only handles DDS header assembly, unless the backend hands the image
    /// back: then `fallback` encodes it ([`encode_mipmap_stream`](Self::encode_mipmap_stream)).
    fn encode_with_mipmap_compressor(
        &self,
        compressor: &Arc<dyn MipmapCompressor>,
        fallback: &dyn ImageCompressor,
        image: RgbaImage,
        width: u32,
        height: u32,
        count: usize,
    ) -> Result<Vec<u8>, DdsError> {
        debug!(
            width,
            height,
            mipmap_count = count,
            format = ?self.format,
            backend = compressor.name(),
            "Delegating mipmap chain to MipmapCompressor"
        );

        let output = self.file_buffer(width, height, count);
        let file = match compressor.compress_mipmap_chain(image, self.format, count, output)? {
            ChainOutcome::Compressed(file) => file,
            ChainOutcome::Returned { image, reason } => {
                debug!(
                    backend = compressor.name(),
                    fallback = fallback.name(),
                    reason = %reason,
                    "MipmapCompressor handed the image back, encoding on the fallback"
                );
                return self.encode_mipmap_stream(fallback, image, width, height, count);
            }
            // No job token reaches the synchronous form.
            ChainOutcome::Cancelled => {
                return Err(DdsError::CompressionFailed(format!(
                    "{} cancelled a synchronous encode",
                    compressor.name()
                )))
            }
        };
        self.backend_file(compressor.name(), width, height, count, file)
    }
}

/// Compress `levels`, largest first, back to back into `payload` with
/// [`compress_level_into`]; together they must fill it exactly.
///
/// The encoder sizes `payload` with [`layout`] and takes its levels from
/// [`MipmapStream`], which agree for any count [`layout::chain_levels`]
/// resolves. Should they ever disagree, this is an error: never a panic, and
/// never a file whose header declares a level its payload holds only as
/// zeros.
pub(crate) fn compress_chain_into(
    compressor: &dyn ImageCompressor,
    mut levels: MipmapStream,
    format: DdsFormat,
    payload: &mut [u8],
) -> Result<(), DdsError> {
    let mut slots = LevelSlots::new(payload, format);
    while let Some(level) = levels.next_level() {
        let (width, height) = level.dimensions();
        let slot = slots.next(width, height)?;
        let len = slot.len();
        compress_level_into(compressor, level, format, slot)?;

        debug!(
            level = slots.written() - 1,
            level_width = width,
            level_height = height,
            uncompressed_bytes = width as usize * height as usize * 4,
            compressed_bytes = len,
            "Compressed mipmap level"
        );
        // The next level is built over this one.
    }
    slots.finish()
}

/// A DDS payload handed out one level's slot at a time, largest level
/// first, each [`layout::level_len`] bytes after the ones before it: where
/// the CPU compresses each level (#393) and the GPU worker copies each level
/// out of its mapped buffer (#423). A level that runs past the payload, and
/// a chain that does not fill it exactly, are errors, never a file whose
/// header declares a level its payload holds only as zeros.
pub(crate) struct LevelSlots<'a> {
    payload: &'a mut [u8],
    format: DdsFormat,
    offset: usize,
    levels: usize,
}

impl<'a> LevelSlots<'a> {
    pub(crate) fn new(payload: &'a mut [u8], format: DdsFormat) -> Self {
        Self {
            payload,
            format,
            offset: 0,
            levels: 0,
        }
    }

    /// The slot of the next level, `width` x `height`.
    pub(crate) fn next(&mut self, width: u32, height: u32) -> Result<&mut [u8], DdsError> {
        let (index, offset, total) = (self.levels, self.offset, self.payload.len());
        let len = layout::level_len(width, height, self.format);
        let slot = self.payload.get_mut(offset..offset + len).ok_or_else(|| {
            DdsError::CompressionFailed(format!(
                "level {index} ({width}x{height}) runs past the {total}-byte payload at {offset}"
            ))
        })?;
        self.offset += len;
        self.levels += 1;
        Ok(slot)
    }

    /// Levels handed out so far.
    pub(crate) fn written(&self) -> usize {
        self.levels
    }

    /// Whether the levels handed out fill the payload exactly.
    pub(crate) fn finish(&self) -> Result<(), DdsError> {
        let (offset, total) = (self.offset, self.payload.len());
        if offset != total {
            return Err(DdsError::CompressionFailed(format!(
                "the mipmap chain filled {offset} of the {total}-byte payload"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::compressor::tests::varied;
    use crate::dds::mipmap::MipmapGenerator;
    use crate::dds::{compress_level, IspcCompressor, SoftwareCompressor};

    #[test]
    fn test_expected_size_4096_bc1_5_mipmaps() {
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(5);
        // 5 levels: 8388608 + 2097152 + 524288 + 131072 + 32768 + 128 header.
        assert_eq!(encoder.expected_size(4096, 4096), 11_174_016);
    }

    #[test]
    fn test_expected_size_256_bc1_no_mipmaps() {
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(1);
        assert_eq!(encoder.expected_size(256, 256), 32_896);
    }

    #[test]
    fn test_expected_size_small_image() {
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(1);
        assert_eq!(encoder.expected_size(4, 4), 136);
    }

    #[test]
    fn expected_size_is_the_length_of_an_encode() {
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(5);
        let dds = encoder.encode(RgbaImage::new(256, 256)).unwrap();
        assert_eq!(dds.len(), encoder.expected_size(256, 256));
    }

    /// With a mipmap backend, the debug output names its fallback too.
    #[test]
    fn debug_names_the_fallback_of_a_mipmap_backend() {
        struct Backend;
        impl MipmapCompressor for Backend {
            fn compress_mipmap_chain(
                &self,
                _image: RgbaImage,
                _format: DdsFormat,
                _mipmap_count: usize,
                output: Vec<u8>,
            ) -> Result<ChainOutcome, DdsError> {
                Ok(ChainOutcome::Compressed(output))
            }
            fn name(&self) -> &str {
                "backend"
            }
        }

        let encoder = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_compressor(Arc::new(Backend), Arc::new(SoftwareCompressor));
        let debug_str = format!("{encoder:?}");
        assert!(debug_str.contains("DdsEncoder"), "{debug_str}");
        assert!(debug_str.contains(r#"cpu: "software""#), "{debug_str}");
        assert!(debug_str.contains(r#"gpu: Some("backend")"#), "{debug_str}");
    }

    #[test]
    fn a_gpu_encoder_encodes_on_cpu_with_its_fallback_and_a_cpu_encoder_with_its_compressor() {
        let image = || varied(64, 64);
        let ispc = DdsEncoder::new(DdsFormat::BC1).with_compressor(Arc::new(IspcCompressor));
        let software =
            DdsEncoder::new(DdsFormat::BC1).with_compressor(Arc::new(SoftwareCompressor));
        /// A GPU backend that must never be reached by `encode_on_cpu`.
        struct Unreachable;
        impl MipmapCompressor for Unreachable {
            fn compress_mipmap_chain(
                &self,
                _: RgbaImage,
                _: DdsFormat,
                _: usize,
                _: Vec<u8>,
            ) -> Result<ChainOutcome, DdsError> {
                panic!("encode_on_cpu reached the GPU backend")
            }
            fn name(&self) -> &str {
                "unreachable"
            }
        }
        let gpu = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_compressor(Arc::new(Unreachable), Arc::new(SoftwareCompressor));
        assert!(gpu.has_gpu() && !software.has_gpu());
        assert_eq!(
            gpu.encode_on_cpu(image()).unwrap(),
            software.encode(image()).unwrap()
        );
        assert_eq!(
            ispc.encode_on_cpu(image()).unwrap(),
            ispc.encode(image()).unwrap()
        );
        assert_eq!(gpu.format(), DdsFormat::BC1);
    }

    #[test]
    fn test_encoder_new() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        assert_eq!(encoder.mipmap_count, None);
    }

    #[test]
    fn test_encoder_with_mipmap_count() {
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(5);
        assert_eq!(encoder.mipmap_count, Some(5));
    }

    #[test]
    fn test_encode_4x4_bc1() {
        let image = RgbaImage::new(4, 4);
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(1);

        let result = encoder.encode(image);
        assert!(result.is_ok());

        let dds = result.unwrap();

        // Header (128) + 1 block (8) = 136 bytes
        assert_eq!(dds.len(), 128 + 8);

        // Check magic
        assert_eq!(&dds[0..4], b"DDS ");
    }

    #[test]
    fn encode_rejects_unsupported_format() {
        let result = DdsEncoder::new(DdsFormat::BC3).encode(RgbaImage::new(4, 4));
        assert!(matches!(result, Err(DdsError::UnsupportedFormat(_))));
    }

    #[test]
    fn encode_rejects_unsupported_format_before_the_mipmap_backend_runs() {
        /// A backend that records whether it was asked to do any work.
        struct Recording(std::sync::atomic::AtomicBool);
        impl MipmapCompressor for Recording {
            fn compress_mipmap_chain(
                &self,
                _image: RgbaImage,
                _format: DdsFormat,
                _mipmap_count: usize,
                output: Vec<u8>,
            ) -> Result<ChainOutcome, DdsError> {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(ChainOutcome::Compressed(output))
            }
            fn name(&self) -> &str {
                "recording"
            }
        }

        let backend = Arc::new(Recording(std::sync::atomic::AtomicBool::new(false)));
        let result = DdsEncoder::new(DdsFormat::BC3)
            .with_mipmap_compressor(
                Arc::clone(&backend) as Arc<dyn MipmapCompressor>,
                Arc::new(IspcCompressor),
            )
            .encode(RgbaImage::new(256, 256));

        assert!(matches!(result, Err(DdsError::UnsupportedFormat(_))));
        assert!(
            !backend.0.load(std::sync::atomic::Ordering::SeqCst),
            "the backend must not be reached for an unsupported format"
        );
    }

    #[test]
    fn test_encode_256x256_bc1() {
        let image = RgbaImage::new(256, 256);
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(1);

        let result = encoder.encode(image);
        assert!(result.is_ok());

        let dds = result.unwrap();

        // 256×256 = 64×64 blocks, each 8 bytes
        // Header (128) + data (32768) = 32896
        assert_eq!(dds.len(), 128 + 32768);
    }

    #[test]
    fn test_encode_with_mipmaps() {
        let image = RgbaImage::new(256, 256);
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(5);

        let result = encoder.encode(image);
        assert!(result.is_ok());

        let dds = result.unwrap();

        // Should have 5 mipmap levels: 256, 128, 64, 32, 16
        // Sizes: 32768 + 8192 + 2048 + 512 + 128 = 43648
        // Total: 128 + 43648 = 43776
        assert_eq!(dds.len(), 43776);
    }

    #[test]
    fn test_encode_zero_dimensions() {
        let image = RgbaImage::new(0, 0);
        let encoder = DdsEncoder::new(DdsFormat::BC1);

        let result = encoder.encode(image);
        assert!(result.is_err());

        match result {
            Err(DdsError::InvalidDimensions(0, 0)) => {}
            _ => panic!("Expected InvalidDimensions error"),
        }
    }

    #[test]
    fn test_compress_with_software_compressor() {
        use crate::dds::SoftwareCompressor;
        use std::sync::Arc;

        let image = RgbaImage::new(256, 256);
        let encoder = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_count(1)
            .with_compressor(Arc::new(SoftwareCompressor));

        let result = encoder.encode(image);
        assert!(result.is_ok());

        let dds = result.unwrap();
        // Header (128) + 64×64 blocks × 8 bytes = 32896
        assert_eq!(dds.len(), 128 + 32768);
    }

    #[test]
    fn test_compress_with_ispc_compressor() {
        use crate::dds::IspcCompressor;
        use std::sync::Arc;

        let image = RgbaImage::new(256, 256);
        let encoder = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_count(1)
            .with_compressor(Arc::new(IspcCompressor));

        let result = encoder.encode(image);
        assert!(result.is_ok());

        let dds = result.unwrap();
        assert_eq!(dds.len(), 128 + 32768);
    }

    #[test]
    fn test_encode_non_power_of_2() {
        // DDS can handle non-power-of-2 dimensions
        let image = RgbaImage::new(100, 100);
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(1);

        let result = encoder.encode(image);
        assert!(result.is_ok());

        // 100×100 requires 25×25 blocks (round up)
        // 25 * 25 * 8 = 5000 bytes data
        let dds = result.unwrap();
        assert_eq!(dds.len(), 128 + 5000);
    }

    #[test]
    fn test_full_encode_4096x4096_bc1() {
        let image = RgbaImage::new(4096, 4096);
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_count(5);

        let result = encoder.encode(image);
        assert!(result.is_ok());

        let dds = result.unwrap();

        // 5 levels: 4096, 2048, 1024, 512, 256
        // 4096: 1024×1024 blocks * 8 = 8388608
        // 2048: 512×512 blocks * 8 = 2097152
        // 1024: 256×256 blocks * 8 = 524288
        // 512: 128×128 blocks * 8 = 131072
        // 256: 64×64 blocks * 8 = 32768
        // Total data: 11173888
        // Header: 128
        // Total: 11174016
        assert_eq!(dds.len(), 128 + 11_173_888);

        // Verify magic
        assert_eq!(&dds[0..4], b"DDS ");
    }

    #[test]
    fn test_fused_encode_matches_pregenerated() {
        let image = RgbaImage::from_fn(256, 256, |x, y| {
            image::Rgba([x as u8, y as u8, (x ^ y) as u8, 255])
        });
        let encoder = DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(crate::dds::IspcCompressor))
            .with_mipmap_count(5);

        // Expected: the header, then each level of a pre-generated chain.
        let mut expected = DdsHeader::new(256, 256, 5, DdsFormat::BC1).to_bytes();
        for level in MipmapGenerator::generate_chain_with_count(&image, 5) {
            let blocks =
                compress_level(&crate::dds::IspcCompressor, &level, DdsFormat::BC1).unwrap();
            expected.extend_from_slice(&blocks);
        }

        // Fused pipeline should produce identical bytes
        let result = encoder.encode(image).unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    fn test_encode_dispatches_to_mipmap_compressor() {
        use crate::dds::compressor::MipmapCompressor;

        struct CapturingMipmapCompressor {
            expected_bc1_data: Vec<u8>,
        }

        impl MipmapCompressor for CapturingMipmapCompressor {
            fn compress_mipmap_chain(
                &self,
                image: RgbaImage,
                format: DdsFormat,
                mipmap_count: usize,
                mut output: Vec<u8>,
            ) -> Result<ChainOutcome, DdsError> {
                assert_eq!(image.dimensions(), (256, 256));
                assert_eq!(format, DdsFormat::BC1);
                assert_eq!(mipmap_count, 5);
                output[crate::dds::layout::HEADER_LEN..].copy_from_slice(&self.expected_bc1_data);
                Ok(ChainOutcome::Compressed(output))
            }

            fn name(&self) -> &str {
                "capturing-mock"
            }
        }

        // Compute expected compressed size: 5 levels of BC1 from 256×256
        // 256: 64×64×8=32768, 128: 32×32×8=8192, 64: 16×16×8=2048,
        // 32: 8×8×8=512, 16: 4×4×8=128
        let data_size = 32768 + 8192 + 2048 + 512 + 128;
        let mock_data = vec![0xAA; data_size];

        let compressor = CapturingMipmapCompressor {
            expected_bc1_data: mock_data.clone(),
        };

        let encoder = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_count(5)
            .with_mipmap_compressor(Arc::new(compressor), Arc::new(IspcCompressor));

        let image = RgbaImage::new(256, 256);
        let result = encoder.encode(image).unwrap();

        // Should be DDS header (128) + mock data
        assert_eq!(result.len(), 128 + data_size);
        // Verify header magic
        assert_eq!(&result[0..4], b"DDS ");
        // Verify our mock data follows the header
        assert_eq!(&result[128..], &mock_data[..]);
    }

    #[test]
    fn test_mipmap_compressor_output_matches_image_compressor() {
        use crate::dds::compressor::{ImageCompressor, MipmapCompressor, SoftwareCompressor};
        use crate::dds::mipmap::MipmapStream;

        /// MipmapCompressor that uses SoftwareCompressor internally,
        /// matching the ImageCompressor path's compression output.
        struct SoftwareMipmapCompressor;

        impl MipmapCompressor for SoftwareMipmapCompressor {
            fn compress_mipmap_chain(
                &self,
                image: RgbaImage,
                format: DdsFormat,
                mipmap_count: usize,
                mut output: Vec<u8>,
            ) -> Result<ChainOutcome, DdsError> {
                let sw = SoftwareCompressor;
                let mut offset = crate::dds::layout::HEADER_LEN;
                let mut levels = MipmapStream::new(image, mipmap_count);
                while let Some(level) = levels.next_level() {
                    let compressed = sw.compress(level, format)?;
                    output[offset..offset + compressed.len()].copy_from_slice(&compressed);
                    offset += compressed.len();
                }
                Ok(ChainOutcome::Compressed(output))
            }

            fn name(&self) -> &str {
                "software-mipmap"
            }
        }

        let image = RgbaImage::new(256, 256);

        // ImageCompressor path (fused MipmapStream loop)
        let image_encoder = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_count(5)
            .with_compressor(Arc::new(SoftwareCompressor));
        let image_result = image_encoder.encode(image.clone()).unwrap();

        // MipmapCompressor path (backend-owned pipeline)
        let mipmap_encoder = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_count(5)
            .with_mipmap_compressor(Arc::new(SoftwareMipmapCompressor), Arc::new(IspcCompressor));
        let mipmap_result = mipmap_encoder.encode(image).unwrap();

        // Byte-for-byte parity
        assert_eq!(image_result, mipmap_result);
    }

    // =========================================================================
    // The fallback for images the GPU backend hands back (#420)
    // =========================================================================

    /// A backend that hands every image back, counting them.
    struct HandsBack(std::sync::atomic::AtomicUsize);

    impl MipmapCompressor for HandsBack {
        fn compress_mipmap_chain(
            &self,
            image: RgbaImage,
            _format: DdsFormat,
            _mipmap_count: usize,
            _output: Vec<u8>,
        ) -> Result<ChainOutcome, DdsError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ChainOutcome::Returned {
                image,
                reason: "GPU worker panicked: test".to_string(),
            })
        }

        fn name(&self) -> &str {
            "hands-back"
        }
    }

    /// A returned image is encoded by the fallback, byte for byte what
    /// that compressor alone produces, for every shape and level count:
    /// the same in-place loop, the same header.
    #[test]
    fn a_returned_image_is_the_fallbacks_encode_byte_for_byte() {
        let backend = Arc::new(HandsBack(Default::default()));
        let mut asked = 0;
        for kernel in cpu_kernels() {
            for (w, h) in SHAPES {
                for requested in REQUESTS {
                    let image = varied(w, h);
                    let expected = encoder_for(&kernel, requested)
                        .encode(image.clone())
                        .unwrap();
                    let encoder = DdsEncoder::new(DdsFormat::BC1).with_mipmap_compressor(
                        Arc::clone(&backend) as Arc<dyn MipmapCompressor>,
                        Arc::clone(&kernel),
                    );
                    let encoder = match requested {
                        None => encoder,
                        Some(count) => encoder.with_mipmap_count(count as usize),
                    };
                    let dds = encoder.encode(image).unwrap();
                    asked += 1;
                    assert_eq!(dds, expected, "{} {w}x{h} {requested:?}", kernel.name());
                    assert_eq!(dds.capacity(), dds.len(), "one buffer at the file's size");
                }
            }
        }
        assert_eq!(
            backend.0.load(std::sync::atomic::Ordering::SeqCst),
            asked,
            "the backend was asked first every time"
        );
    }

    /// The production tile through the ISPC fallback.
    #[test]
    fn a_returned_4096_tile_is_the_ispc_encode() {
        let ispc: Arc<dyn ImageCompressor> = Arc::new(IspcCompressor);
        let image = varied(4096, 4096);
        let expected = encoder_for(&ispc, None).encode(image.clone()).unwrap();
        let dds = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_compressor(Arc::new(HandsBack(Default::default())), ispc)
            .encode(image)
            .unwrap();
        assert_eq!(dds.len(), 11_184_952);
        assert!(dds == expected, "the bytes differ");
    }

    // =========================================================================
    // Full mipmap chain regression tests (issue #212)
    // =========================================================================
    //
    // A truncated chain makes X-Plane clamp sampling at the last declared
    // level, which undersamples sloped terrain at grazing angles and reads as
    // banding along contour lines. These tests pin the chain to the texture
    // dimensions and keep the DDS header honest about the payload.

    /// Walk a DDS payload level by level and report the levels found.
    ///
    /// Returns the per-level dimensions, asserting along the way that the
    /// payload holds exactly as many bytes as the levels require — no more,
    /// no less. Levels below 4x4 still occupy one whole block, which the
    /// naive `w * h / 2` under-counts.
    fn walk_payload(dds: &[u8], width: u32, height: u32, block_size: usize) -> Vec<(u32, u32)> {
        let declared = u32::from_le_bytes(dds[28..32].try_into().unwrap()) as usize;

        let mut levels = Vec::new();
        let mut offset = 128;
        let (mut w, mut h) = (width, height);

        for _ in 0..declared {
            let bytes = (w.div_ceil(4) as usize) * (h.div_ceil(4) as usize) * block_size;
            assert!(
                offset + bytes <= dds.len(),
                "payload ends early: level {}x{} needs {} bytes at offset {}, file is {}",
                w,
                h,
                bytes,
                offset,
                dds.len()
            );
            offset += bytes;
            levels.push((w, h));

            if w <= 1 || h <= 1 {
                break;
            }
            w /= 2;
            h /= 2;
        }

        assert_eq!(
            offset,
            dds.len(),
            "payload has {} trailing bytes after the declared levels",
            dds.len() - offset
        );
        assert_eq!(
            levels.len(),
            declared,
            "header declares {} levels but the payload holds {}",
            declared,
            levels.len()
        );

        levels
    }

    #[test]
    fn test_default_emits_full_chain_4096_bc1() {
        // The production default: no explicit count, so the chain follows the
        // texture size. This is the acceptance criterion from the work order.
        let image = RgbaImage::new(4096, 4096);
        let dds = DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(crate::dds::SoftwareCompressor))
            .encode(image)
            .unwrap();

        assert_eq!(dds.len(), 11_184_952, "full 13-level BC1 tile size");
        assert_eq!(
            u32::from_le_bytes(dds[28..32].try_into().unwrap()),
            13,
            "header must declare 13 levels"
        );

        let levels = walk_payload(&dds, 4096, 4096, 8);
        assert_eq!(levels.len(), 13);
        assert_eq!(*levels.last().unwrap(), (1, 1), "chain must end at 1x1");
    }

    #[test]
    fn test_header_count_matches_payload_for_odd_and_non_square() {
        // Non-square and non-power-of-two inputs must terminate cleanly
        // rather than panicking or leaving the header over-declaring.
        for (w, h) in [(64, 16), (96, 40), (33, 17), (7, 3), (5, 5), (1, 1)] {
            let dds = DdsEncoder::new(DdsFormat::BC1)
                .with_compressor(Arc::new(crate::dds::SoftwareCompressor))
                .encode(RgbaImage::new(w, h))
                .unwrap();

            let levels = walk_payload(&dds, w, h, 8);
            assert_eq!(
                levels.len(),
                layout::full_chain_levels(w, h) as usize,
                "{}x{} chain length",
                w,
                h
            );
        }
    }

    #[test]
    fn test_explicit_count_is_clamped_to_full_chain() {
        // Asking for more levels than the dimensions allow must not make the
        // header over-declare what the payload contains.
        let dds = DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(crate::dds::SoftwareCompressor))
            .with_mipmap_count(99)
            .encode(RgbaImage::new(64, 64))
            .unwrap();

        assert_eq!(
            u32::from_le_bytes(dds[28..32].try_into().unwrap()),
            layout::full_chain_levels(64, 64)
        );
        walk_payload(&dds, 64, 64, 8);
    }

    #[test]
    fn test_explicit_count_still_truncates() {
        // The override remains usable for tests and special-purpose callers.
        let dds = DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(crate::dds::SoftwareCompressor))
            .with_mipmap_count(3)
            .encode(RgbaImage::new(4096, 4096))
            .unwrap();

        assert_eq!(u32::from_le_bytes(dds[28..32].try_into().unwrap()), 3);
        assert_eq!(walk_payload(&dds, 4096, 4096, 8).len(), 3);
    }

    // =========================================================================
    // One buffer of the file's exact size, each level compressed into its
    // place (#393)
    // =========================================================================

    /// The encoder as it was before #393, kept as the reference the in-place
    /// encode must match byte for byte: the header, then each level
    /// compressed to a buffer of its own and appended to a growing one.
    fn encode_by_appending(
        kernel: &dyn ImageCompressor,
        image: RgbaImage,
        requested: Option<u32>,
    ) -> Vec<u8> {
        let (width, height) = image.dimensions();
        let count = layout::chain_levels(width, height, requested);
        let mut output = DdsHeader::new(width, height, count, DdsFormat::BC1).to_bytes();
        let mut levels = MipmapStream::new(image, count as usize);
        while let Some(level) = levels.next_level() {
            output.extend_from_slice(&compress_level(kernel, level, DdsFormat::BC1).unwrap());
        }
        output
    }

    /// An encoder on `kernel` asked for `requested` levels, `None` being the
    /// full chain.
    fn encoder_for(kernel: &Arc<dyn ImageCompressor>, requested: Option<u32>) -> DdsEncoder {
        let encoder = DdsEncoder::new(DdsFormat::BC1).with_compressor(Arc::clone(kernel));
        match requested {
            None => encoder,
            Some(count) => encoder.with_mipmap_count(count as usize),
        }
    }

    fn cpu_kernels() -> [Arc<dyn ImageCompressor>; 2] {
        [Arc::new(IspcCompressor), Arc::new(SoftwareCompressor)]
    }

    /// Tiny, odd, non-square and block-aligned sizes: every way a chain can
    /// end (at 1 x 1, at 4 x 1, below a block) and levels that need padding.
    const SHAPES: [(u32, u32); 11] = [
        (1, 1),
        (2, 2),
        (3, 5),
        (4, 4),
        (7, 3),
        (8, 2),
        (5, 5),
        (33, 17),
        (64, 16),
        (100, 100),
        (256, 256),
    ];

    /// Full chain, one level, a short chain and a request past the chain.
    const REQUESTS: [Option<u32>; 5] = [None, Some(1), Some(2), Some(3), Some(99)];

    #[test]
    fn encode_is_the_appended_levels_byte_for_byte() {
        for kernel in cpu_kernels() {
            for (w, h) in SHAPES {
                for requested in REQUESTS {
                    let image = varied(w, h);
                    let expected = encode_by_appending(kernel.as_ref(), image.clone(), requested);
                    let dds = encoder_for(&kernel, requested).encode(image).unwrap();
                    assert_eq!(dds, expected, "{} {w}x{h} {requested:?}", kernel.name());
                }
            }
        }
    }

    #[test]
    fn encode_with_one_level_is_the_first_level_byte_for_byte() {
        for kernel in cpu_kernels() {
            for (w, h) in SHAPES {
                let image = varied(w, h);
                let expected = encode_by_appending(kernel.as_ref(), image.clone(), Some(1));
                let dds = DdsEncoder::new(DdsFormat::BC1)
                    .with_compressor(Arc::clone(&kernel))
                    .with_mipmap_count(1)
                    .encode(image)
                    .unwrap();
                assert_eq!(dds, expected, "{} {w}x{h}", kernel.name());
            }
        }
    }

    #[test]
    fn a_4096_tile_is_the_appended_levels_byte_for_byte() {
        // The production tile, full chain and an explicit count, through ISPC.
        let ispc: Arc<dyn ImageCompressor> = Arc::new(IspcCompressor);
        let image = varied(4096, 4096);
        for requested in [None, Some(5)] {
            let expected = encode_by_appending(ispc.as_ref(), image.clone(), requested);
            let dds = encoder_for(&ispc, requested).encode(image.clone()).unwrap();
            assert_eq!(dds.len(), expected.len(), "{requested:?}");
            assert!(dds == expected, "{requested:?}: the bytes differ");
        }
    }

    /// The levels of a `size` x `size` chain, largest first.
    fn chain(size: u32, count: usize) -> MipmapStream {
        MipmapStream::new(varied(size, size), count)
    }

    #[test]
    fn a_chain_that_ends_before_the_payload_is_an_error() {
        // Sized for three levels, given two: the header would declare a
        // level the payload holds only as zeros.
        let mut payload = vec![0; layout::chain_len(16, 16, 3, DdsFormat::BC1)];
        let result =
            compress_chain_into(&IspcCompressor, chain(16, 2), DdsFormat::BC1, &mut payload);
        assert!(
            matches!(result, Err(DdsError::CompressionFailed(_))),
            "{result:?}"
        );
    }

    #[test]
    fn a_chain_past_the_payload_is_an_error_not_a_panic() {
        for given in [2, 3] {
            let mut payload = vec![0; layout::chain_len(16, 16, 1, DdsFormat::BC1)];
            let result = compress_chain_into(
                &IspcCompressor,
                chain(16, given),
                DdsFormat::BC1,
                &mut payload,
            );
            assert!(
                matches!(result, Err(DdsError::CompressionFailed(_))),
                "{given} levels: {result:?}"
            );
        }
    }

    #[test]
    fn a_chain_that_fills_the_payload_is_its_levels_in_order() {
        let mut payload = vec![0; layout::chain_len(16, 16, 3, DdsFormat::BC1)];
        compress_chain_into(&IspcCompressor, chain(16, 3), DdsFormat::BC1, &mut payload).unwrap();
        let mut levels = chain(16, 3);
        let mut expected = Vec::new();
        while let Some(level) = levels.next_level() {
            expected.extend(compress_level(&IspcCompressor, level, DdsFormat::BC1).unwrap());
        }
        assert_eq!(payload, expected);
    }

    #[test]
    fn an_encoded_tile_has_no_spare_capacity() {
        // `Bytes::from` adopts a Vec's whole allocation, so spare capacity
        // stays with the tile in the memory cache and on its way to the DDS
        // disk cache and FUSE, and counts in the `mmap_mb` telemetry: a
        // full 4096 tile grown by appending held 16,777,472 bytes for
        // 11,184,952.
        let ispc: Arc<dyn ImageCompressor> = Arc::new(IspcCompressor);
        let tile = encoder_for(&ispc, None).encode(varied(4096, 4096)).unwrap();
        assert_eq!(tile.len(), 11_184_952);
        assert_eq!(tile.capacity(), tile.len());

        for kernel in cpu_kernels() {
            for (w, h) in SHAPES {
                for requested in REQUESTS {
                    let dds = encoder_for(&kernel, requested)
                        .encode(varied(w, h))
                        .unwrap();
                    assert_eq!(
                        dds.capacity(),
                        dds.len(),
                        "{} {w}x{h} {requested:?}",
                        kernel.name()
                    );
                }
                let single = DdsEncoder::new(DdsFormat::BC1)
                    .with_compressor(Arc::clone(&kernel))
                    .with_mipmap_count(1)
                    .encode(varied(w, h))
                    .unwrap();
                assert_eq!(single.capacity(), single.len(), "{} {w}x{h}", kernel.name());
            }
        }
    }

    /// Minor page faults this thread has taken so far; 0 off Linux.
    fn minor_faults() -> i64 {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: getrusage only writes the rusage it is given, and an
            // all-zero rusage is a valid value of that plain C struct.
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) };
            usage.ru_minflt
        }
        #[cfg(not(target_os = "linux"))]
        {
            0
        }
    }

    /// Release-build timing of a 4096 x 4096 noise tile, full chain, through
    /// `DdsEncoder` with ISPC, against the encoder before #393
    /// (`encode_by_appending`, which takes the same page faults as that
    /// encoder did), single thread. The two alternate run by run so both see
    /// the same machine load; the source is cloned outside the timed region
    /// and the output dropped outside it. Page faults per encode are the
    /// deterministic part of the difference.
    ///
    /// Run it with glibc pinned as the service pins it (#227), or every
    /// buffer is recycled from an arena and the difference hides: `env
    /// MALLOC_MMAP_THRESHOLD_=1048576 MALLOC_ARENA_MAX=4 cargo test --release
    /// -p xearthlayer --lib time_a_4096_tile_encode -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn time_a_4096_tile_encode() {
        const RUNS: usize = 41;
        let source = varied(4096, 4096);
        let ispc: Arc<dyn ImageCompressor> = Arc::new(IspcCompressor);
        let encoder = encoder_for(&ispc, None);

        let run = |encode: &dyn Fn(RgbaImage) -> Vec<u8>| {
            let image = source.clone();
            let faults = minor_faults();
            let started = std::time::Instant::now();
            let dds = encode(image);
            let elapsed = started.elapsed();
            let faults = minor_faults() - faults;
            let capacity = dds.capacity();
            drop(std::hint::black_box(dds));
            (elapsed, faults, capacity)
        };
        let appending = |image: RgbaImage| encode_by_appending(ispc.as_ref(), image, None);
        let in_place = |image: RgbaImage| encoder.encode(image).unwrap();

        let mut before = Vec::with_capacity(RUNS);
        let mut after = Vec::with_capacity(RUNS);
        for _ in 0..RUNS {
            before.push(run(&appending));
            after.push(run(&in_place));
        }
        let summary = |runs: &[(std::time::Duration, i64, usize)]| {
            let mut times: Vec<_> = runs.iter().map(|r| r.0).collect();
            let mut faults: Vec<_> = runs.iter().map(|r| r.1).collect();
            times.sort();
            faults.sort();
            format!(
                "median {:.2?} (min {:.2?}, max {:.2?}), {} page faults, capacity {} bytes",
                times[RUNS / 2],
                times[0],
                times[RUNS - 1],
                faults[RUNS / 2],
                runs[0].2
            )
        };
        println!(
            "4096 tile, ISPC, full chain, {RUNS} runs each: appending {}; DdsEncoder {}",
            summary(&before),
            summary(&after)
        );
    }

    // =========================================================================
    // Level slots (#393, #423)
    // =========================================================================

    /// Given a payload and a chain of levels, each level's slot follows the
    /// ones before it, and a chain that fills it exactly finishes.
    #[test]
    fn level_slots_follow_one_another_and_a_full_chain_finishes() {
        let len = crate::dds::layout::chain_len(8, 8, 4, DdsFormat::BC1);
        let mut payload = vec![0u8; len];
        let mut slots = LevelSlots::new(&mut payload, DdsFormat::BC1);
        for (w, h, bytes) in [(8, 8, 32), (4, 4, 8), (2, 2, 8), (1, 1, 8)] {
            assert_eq!(slots.next(w, h).unwrap().len(), bytes, "{w}x{h}");
        }
        assert_eq!(slots.written(), 4);
        assert!(slots.finish().is_ok());
    }

    /// A level past the payload's end, and a chain that leaves part of it
    /// unwritten, are errors, never a file.
    #[test]
    fn level_slots_refuse_an_overrun_and_a_short_chain() {
        let mut payload = vec![0u8; 40];
        let mut slots = LevelSlots::new(&mut payload, DdsFormat::BC1);
        slots.next(8, 8).unwrap();
        assert!(slots.finish().is_err(), "32 of 40 bytes");
        slots.next(4, 4).unwrap();
        assert!(slots.finish().is_ok());
        let overrun = slots.next(4, 4).unwrap_err().to_string();
        assert!(
            overrun.contains("runs past the 40-byte payload"),
            "{overrun}"
        );
    }
}
