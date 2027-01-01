//! One assembled tile through an encoder that routes its tiles
//! (`DdsEncoder::with_scheduler`), as the executor's encode port sends a
//! tile to its GPU once the tile is assembled
//! (`executor/adapters/dds_encoder.rs`): the scheduler decides, a prefetch
//! tile waits its turn (#532), the encoder sends the image through its
//! GPU's channel (`DdsEncoder::encode_on_gpu`, which is
//! `GpuEncoderChannel::send_tile`: claim an upload slot, write level 0,
//! seal, send, await), and a tile the GPU does not take is encoded by the
//! CPU compressor. For the tests under `tests/` that start from an image
//! rather than from a tile's chunks.
//!
//! Every includer uses every item, directly or through
//! [`encode_scheduled`], so the file needs no `dead_code` allowance.

use futures::future::BoxFuture;
use image::RgbaImage;
use tokio_util::sync::CancellationToken;
use xearthlayer::dds::compute::Decision;
use xearthlayer::dds::gpu_channel::{AssemblyTurn, BlockingWork, TileEnd};
use xearthlayer::dds::{DdsEncoder, DdsError};

/// The calling thread as a GPU channel's port for its caller's CPU work:
/// the write of level 0 runs at once, where the caller is. A test calls
/// from the thread that stands for the executor's blocking thread.
pub struct OnThisThread;

impl BlockingWork for OnThisThread {
    type Error = std::convert::Infallible;

    fn run<R>(
        &self,
        work: impl FnOnce() -> R + Send + 'static,
    ) -> BoxFuture<'static, Result<R, Self::Error>>
    where
        R: Send + 'static,
    {
        Box::pin(std::future::ready(Ok(work())))
    }
}

/// Encodes `image` through `encoder`, which must route its tiles: on the
/// GPU the scheduler decides on, or on the CPU when the scheduler says so
/// or the GPU hands the tile back. The file either way; nothing cancels
/// the tile.
///
/// # Errors
///
/// The tile's: the GPU failed on it, or its worker was shut down.
///
/// # Panics
///
/// `encoder` has no scheduler.
pub async fn encode_scheduled(encoder: &DdsEncoder, image: RgbaImage) -> Result<Vec<u8>, DdsError> {
    encode_scheduled_on(encoder, image, &OnThisThread).await
}

/// [`encode_scheduled`], its caller's CPU work (the write of level 0) run
/// by `blocking`: for a test that must know when its callers write.
///
/// # Errors
///
/// As [`encode_scheduled`].
///
/// # Panics
///
/// `encoder` has no scheduler.
pub async fn encode_scheduled_on<B>(
    encoder: &DdsEncoder,
    image: RgbaImage,
    blocking: &B,
) -> Result<Vec<u8>, DdsError>
where
    B: BlockingWork<Error = std::convert::Infallible>,
{
    let (units, lane) = encoder
        .scheduled()
        .expect("the encoder routes its tiles through a scheduler");
    let mut ticket = match units.scheduler().decide(lane) {
        Decision::Cpu(_) => return encoder.encode(image),
        Decision::Gpu(ticket) => ticket,
    };
    let cancel = CancellationToken::new();
    let cancelled = || DdsError::CompressionFailed("the tile was cancelled".to_string());
    // A prefetch tile's place in its lane's queue depth, from its wait to
    // its end.
    let in_depth = match units.wait_to_assemble(&mut ticket, &cancel).await? {
        AssemblyTurn::Assemble(in_depth) => in_depth,
        AssemblyTurn::Cpu(_) => {
            // The tile's place on the GPU goes back before its encode.
            drop(ticket);
            return encoder.encode(image);
        }
        AssemblyTurn::Cancelled => return Err(cancelled()),
    };
    let sent = encoder
        .encode_on_gpu(
            units.channel(&ticket),
            ticket,
            in_depth,
            image,
            &cancel,
            blocking,
        )
        .await;
    let end = match sent {
        Ok(end) => end?,
        Err(never) => match never {},
    };
    match end {
        TileEnd::Encoded(file) => Ok(file),
        TileEnd::Cpu { image, .. } => encoder.encode(image),
        TileEnd::Cancelled | TileEnd::CancelledAfterStart { .. } => Err(cancelled()),
        // The encode port builds such a tile again from its chunks (#531);
        // these suites hold no chunks, and the GPU's failure is theirs.
        TileEnd::Rebuild { why } => Err(DdsError::CompressionFailed(format!(
            "the GPU failed the tile: {why}"
        ))),
    }
}
