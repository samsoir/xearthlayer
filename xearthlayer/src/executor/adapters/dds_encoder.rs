//! The executor's encode port on `DdsEncoder` (#446).
//!
//! `encode_tile` (#449, #450, #475) builds a tile from its chunk rows:
//! routed by the compute scheduler when the encoder has one, the CPU route
//! by `ChunkRowBuild`, the GPU route as one image, `CanvasAssembly`'s, whose
//! level 0 the caller writes into an upload slot (#486) and whose GPU is
//! awaited, so the wait for its worker parks no thread (#422); without a
//! scheduler, the chunk-row build. On either route of a scheduled encoder
//! the tile's chunk rows are decoded by an owner and any lent helpers on
//! blocking threads. A prefetch tile routed to a GPU first waits its turn
//! to be assembled (#532).
//!
//! An image that is already assembled (`encode`, `encode_blocking`) is the
//! CPU compressor's whole-image encode on the task's blocking executor,
//! under its CPU permit: the trait's default.

use crate::dds::compute::{Decision, GpuTicket, Outcome, RoutingRecord, Scheduler, Unit};
use crate::dds::gpu_channel::{AssemblyTurn, BlockingWork, TileEnd};
use crate::dds::gpu_stats::DepthGuard;
use crate::dds::units::ComputeUnits;
use crate::dds::{CanvasAssembly, CanvasOutcome, ChunkRowOutcome, DdsEncoder, DdsError, GpuLane};
use crate::executor::{
    BlockingExecutor, EncodedTile, ExecutorError, ResourcePermit, TextureEncodeError,
    TextureEncoderAsync, TileBuild,
};
use image::RgbaImage;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::warn;

impl TextureEncoderAsync for DdsEncoder {
    fn encode_blocking(&self, image: image::RgbaImage) -> Result<Vec<u8>, TextureEncodeError> {
        DdsEncoder::encode(self, image).map_err(TextureEncodeError::from)
    }

    /// The encoder puts lent permits to work on every route: the chunk-row
    /// build on the CPU, and on a GPU route the canvas assembled a chunk
    /// row at a time (#475).
    fn uses_build_helpers(&self) -> bool {
        true
    }

    /// With a scheduler (#475), the tile's unit is decided first: the
    /// chunk-row build on the CPU, or the assembled image on a GPU. Without
    /// one: the chunk-row build.
    async fn encode_tile<X: BlockingExecutor>(
        self: &Arc<Self>,
        tile: TileBuild,
        cancel: &CancellationToken,
        blocking: &X,
    ) -> Result<Result<EncodedTile, TextureEncodeError>, ExecutorError> {
        if let Some((units, lane)) = self.scheduled() {
            let scheduler = units.scheduler();
            return match scheduler.decide(lane) {
                Decision::Cpu(outcome) => {
                    let record = RoutingRecord {
                        unit: Unit::Cpu,
                        lane,
                        outcome,
                    };
                    build_on_the_cpu(self, scheduler, tile, Some(record), blocking).await
                }
                Decision::Gpu(ticket) => {
                    encode_on_its_gpu(self, units, ticket, tile, cancel, blocking).await
                }
            };
        }
        build_by_chunk_row(self, tile, blocking).await
    }
}

/// Runs `owner` on one blocking thread, under the task's CPU permit, and
/// one helper per lent permit on a thread of its own (#450), all driven
/// together because the blocking executor starts a closure only when its
/// future is polled. A permit goes back when its helper ends, which is when
/// it finds no chunk row left; all are back when this returns.
async fn with_helpers<X, R, H>(
    blocking: &X,
    owner: impl FnOnce() -> R + Send + 'static,
    helpers: Vec<(ResourcePermit, H)>,
) -> Result<R, ExecutorError>
where
    X: BlockingExecutor,
    R: Send + 'static,
    H: FnOnce() + Send + 'static,
{
    let helper_runs: Vec<_> = helpers
        .into_iter()
        .map(|(permit, helper)| {
            blocking.execute_blocking(move || {
                // Returned when this helper finds no chunk row left.
                let _permit = permit;
                helper();
            })
        })
        .collect();
    let owner = blocking.execute_blocking(owner);
    let (owner, helpers) = futures::join!(owner, futures::future::join_all(helper_runs));
    for result in helpers {
        if let Err(e) = result {
            warn!(error = %e, "A chunk-row helper failed");
        }
    }
    owner
}

/// The chunk-row build (#449): its owner and one helper per lent permit
/// ([`with_helpers`]). A job's cancel is deliberately not read: it lets the
/// build finish (#385), and only `stop` ends it.
async fn build_by_chunk_row<X: BlockingExecutor>(
    encoder: &Arc<DdsEncoder>,
    tile: TileBuild,
    blocking: &X,
) -> Result<Result<EncodedTile, TextureEncodeError>, ExecutorError> {
    let TileBuild {
        source,
        helpers,
        stop,
    } = tile;
    let build = match encoder.chunk_row_build(source, stop) {
        Ok(build) => build,
        Err(e) => return Ok(Err(e.into())),
    };
    let helpers = helpers
        .into_iter()
        .map(|permit| {
            let helper = build.helper();
            (permit, move || helper.run())
        })
        .collect();
    let built = with_helpers(blocking, move || build.run(), helpers).await?;
    Ok(match built {
        Ok(ChunkRowOutcome::Built(tile)) => Ok(EncodedTile {
            dds: tile.dds,
            decode: tile.fill,
            encode: tile.compress,
        }),
        Ok(ChunkRowOutcome::Stopped) => Err(stopped()),
        Err(e) => Err(e.into()),
    })
}

/// A scheduled encoder's tile built on the CPU by chunk row (#475): its
/// compress time is a sample of `C`, and `record`, when there is one, is
/// made once it is encoded.
async fn build_on_the_cpu<X: BlockingExecutor>(
    encoder: &Arc<DdsEncoder>,
    scheduler: &Scheduler,
    tile: TileBuild,
    record: Option<RoutingRecord>,
    blocking: &X,
) -> Result<Result<EncodedTile, TextureEncodeError>, ExecutorError> {
    let built = build_by_chunk_row(encoder, tile, blocking).await?;
    if let Ok(encoded) = &built {
        scheduler.record_cpu_compress(encoded.encode);
        if let Some(record) = record {
            scheduler.record(record);
        }
    }
    Ok(built)
}

/// The error of a build or an assembly the executor's shutdown stopped
/// between chunk rows, or of a tile it found waiting to be assembled.
fn stopped() -> TextureEncodeError {
    TextureEncodeError::new("build stopped: the executor is shutting down")
}

/// The error of an encode skipped for a job cancelled before it started.
fn skipped() -> TextureEncodeError {
    TextureEncodeError::new("encode skipped: the job was cancelled before it started")
}

/// The error of a tile the GPU took and lost (#531) whose job was
/// cancelled by then: it is not built again.
fn not_rebuilt(why: &str) -> TextureEncodeError {
    TextureEncodeError::new(format!(
        "encode not built again: the job was cancelled after the GPU took the tile ({why})"
    ))
}

/// A tile routed to a GPU (#475, #486).
///
/// A prefetch tile first waits its turn to be assembled (#532,
/// `ComputeUnits::wait_to_assemble`): its GPU has `PREFETCH_ASSEMBLY_AHEAD`
/// places for prefetch tiles assembled and not begun, so a tile that waits
/// holds its chunks, not a canvas, and it is in its lane's queue depth
/// from that wait to its end. The place stays with the tile's
/// reservation: it goes back when the worker has the tile in flight or the
/// tile ends otherwise, and is kept through a yield. A job cancelled while
/// its tile waits ends the tile unassembled, the executor's shutdown ends
/// the wait as it stops a build, and a GPU that fails meanwhile leaves the
/// tile to the CPU route, the chunk-row build, recorded as a fallback of
/// that GPU. A demand tile does not wait.
///
/// The image is assembled a chunk row at a time by an owner and one helper
/// per lent permit ([`with_helpers`]), as the CPU route builds, so both
/// routes decode on as many threads; the permits are back once it is
/// assembled, before the tile waits for an upload slot, and the executor's
/// shutdown stops the assembly between chunk rows. The image is then
/// handed to `DdsEncoder::encode_on_gpu`: the check at the send, and the
/// GPU channel's one operation (`GpuEncoderChannel::send_tile`), which
/// claims an upload slot, writes level 0 into it on a blocking thread
/// under the task's CPU permit, sends, and claims again for a prefetch
/// tile that lent its slot to demand.
///
/// The channel decides and counts what the tile comes to, the cancel rule
/// included; this maps that end:
///
/// - encoded on the GPU: the file;
/// - the CPU's (moved at the send, or handed back): encoded here at once,
///   ISPC's bytes, with nothing more to check;
/// - failed on the GPU, its image gone with it (#531): built again on the
///   CPU from its chunks by the chunk-row build, ISPC's bytes; the chunks
///   were kept for this before the canvas was assembled
///   (`ChunkRowSource::keep_for_rebuild`), so they are held until the
///   tile ends, and the build has no helpers: their permits went back
///   once the canvas was assembled;
/// - cancelled before anything was paid for: an encode skipped;
/// - failed (a GPU worker shut down): the error.
///
/// One record per tile that is encoded, on whichever unit, its outcome
/// that of the tile's end ([`TileEnd::outcome`]). A tile whose job is cancelled, or that
/// fails, records nothing: no encode was paid for.
async fn encode_on_its_gpu<X: BlockingExecutor>(
    encoder: &Arc<DdsEncoder>,
    units: &ComputeUnits,
    mut ticket: GpuTicket,
    tile: TileBuild,
    cancel: &CancellationToken,
    blocking: &X,
) -> Result<Result<EncodedTile, TextureEncodeError>, ExecutorError> {
    let (gpu, lane) = (ticket.gpu(), ticket.lane());
    let scheduler = Arc::clone(ticket.scheduler());
    let turn = tokio::select! {
        biased;
        _ = tile.stop.cancelled() => return Ok(Err(stopped())),
        turn = units.wait_to_assemble(&mut ticket, cancel) => turn,
    };
    // A prefetch tile's place in its lane's queue depth, from its wait: it
    // goes with the tile to its end, or is dropped with this future.
    let in_depth = match after_turn(turn, gpu, lane) {
        AfterTurn::Assemble(in_depth) => in_depth,
        AfterTurn::Skipped => return Ok(Err(skipped())),
        AfterTurn::ChunkRowBuild(record) => {
            // The tile's place on the GPU goes back before its build.
            drop(ticket);
            return build_on_the_cpu(encoder, &scheduler, tile, Some(record), blocking).await;
        }
        AfterTurn::Failed(e) => return Ok(Err(e.into())),
    };
    let TileBuild {
        source,
        helpers,
        stop,
    } = tile;
    // The canvas goes to the GPU with the tile; the chunks stay here, so a
    // tile the GPU fails can be built again on the CPU (#531).
    source.keep_for_rebuild();
    let rebuild = TileBuild {
        source: Arc::clone(&source),
        helpers: Vec::new(),
        stop: stop.clone(),
    };
    let assembly = CanvasAssembly::new(source, stop);
    let helpers = helpers
        .into_iter()
        .map(|permit| {
            let helper = assembly.helper();
            (permit, move || helper.run())
        })
        .collect();
    let canvas = match with_helpers(blocking, move || assembly.run(), helpers).await? {
        Ok(CanvasOutcome::Assembled(canvas)) => canvas,
        Ok(CanvasOutcome::Stopped) => return Ok(Err(stopped())),
        Err(e) => return Ok(Err(e.into())),
    };
    // Every thread's fill time, as the CPU route's.
    let decode = canvas.fill;

    let started = Instant::now();
    let end = match encoder
        .encode_on_gpu(
            units.channel(&ticket),
            ticket,
            in_depth,
            canvas.image,
            cancel,
            &OnBlockingPool(blocking),
        )
        .await?
    {
        Ok(end) => end,
        Err(e) => return Ok(Err(e.into())),
    };
    match after_gpu(end, gpu, lane) {
        AfterGpu::Done { dds, record } => {
            if let Some(record) = record {
                scheduler.record(record);
            }
            Ok(Ok(EncodedTile {
                dds,
                decode,
                encode: started.elapsed(),
            }))
        }
        AfterGpu::EncodeOnCpu { image, record } => {
            on_the_cpu_instead(encoder, &scheduler, image, record, decode, blocking).await
        }
        AfterGpu::RebuildFromChunks { why, record } => {
            tracing::debug!(
                gpu,
                lane = lane.name(),
                why = %why,
                "The GPU failed a tile: it is built again on the CPU from its chunks"
            );
            let built = build_on_the_cpu(encoder, &scheduler, rebuild, record, blocking).await?;
            Ok(built.map(|tile| with_canvas_decode(decode, tile)))
        }
        AfterGpu::Skipped => Ok(Err(skipped())),
        AfterGpu::NotRebuilt { why } => Ok(Err(not_rebuilt(&why))),
    }
}

/// What the port does next with a tile routed to a GPU (#475, #531), after
/// its wait for its turn to be assembled ([`after_turn`]), with what that
/// step needs.
#[derive(Debug)]
enum AfterTurn {
    /// Assemble its canvas and send it to its GPU, with its place in the
    /// queue depth when the wait took one.
    Assemble(Option<DepthGuard>),
    /// Its job was cancelled before anything was paid for: an encode
    /// skipped.
    Skipped,
    /// Its GPU failed before it was assembled: the CPU route, the
    /// chunk-row build, recorded as that GPU's fallback once encoded.
    ChunkRowBuild(RoutingRecord),
    /// It failed with its GPU's worker: the error.
    Failed(DdsError),
}

/// The port's step after a tile of `lane` waited for its turn to be
/// assembled on GPU `gpu`: a tile whose GPU failed meanwhile is that GPU's
/// fallback, built by chunk row; a tile cancelled or failed makes no
/// record.
fn after_turn(turn: Result<AssemblyTurn, DdsError>, gpu: usize, lane: GpuLane) -> AfterTurn {
    match turn {
        Ok(AssemblyTurn::Assemble(in_depth)) => AfterTurn::Assemble(in_depth),
        Ok(AssemblyTurn::Cancelled) => AfterTurn::Skipped,
        Ok(AssemblyTurn::Cpu(_)) => AfterTurn::ChunkRowBuild(RoutingRecord {
            unit: Unit::Gpu(gpu),
            lane,
            outcome: Outcome::CpuFallback,
        }),
        Err(e) => AfterTurn::Failed(e),
    }
}

/// What the port does next with a tile its GPU's channel ended
/// ([`after_gpu`]), with what that step needs and the record the tile
/// makes once encoded.
enum AfterGpu {
    /// The GPU encoded it: its file is the tile.
    Done {
        dds: Vec<u8>,
        record: Option<RoutingRecord>,
    },
    /// The CPU's after all (moved at the send, or handed back): its image
    /// is encoded on the CPU.
    EncodeOnCpu {
        image: RgbaImage,
        record: Option<RoutingRecord>,
    },
    /// The GPU took it and lost its image: built again on the CPU from the
    /// chunks kept for this.
    RebuildFromChunks {
        why: String,
        record: Option<RoutingRecord>,
    },
    /// Its job was cancelled before the GPU began it: an encode skipped.
    Skipped,
    /// The GPU took it and lost it after its job was cancelled: not built
    /// again.
    NotRebuilt { why: String },
}

/// The port's step after GPU `gpu`'s channel ended a tile of `lane`
/// (`end`), with the record of its end ([`TileEnd::outcome`]); a cancelled
/// tile makes none.
fn after_gpu(end: TileEnd, gpu: usize, lane: GpuLane) -> AfterGpu {
    let record = end.outcome().map(|outcome| RoutingRecord {
        unit: Unit::Gpu(gpu),
        lane,
        outcome,
    });
    match end {
        TileEnd::Encoded(dds) => AfterGpu::Done { dds, record },
        TileEnd::Cpu { image, .. } => AfterGpu::EncodeOnCpu { image, record },
        TileEnd::Rebuild { why } => AfterGpu::RebuildFromChunks { why, record },
        TileEnd::Cancelled => AfterGpu::Skipped,
        TileEnd::CancelledAfterStart { why } => AfterGpu::NotRebuilt { why },
    }
}

/// A tile built again from its chunks after its GPU lost it (#531): its
/// decode time is both assemblies', the canvas's (`canvas_fill`) and the
/// build's.
fn with_canvas_decode(canvas_fill: Duration, tile: EncodedTile) -> EncodedTile {
    EncodedTile {
        decode: canvas_fill + tile.decode,
        ..tile
    }
}

/// The executor's blocking pool as the GPU channel's port for a caller's
/// CPU work: the write of level 0 runs there, under the task's CPU permit.
struct OnBlockingPool<'a, X>(&'a X);

impl<X: BlockingExecutor> BlockingWork for OnBlockingPool<'_, X> {
    type Error = ExecutorError;

    fn run<R>(
        &self,
        work: impl FnOnce() -> R + Send + 'static,
    ) -> futures::future::BoxFuture<'static, Result<R, ExecutorError>>
    where
        R: Send + 'static,
    {
        self.0.execute_blocking(work)
    }
}

/// An image assembled for a GPU, encoded on the CPU after all (#475): what
/// `ispc` makes, byte for byte. Its encode time is a sample of `C`, and
/// `record` is made once it is encoded.
async fn on_the_cpu_instead<X: BlockingExecutor>(
    encoder: &Arc<DdsEncoder>,
    scheduler: &Scheduler,
    image: RgbaImage,
    record: Option<RoutingRecord>,
    decode: Duration,
    blocking: &X,
) -> Result<Result<EncodedTile, TextureEncodeError>, ExecutorError> {
    let worker = Arc::clone(encoder);
    let (encoded, encode) = blocking
        .execute_blocking(move || {
            let started = Instant::now();
            let encoded = DdsEncoder::encode(&worker, image);
            (encoded, started.elapsed())
        })
        .await?;
    Ok(match encoded {
        Ok(dds) => {
            scheduler.record_cpu_compress(encode);
            if let Some(record) = record {
                scheduler.record(record);
            }
            Ok(EncodedTile {
                dds,
                decode,
                encode,
            })
        }
        Err(e) => Err(e.into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::{DdsError, DdsFormat, IspcCompressor};
    use crate::executor::traits::BlockingExecutor;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::dds::chunk_row::test_sources::{assert_same_bytes, NoiseSource};
    use crate::dds::{assemble_canvas, ChunkRowSource};
    use crate::executor::{ResourcePoolConfig, ResourcePools, ResourceType, TokioExecutor};
    use std::time::Duration;

    fn tile_build(seed: u32, helpers: Vec<crate::executor::ResourcePermit>) -> TileBuild {
        TileBuild {
            source: Arc::new(NoiseSource::new(seed)),
            helpers,
            stop: CancellationToken::new(),
        }
    }

    fn whole_image(encoder: &DdsEncoder, seed: u32) -> Vec<u8> {
        encoder
            .encode(assemble_canvas(&NoiseSource::new(seed)))
            .unwrap()
    }

    /// The CPU encoder builds by chunk row, with its helpers on threads of
    /// their own, and returns every permit it was lent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_cpu_encoder_builds_the_tile_by_chunk_row_with_its_helpers() {
        let encoder = Arc::new(DdsEncoder::new(DdsFormat::BC1));
        assert!(encoder.uses_build_helpers());
        let want = whole_image(&encoder, 460);
        let pools = ResourcePools::new(ResourcePoolConfig::new(1, 1, 8));
        for helpers in [0, 2, 4] {
            let permits = (0..helpers)
                .map(|_| pools.try_acquire(ResourceType::CPU).unwrap())
                .collect();
            let tile = encoder
                .encode_tile(
                    tile_build(460, permits),
                    &CancellationToken::new(),
                    &TokioExecutor::new(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_same_bytes(&tile.dds, &want);
            assert!(tile.decode > Duration::ZERO && tile.encode > Duration::ZERO);
            assert_eq!(pools.in_flight(ResourceType::CPU), 0, "{helpers} helpers");
        }
    }

    /// How long a rendezvous fill waits for a second thread. It exists so a
    /// build whose helpers never run fails the thread count instead of
    /// hanging the suite; a build that works never waits near it.
    const RENDEZVOUS_TIMEOUT: Duration = Duration::from_secs(10);

    /// Fills like `NoiseSource`, but each fill waits until two distinct
    /// threads have entered `fill`, so the owner alone cannot get past its
    /// first row.
    struct Rendezvous {
        inner: NoiseSource,
        threads: std::sync::Mutex<std::collections::HashSet<std::thread::ThreadId>>,
        arrived: std::sync::Condvar,
    }

    impl ChunkRowSource for Rendezvous {
        fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
            let mut seen = self.threads.lock().unwrap();
            seen.insert(std::thread::current().id());
            self.arrived.notify_all();
            let _ = self
                .arrived
                .wait_timeout_while(seen, RENDEZVOUS_TIMEOUT, |seen| seen.len() < 2)
                .unwrap();
            self.inner.fill(chunk_row, pixels);
        }
    }

    /// The owner and the helpers are driven together: with four lent
    /// permits, more than one thread fills chunk rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tiles_helpers_build_its_chunk_rows_beside_the_owner() {
        let encoder = Arc::new(DdsEncoder::new(DdsFormat::BC1));
        let pools = ResourcePools::new(ResourcePoolConfig::new(1, 1, 8));
        let permits = (0..4)
            .map(|_| pools.try_acquire(ResourceType::CPU).unwrap())
            .collect();
        let source = Arc::new(Rendezvous {
            inner: NoiseSource::new(463),
            threads: Default::default(),
            arrived: Default::default(),
        });
        let tile = TileBuild {
            source: source.clone(),
            helpers: permits,
            stop: CancellationToken::new(),
        };
        let tile = encoder
            .encode_tile(tile, &CancellationToken::new(), &TokioExecutor::new())
            .await
            .unwrap()
            .unwrap();
        assert!(
            source.threads.lock().unwrap().len() >= 2,
            "only one thread filled chunk rows"
        );
        assert_same_bytes(&tile.dds, &whole_image(&encoder, 463));
        assert_eq!(pools.in_flight(ResourceType::CPU), 0);
    }

    #[tokio::test]
    async fn a_stopped_build_is_an_encode_error() {
        let encoder = Arc::new(DdsEncoder::new(DdsFormat::BC1));
        let tile = tile_build(462, Vec::new());
        tile.stop.cancel();
        let err = encoder
            .encode_tile(
                tile,
                &CancellationToken::new(),
                &CountingExecutor::default(),
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.message.contains("shutting down"), "{}", err.message);
    }

    /// An encoder with only `encode_blocking` gets the whole image, its
    /// chunk rows in place.
    #[tokio::test]
    async fn the_default_hands_the_encoder_the_assembled_image() {
        struct FirstTexelOfEachChunkRow;
        impl TextureEncoderAsync for FirstTexelOfEachChunkRow {
            fn encode_blocking(
                &self,
                image: image::RgbaImage,
            ) -> Result<Vec<u8>, TextureEncodeError> {
                Ok((0..16)
                    .map(|row| image.get_pixel(0, row * 256).0[0])
                    .collect())
            }
        }
        struct RowNumbers;
        impl ChunkRowSource for RowNumbers {
            fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
                pixels.fill(chunk_row as u8);
            }
        }
        let encoder = Arc::new(FirstTexelOfEachChunkRow);
        assert!(!encoder.uses_build_helpers());
        let tile = TileBuild {
            source: Arc::new(RowNumbers),
            helpers: Vec::new(),
            stop: CancellationToken::new(),
        };
        let EncodedTile { dds, .. } = encoder
            .encode_tile(
                tile,
                &CancellationToken::new(),
                &CountingExecutor::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dds, (0..16).collect::<Vec<u8>>());
    }

    /// A failing backend's error reads with one prefix once the build task
    /// formats it (#446: it read "Encoding failed: Encoding failed: ...").
    #[test]
    fn an_encode_error_carries_the_dds_error_once() {
        let err = TextureEncodeError::from(DdsError::CompressionFailed(
            "GPU worker is not running".into(),
        ));
        assert_eq!(err.message, "Compression failed: GPU worker is not running");
    }

    // ------------------------------------------------------------------
    // What the port does after a tile's turn and after its GPU (#475, #531)
    // ------------------------------------------------------------------

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn record(
        unit: crate::dds::compute::Unit,
        lane: crate::dds::GpuLane,
        outcome: crate::dds::compute::Outcome,
    ) -> Option<RoutingRecord> {
        Some(RoutingRecord {
            unit,
            lane,
            outcome,
        })
    }

    /// Each way a tile's channel can end it is mapped to the port's next
    /// step and the record the tile is to make once encoded: the GPU's
    /// file is done, a tile the CPU finishes first or that was handed back
    /// is encoded on the CPU, a tile the GPU took and lost is built again
    /// from its chunks as that GPU's fallback, and a cancelled tile is
    /// skipped, or not built again once the GPU had begun it, with no
    /// record.
    /// Catches: a record made for a cancelled tile, a rebuilt tile
    /// recorded as anything but a fallback, a cancelled tile rebuilt.
    #[test]
    fn each_tile_end_is_mapped_to_the_ports_next_step() {
        use crate::dds::compute::{Outcome, Unit};
        use crate::dds::gpu_channel::CpuWhy;
        use crate::dds::GpuLane::{Demand, Prefetch};
        let cpu = |why| TileEnd::Cpu {
            image: RgbaImage::new(3, 2),
            why,
        };
        let why = || "test: readback failed".to_string();
        assert!(matches!(
            after_gpu(TileEnd::Encoded(vec![1]), 0, Demand),
            AfterGpu::Done { dds, record: r }
                if dds == [1] && r == record(Unit::Gpu(0), Demand, Outcome::Gpu)
        ));
        assert!(matches!(
            after_gpu(cpu(CpuWhy::Sooner), 0, Demand),
            AfterGpu::EncodeOnCpu { image, record: r }
                if image.dimensions() == (3, 2)
                    && r == record(Unit::Gpu(0), Demand, Outcome::CpuSooner)
        ));
        assert!(matches!(
            after_gpu(cpu(CpuWhy::HandedBack("test".into())), 1, Prefetch),
            AfterGpu::EncodeOnCpu { image, record: r }
                if image.dimensions() == (3, 2)
                    && r == record(Unit::Gpu(1), Prefetch, Outcome::CpuFallback)
        ));
        assert!(matches!(
            after_gpu(TileEnd::Rebuild { why: why() }, 0, Demand),
            AfterGpu::RebuildFromChunks { why: w, record: r }
                if w == why() && r == record(Unit::Gpu(0), Demand, Outcome::CpuFallback)
        ));
        assert!(matches!(
            after_gpu(TileEnd::CancelledAfterStart { why: why() }, 0, Demand),
            AfterGpu::NotRebuilt { why: w } if w == why()
        ));
        assert!(matches!(
            after_gpu(TileEnd::Cancelled, 0, Demand),
            AfterGpu::Skipped
        ));
    }

    /// A tile's wait for its turn to be assembled: its turn assembles it,
    /// a GPU failed meanwhile sends it to the chunk-row build as that GPU's
    /// fallback, a cancel skips it, and a worker shut down fails it.
    /// Catches: a tile whose GPU failed before its assembly recorded as a
    /// CPU decision, or assembled for a GPU that is gone.
    #[test]
    fn a_gpu_failed_before_assembly_sends_the_tile_to_the_chunk_row_build_as_that_gpus_fallback() {
        use crate::dds::compute::{Outcome, Unit};
        use crate::dds::GpuLane::{Demand, Prefetch};
        let step = after_turn(
            Ok(AssemblyTurn::Cpu("test: device lost".into())),
            1,
            Prefetch,
        );
        assert!(
            matches!(
                step,
                AfterTurn::ChunkRowBuild(r)
                    if Some(r) == record(Unit::Gpu(1), Prefetch, Outcome::CpuFallback)
            ),
            "{step:?}"
        );
        let step = after_turn(Ok(AssemblyTurn::Assemble(None)), 0, Demand);
        assert!(matches!(step, AfterTurn::Assemble(None)), "{step:?}");
        let step = after_turn(Ok(AssemblyTurn::Cancelled), 1, Prefetch);
        assert!(matches!(step, AfterTurn::Skipped), "{step:?}");
        let closed = DdsError::CompressionFailed("GPU worker shut down".into());
        let step = after_turn(Err(closed.clone()), 1, Prefetch);
        assert!(
            matches!(&step, AfterTurn::Failed(e) if *e == closed),
            "{step:?}"
        );
    }

    /// A tile built again from its chunks counts both assemblies' decode
    /// time, the canvas's and the build's, and keeps the build's file and
    /// encode time. Catches: the canvas's decode lost, or counted as
    /// encode.
    #[test]
    fn a_rebuilt_tile_counts_both_assemblies_decode() {
        let tile = with_canvas_decode(
            ms(7),
            EncodedTile {
                dds: vec![1],
                decode: ms(5),
                encode: ms(3),
            },
        );
        assert_eq!(
            (tile.decode, tile.encode, tile.dds),
            (ms(12), ms(3), vec![1])
        );
    }

    #[test]
    fn expected_size_is_the_read_gate_size_for_a_4096_tile() {
        assert_eq!(
            DdsEncoder::new(DdsFormat::BC1).expected_size(4096, 4096),
            crate::fuse::EXPECTED_DDS_SIZE
        );
    }

    // ------------------------------------------------------------------
    // An assembled image (#422)
    // ------------------------------------------------------------------

    /// Runs each closure inline and counts them: the blocking threads an
    /// encode would take.
    #[derive(Default)]
    struct CountingExecutor(AtomicUsize);

    impl BlockingExecutor for CountingExecutor {
        fn execute_blocking<F, R>(
            &self,
            f: F,
        ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(f()) })
        }
    }

    /// An image whose texels differ from one another.
    fn varied(width: u32, height: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(width, height, |x, y| {
            let h = (u64::from(y) << 32 | u64::from(x)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            image::Rgba([(h >> 40) as u8, (h >> 48) as u8, (h >> 56) as u8, 255])
        })
    }

    fn ispc() -> DdsEncoder {
        DdsEncoder::new(DdsFormat::BC1).with_compressor(Arc::new(IspcCompressor))
    }

    /// A CPU encoder's job encode is its synchronous encode, byte for byte,
    /// on one blocking-executor call: the same thread use as before #422.
    #[tokio::test]
    async fn a_cpu_encode_is_the_same_bytes_on_one_blocking_call() {
        let adapter = Arc::new(ispc());
        let blocking = CountingExecutor::default();
        let dds = TextureEncoderAsync::encode(
            &adapter,
            varied(64, 64),
            &CancellationToken::new(),
            &blocking,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            dds == ispc().encode(varied(64, 64)).unwrap(),
            "the bytes differ"
        );
        assert_eq!(blocking.0.load(Ordering::SeqCst), 1);
    }

    // ------------------------------------------------------------------
    // Routed tiles (#475, #486)
    // ------------------------------------------------------------------

    use crate::dds::compute::{Outcome, RouteMode, Unit};
    use crate::dds::gpu_channel::{start_gpu_unit, GpuLane, GpuWorkerHandle, UnitSpec};
    use crate::dds::gpu_health::SharedGpuHealth;
    use crate::dds::gpu_upload::test_slots::{Level0, SlottedProcessor};
    use crate::dds::units::ComputeUnits;
    use crate::dds::{layout, DdsHeader, TILE_PIXELS};
    use std::sync::Mutex;

    fn test_adapter() -> crate::system::GpuAdapter {
        crate::system::GpuAdapter {
            name: "Test GPU".to_string(),
            kind: crate::system::GpuKind::Integrated,
            backend: "vulkan".to_string(),
            pci_bus: String::new(),
        }
    }

    /// One GPU unit on the real worker loop over `SlottedProcessor`, ready,
    /// its `L` and `P` both `gpu`, scheduled in `mode` beside a CPU whose `C`
    /// is `cpu`. The processor leaves the payload zeros.
    async fn scheduled(
        mode: RouteMode,
        gpu: Duration,
        cpu: Duration,
    ) -> (Arc<ComputeUnits>, GpuWorkerHandle, Arc<Mutex<Vec<Level0>>>) {
        scheduled_with(SlottedProcessor::new(), mode, gpu, cpu).await
    }

    async fn scheduled_with(
        processor: SlottedProcessor,
        mode: RouteMode,
        gpu: Duration,
        cpu: Duration,
    ) -> (Arc<ComputeUnits>, GpuWorkerHandle, Arc<Mutex<Vec<Level0>>>) {
        scheduled_on(processor, mode, gpu, cpu, None).await
    }

    /// [`scheduled_with`] on `clock`, the worker's and its channels', when
    /// one is given.
    async fn scheduled_on(
        processor: SlottedProcessor,
        mode: RouteMode,
        gpu: Duration,
        cpu: Duration,
        clock: Option<crate::dds::gpu_channel::SharedClock>,
    ) -> (Arc<ComputeUnits>, GpuWorkerHandle, Arc<Mutex<Vec<Level0>>>) {
        let seen = processor.seen();
        // Never the system clock: a tile held in flight by a gated rig on
        // a loaded machine must not run past the GPU's deadline or its
        // stuck threshold in real time (#529). Without a clock of its own
        // the unit's stands still.
        let clock =
            clock.unwrap_or_else(|| Arc::new(MovedClock(Mutex::new(std::time::Instant::now()))));
        let spec = UnitSpec::new(test_adapter()).with_clock(clock);
        let (unit, worker) = start_gpu_unit(
            processor,
            spec,
            CancellationToken::new(),
            SharedGpuHealth::new(),
        )
        .unwrap();
        unit.load.latency.seed(gpu);
        unit.load.period.seed(gpu);
        let give_up = std::time::Instant::now() + GUARD;
        while !unit.load.is_ready() {
            assert!(
                std::time::Instant::now() < give_up,
                "the unit is ready within the guard"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let units = ComputeUnits::new(mode, vec![unit]);
        units.scheduler().cpu().compress.seed(cpu);
        (Arc::new(units), worker, seen)
    }

    fn on(units: &Arc<ComputeUnits>, lane: GpuLane) -> Arc<DdsEncoder> {
        Arc::new(
            DdsEncoder::new(DdsFormat::BC1)
                .with_compressor(Arc::new(IspcCompressor))
                .with_scheduler(Arc::clone(units), lane),
        )
    }

    /// What the slotted fake makes of a 4096 tile: the header, then zeros.
    fn fake_gpu_file() -> Vec<u8> {
        let levels = layout::full_chain_levels(TILE_PIXELS, TILE_PIXELS);
        let mut file = vec![0; layout::file_len(TILE_PIXELS, TILE_PIXELS, levels, DdsFormat::BC1)];
        file[..layout::HEADER_LEN].copy_from_slice(
            &DdsHeader::new(TILE_PIXELS, TILE_PIXELS, levels, DdsFormat::BC1).to_bytes(),
        );
        file
    }

    async fn encode_tile_of(encoder: &Arc<DdsEncoder>, tile: TileBuild) -> EncodedTile {
        encoder
            .encode_tile(tile, &CancellationToken::new(), &TokioExecutor::new())
            .await
            .unwrap()
            .unwrap()
    }

    const SLOW: Duration = Duration::from_secs(1);
    const FAST: Duration = Duration::from_millis(1);

    /// The CPU finishes first: the chunk-row build's bytes, ISPC's; the GPU
    /// never sees the tile; one record. Catches: a CPU decision sent to the
    /// GPU, no record, no `C` sample.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_the_cpu_finishes_first_is_the_ispc_encode() {
        let (units, mut worker, seen) = scheduled(RouteMode::Auto, SLOW, FAST).await;
        let tile = encode_tile_of(&on(&units, GpuLane::Demand), tile_build(470, Vec::new())).await;
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 470),
        );
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Cpu, GpuLane::Demand, Outcome::CpuSooner),
            1
        );
        assert_ne!(
            units.scheduler().cpu().compress.get(),
            Some(FAST),
            "a C sample moved it"
        );
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// The GPU finishes first: the tile's level 0 goes through an upload
    /// slot, written on the caller's side, and the file is the GPU's; lent
    /// permits are back once the image is assembled. Catches: the slot not
    /// claimed or not written
    /// (the fake would see `Worker`), the canvas sent without a slot, no
    /// record, permits held.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_the_gpu_finishes_first_goes_through_an_upload_slot() {
        let pools = Arc::new(ResourcePools::new(ResourcePoolConfig::new(1, 1, 8)));
        let held_while_working = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        let (probe_pools, probe) = (Arc::clone(&pools), Arc::clone(&held_while_working));
        let processor = SlottedProcessor::new().on_finish(move || {
            probe.store(
                probe_pools.in_flight(ResourceType::CPU),
                std::sync::atomic::Ordering::SeqCst,
            );
        });
        let (units, mut worker, seen) =
            scheduled_with(processor, RouteMode::Auto, FAST, SLOW).await;
        let permits = (0..2)
            .map(|_| pools.try_acquire(ResourceType::CPU).unwrap())
            .collect();
        let tile = encode_tile_of(&on(&units, GpuLane::Demand), tile_build(471, permits)).await;
        assert!(tile.dds == fake_gpu_file(), "the GPU's file");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Level0::Caller { matches: true }]
        );
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::Gpu),
            1
        );
        assert_eq!(
            held_while_working.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "lent permits were back before the GPU finished"
        );
        assert_eq!(pools.in_flight(ResourceType::CPU), 0);
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// An unsupported format is refused before the tile reaches its GPU
    /// (#395; the service refuses it when it builds the encoder): the
    /// error names the format, no slot is written, nothing is sent, and
    /// the tile's place on the GPU is returned. Catches: the format left
    /// to the worker to refuse.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn an_unsupported_format_is_refused_before_the_tile_reaches_its_gpu() {
        let (units, mut worker, seen) = scheduled(RouteMode::Forced, FAST, SLOW).await;
        let encoder = Arc::new(
            DdsEncoder::new(DdsFormat::BC3).with_scheduler(Arc::clone(&units), GpuLane::Demand),
        );
        let err = encoder
            .encode_tile(
                tile_build(484, Vec::new()),
                &CancellationToken::new(),
                &TokioExecutor::new(),
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.message.contains("BC3"), "{}", err.message);
        assert!(seen.lock().unwrap().is_empty(), "nothing reached the GPU");
        assert_eq!(units.gpus()[0].load.waiting(GpuLane::Demand), 0);
        let stats = units.gpus()[0].channel(GpuLane::Demand).stats();
        assert!(stats.take_sample().is_none(), "nothing was counted");
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// A tile routed to a GPU is assembled by its owner and the helpers
    /// lent to it: with four permits more than one thread fills chunk rows,
    /// the level 0 written into the slot is `assemble_canvas`'s, and every
    /// permit is back before the GPU has finished the tile. Catches: the
    /// helpers dropped unused (one thread would fill every row), a canvas
    /// whose rows are out of place, permits held through the GPU encode.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_for_a_gpu_is_assembled_with_its_helpers() {
        let pools = Arc::new(ResourcePools::new(ResourcePoolConfig::new(1, 1, 8)));
        let held_while_working = Arc::new(AtomicUsize::new(usize::MAX));
        let (probe_pools, probe) = (Arc::clone(&pools), Arc::clone(&held_while_working));
        let processor = SlottedProcessor::new().on_finish(move || {
            probe.store(probe_pools.in_flight(ResourceType::CPU), Ordering::SeqCst);
        });
        let targets = processor.targets();
        let (units, mut worker, seen) =
            scheduled_with(processor, RouteMode::Auto, FAST, SLOW).await;
        let source = Arc::new(Rendezvous {
            inner: NoiseSource::new(478),
            threads: Default::default(),
            arrived: Default::default(),
        });
        let tile = TileBuild {
            source: source.clone(),
            helpers: (0..4)
                .map(|_| pools.try_acquire(ResourceType::CPU).unwrap())
                .collect(),
            stop: CancellationToken::new(),
        };
        let tile = encode_tile_of(&on(&units, GpuLane::Demand), tile).await;
        assert!(tile.dds == fake_gpu_file(), "the GPU's file");
        assert!(
            source.threads.lock().unwrap().len() >= 2,
            "only one thread filled chunk rows"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Level0::Caller { matches: true }]
        );
        let want = assemble_canvas(&NoiseSource::new(478));
        assert!(
            targets
                .iter()
                .any(|target| *target.0.lock().unwrap() == *want.as_raw()),
            "the slot holds the canvas assemble_canvas makes"
        );
        assert_eq!(
            held_while_working.load(Ordering::SeqCst),
            0,
            "lent permits were back before the GPU finished"
        );
        assert_eq!(pools.in_flight(ResourceType::CPU), 0);
        assert!(tile.decode > Duration::ZERO);
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// A GPU tile the executor's shutdown finds before it is assembled is
    /// not assembled: an encode error, no chunk row filled, nothing sent,
    /// the tile's place on the GPU returned.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_gpu_tile_stopped_before_it_is_assembled_is_an_encode_error() {
        let (units, mut worker, seen) = scheduled(RouteMode::Auto, FAST, SLOW).await;
        let source = Arc::new(NoiseSource::new(479));
        let tile = TileBuild {
            source: source.clone(),
            helpers: Vec::new(),
            stop: CancellationToken::new(),
        };
        tile.stop.cancel();
        let err = on(&units, GpuLane::Demand)
            .encode_tile(tile, &CancellationToken::new(), &TokioExecutor::new())
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.message.contains("shutting down"), "{}", err.message);
        assert_eq!(source.fill_counts().iter().sum::<u32>(), 0);
        assert!(seen.lock().unwrap().is_empty(), "nothing reached the GPU");
        assert_eq!(units.gpus()[0].load.waiting(GpuLane::Demand), 0);
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// The executor's shutdown stops a GPU tile's assembly between chunk
    /// rows, as it stops a chunk-row build: the stop lands while chunk row
    /// 5 of a demand tile is filled, that row is finished and no other is
    /// started, the tile is an encode error, nothing is sent and its place
    /// on the GPU is returned. Catches: the assembly given a token of its
    /// own, so that it runs to the end and the tile is sent.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_gpu_tiles_assembly_is_stopped_between_chunk_rows() {
        let (units, mut worker, seen) = scheduled(RouteMode::Auto, FAST, SLOW).await;
        let stop = CancellationToken::new();
        let source = Arc::new(crate::dds::chunk_row::test_sources::Hooked {
            inner: NoiseSource::new(483),
            at_row: 5,
            hook: Box::new({
                let stop = stop.clone();
                move || stop.cancel()
            }),
        });
        let tile = TileBuild {
            source: source.clone(),
            helpers: Vec::new(),
            stop,
        };
        let err = on(&units, GpuLane::Demand)
            .encode_tile(tile, &CancellationToken::new(), &TokioExecutor::new())
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.message.contains("shutting down"), "{}", err.message);
        assert_eq!(
            source.inner.fill_counts().iter().sum::<u32>(),
            6,
            "rows 0 to 5"
        );
        assert!(seen.lock().unwrap().is_empty(), "nothing reached the GPU");
        assert_eq!(units.gpus()[0].load.waiting(GpuLane::Demand), 0);
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// A slot whose level 0 cannot be written fails its GPU, and the tile
    /// is the ISPC encode, recorded once as a fallback. Catches: the GPU
    /// left healthy, the tile sent without its slot, a lost or doubled
    /// record, a reservation kept.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_slot_that_cannot_be_written_fails_its_gpu() {
        let (units, mut worker, seen) = scheduled_with(
            SlottedProcessor::new().failing_writes(),
            RouteMode::Auto,
            FAST,
            SLOW,
        )
        .await;
        let tile = encode_tile_of(&on(&units, GpuLane::Demand), tile_build(475, Vec::new())).await;
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 475),
        );
        assert!(seen.lock().unwrap().is_empty(), "the GPU saw no tile");
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuFallback),
            1
        );
        assert_eq!(units.gpus()[0].load.waiting(GpuLane::Demand), 0);
        let reason = units.gpus()[0].health().failure().map(str::to_string);
        assert!(
            reason
                .as_deref()
                .is_some_and(|r| r.contains("could not be written")),
            "{reason:?}"
        );
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// The GPU fails while the tile is assembled: its slot claim is refused
    /// and the tile is the ISPC encode, one `CpuFallback` record. Catches: a
    /// refused claim sent anyway, a lost or doubled record.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_gpu_failing_while_the_tile_is_assembled_is_the_ispc_encode() {
        let (units, mut worker, seen) = scheduled(RouteMode::Auto, FAST, SLOW).await;
        let health = units.gpus()[0].health().clone();
        let source = crate::dds::chunk_row::test_sources::Hooked {
            inner: NoiseSource::new(476),
            at_row: 15,
            hook: Box::new(move || {
                health.fail("test: device lost");
            }),
        };
        let tile = TileBuild {
            source: Arc::new(source),
            helpers: Vec::new(),
            stop: CancellationToken::new(),
        };
        let tile = encode_tile_of(&on(&units, GpuLane::Demand), tile).await;
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 476),
        );
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuFallback),
            1
        );
        assert_eq!(units.gpus()[0].load.waiting(GpuLane::Demand), 0);
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// A job cancelled before its refused or unwritable slot's fallback
    /// encodes nothing and records nothing.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_cancelled_tile_is_not_encoded_by_a_refused_slots_fallback() {
        let (units, mut worker, _) = scheduled(RouteMode::Auto, FAST, SLOW).await;
        let health = units.gpus()[0].health().clone();
        let cancel = CancellationToken::new();
        let hook_cancel = cancel.clone();
        let source = crate::dds::chunk_row::test_sources::Hooked {
            inner: NoiseSource::new(477),
            at_row: 15,
            hook: Box::new(move || {
                health.fail("test: device lost");
                hook_cancel.cancel();
            }),
        };
        let tile = TileBuild {
            source: Arc::new(source),
            helpers: Vec::new(),
            stop: CancellationToken::new(),
        };
        let err = on(&units, GpuLane::Demand)
            .encode_tile(tile, &cancel, &TokioExecutor::new())
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.message.contains("cancelled"), "{}", err.message);
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuFallback),
            0
        );
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// Routed to the GPU, but by the time the image is assembled two tiles
    /// are in flight there (10 + 10 x 2 against the CPU's 25): the check at
    /// the send puts it on the CPU, ISPC's bytes, counted `rerouted`. Tiles
    /// routed after it would not move it: they are not ahead of it.
    /// Catches: no check at the send, the record or the stats missing.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_moved_off_the_gpu_at_the_send_is_the_ispc_encode() {
        let ms = Duration::from_millis;
        let (units, mut worker, seen) = scheduled(RouteMode::Auto, ms(10), ms(25)).await;
        let load = Arc::clone(&units.gpus()[0].load);
        let source = crate::dds::chunk_row::test_sources::Hooked {
            inner: NoiseSource::new(472),
            at_row: 15,
            hook: Box::new(move || load.set_in_flight(2, std::time::Instant::now())),
        };
        let tile = TileBuild {
            source: Arc::new(source),
            helpers: Vec::new(),
            stop: CancellationToken::new(),
        };
        let tile = encode_tile_of(&on(&units, GpuLane::Demand), tile).await;
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 472),
        );
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuSooner),
            1
        );
        let sample = units.gpus()[0]
            .channel(GpuLane::Demand)
            .stats()
            .take_sample()
            .expect("a rerouted tile");
        assert_eq!(sample.rerouted, 1);
        assert_eq!(
            units.gpus()[0].load.waiting(GpuLane::Demand),
            0,
            "its own place went back"
        );
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// A tile the GPU takes and fails in time (#531) is built again on the
    /// CPU from its chunks: ISPC's bytes, the chunks filled once for the
    /// canvas and once for the build (a source that fills each row once
    /// would panic had the port not kept them), recorded and counted as a
    /// fallback of that GPU, never as a failure. Each failure is still a
    /// miss of #420's rule: the third in a row fails the GPU. Catches: the
    /// error passed on (X-Plane's magenta), the chunks not kept, a lost or
    /// doubled record, the miss no longer counted.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_the_gpu_fails_in_time_is_built_again_from_its_chunks() {
        use crate::dds::chunk_row::test_sources::FillOnce;
        let (units, mut worker, seen) = scheduled_with(
            SlottedProcessor::new().failing_finishes(),
            RouteMode::Auto,
            FAST,
            SLOW,
        )
        .await;
        let reference = DdsEncoder::new(DdsFormat::BC1);
        for (tile_number, seed) in [480, 481, 482].into_iter().enumerate() {
            let source = Arc::new(FillOnce::new(seed));
            let tile = TileBuild {
                source: source.clone(),
                helpers: Vec::new(),
                stop: CancellationToken::new(),
            };
            let tile = encode_tile_of(&on(&units, GpuLane::Demand), tile).await;
            assert_same_bytes(&tile.dds, &whole_image(&reference, seed));
            assert_eq!(
                source.inner.fill_counts(),
                vec![2; 16],
                "tile {tile_number}: assembled for the GPU, then built again"
            );
            let failed = units.gpus()[0].health().is_failed();
            assert_eq!(failed, tile_number == 2, "tile {tile_number}: a miss");
        }
        assert_eq!(seen.lock().unwrap().len(), 3, "the GPU took every tile");
        let records = |outcome| {
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, outcome)
        };
        assert_eq!(
            (records(Outcome::CpuFallback), records(Outcome::Gpu)),
            (3, 0)
        );
        let sample = units.gpus()[0]
            .channel(GpuLane::Demand)
            .stats()
            .take_sample()
            .expect("three tiles");
        assert_eq!((sample.fallback, sample.failed, sample.tiles()), (3, 0, 0));
        let reason = units.gpus()[0].health().failure().map(str::to_string);
        assert!(
            reason
                .as_deref()
                .is_some_and(|r| r.contains("3 tiles in a row failed")),
            "{reason:?}"
        );
        assert_eq!(units.gpus()[0].load.waiting(GpuLane::Demand), 0);
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// A tile the GPU fails after its job was cancelled is not built again
    /// (#385: nothing is paid for), and the executor's shutdown stops the
    /// build of one that is: an encode error either way, no record.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_failed_gpu_tile_is_not_built_again_when_cancelled_or_shut_down() {
        use crate::dds::chunk_row::test_sources::FillOnce;
        let cancel = CancellationToken::new();
        let stop = CancellationToken::new();
        let on_finish = {
            let (cancel, stop) = (cancel.clone(), stop.clone());
            let calls = AtomicUsize::new(0);
            move || match calls.fetch_add(1, Ordering::SeqCst) {
                0 => cancel.cancel(),
                _ => stop.cancel(),
            }
        };
        let (units, mut worker, _) = scheduled_with(
            SlottedProcessor::new()
                .failing_finishes()
                .on_finish(on_finish),
            RouteMode::Auto,
            FAST,
            SLOW,
        )
        .await;
        let encoder = on(&units, GpuLane::Demand);
        let cancelled_source = Arc::new(FillOnce::new(483));
        let err = encoder
            .encode_tile(
                TileBuild {
                    source: cancelled_source.clone(),
                    helpers: Vec::new(),
                    stop: CancellationToken::new(),
                },
                &cancel,
                &TokioExecutor::new(),
            )
            .await
            .unwrap()
            .unwrap_err();
        // The tile was started: not "skipped before it started" (#531).
        assert!(
            err.message.contains("not built again")
                && err
                    .message
                    .contains("cancelled after the GPU took the tile")
                && err.message.contains("readback failed"),
            "{}",
            err.message
        );
        assert_eq!(cancelled_source.inner.fill_counts(), vec![1; 16]);

        let stopped_source = Arc::new(FillOnce::new(484));
        let err = encoder
            .encode_tile(
                TileBuild {
                    source: stopped_source.clone(),
                    helpers: Vec::new(),
                    stop: stop.clone(),
                },
                &CancellationToken::new(),
                &TokioExecutor::new(),
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.message.contains("shutting down"), "{}", err.message);
        assert_eq!(
            stopped_source.inner.fill_counts(),
            vec![1; 16],
            "the build stopped before its first chunk row"
        );
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuFallback),
            0
        );
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// After the GPU failed, a tile goes to the CPU before it is assembled,
    /// so it takes the chunk-row build with its helpers (two threads fill
    /// chunk rows), ISPC's bytes, recorded as a fallback. Catches: a failed
    /// GPU still chosen, a fallback tile assembled as one image (one thread
    /// would fill every chunk row).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn after_a_gpu_failure_tiles_take_the_chunk_row_build() {
        let (units, mut worker, _) = scheduled(RouteMode::Auto, FAST, SLOW).await;
        units.gpus()[0].health().fail("test: device lost");
        let pools = ResourcePools::new(ResourcePoolConfig::new(1, 1, 8));
        let permits = (0..4)
            .map(|_| pools.try_acquire(ResourceType::CPU).unwrap())
            .collect();
        let source = Arc::new(Rendezvous {
            inner: NoiseSource::new(473),
            threads: Default::default(),
            arrived: Default::default(),
        });
        let tile = TileBuild {
            source: source.clone(),
            helpers: permits,
            stop: CancellationToken::new(),
        };
        let tile = encode_tile_of(&on(&units, GpuLane::Demand), tile).await;
        assert!(
            source.threads.lock().unwrap().len() >= 2,
            "built by chunk row"
        );
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 473),
        );
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Cpu, GpuLane::Demand, Outcome::CpuFallback),
            1
        );
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// A prefetch tile waits for the GPU however slow; `gpu` sends a demand
    /// tile to the GPU however slow.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn prefetch_and_forced_tiles_go_to_the_gpu_however_slow() {
        for (mode, lane) in [
            (RouteMode::Auto, GpuLane::Prefetch),
            (RouteMode::Forced, GpuLane::Demand),
        ] {
            let (units, mut worker, seen) = scheduled(mode, SLOW, FAST).await;
            let tile = encode_tile_of(&on(&units, lane), tile_build(474, Vec::new())).await;
            assert!(tile.dds == fake_gpu_file(), "{mode:?} {lane:?}");
            assert_eq!(seen.lock().unwrap().len(), 1);
            assert_eq!(
                units.scheduler().records(Unit::Gpu(0), lane, Outcome::Gpu),
                1
            );
            drop(units);
            let _ = worker.stop(Duration::from_secs(5)).await;
        }
    }

    #[test]
    fn a_scheduled_encoder_lends_its_cpu_route_helpers() {
        let units = Arc::new(ComputeUnits::cpu_only());
        let encoder = on(&units, GpuLane::Demand);
        assert!(encoder.uses_build_helpers());
        assert_eq!(
            encoder.scheduled().map(|(_, lane)| lane),
            Some(GpuLane::Demand)
        );
    }

    // ------------------------------------------------------------------
    // The port with no worker: the test answers the GPU (appendix C)
    // ------------------------------------------------------------------

    use crate::dds::gpu_channel::{GpuEncodeReply, GpuEncodeRequest, GpuTileTiming, WorkerQueues};

    /// The CPU permits lent to a tile: `n` of `pools`.
    fn lent(pools: &ResourcePools, n: usize) -> Vec<crate::executor::ResourcePermit> {
        (0..n)
            .map(|_| pools.try_acquire(ResourceType::CPU).unwrap())
            .collect()
    }

    impl CountingExecutor {
        /// The closures run so far.
        fn calls(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// One GPU unit no worker serves, scheduled in `mode` and ready, with
    /// two upload slots published, its `L` and `P` both `gpu` and the CPU's
    /// `C` `cpu` when given, every clock standing at one instant: the test
    /// is the worker, taking each request off the queues and answering it
    /// on its own thread, as `encoder.rs`'s
    /// `a_gpu_file_of_another_length_is_an_error_and_never_a_tile` does.
    fn workerless(
        mode: RouteMode,
        gpu: Duration,
        cpu: Option<Duration>,
    ) -> (Arc<ComputeUnits>, WorkerQueues) {
        use crate::dds::gpu_channel::{gpu_lanes, GpuEncoderChannel, GpuEncoderChannels, GpuUnit};
        use crate::dds::gpu_upload::test_slots::VecTarget;
        let t0 = std::time::Instant::now();
        let clock: SharedClock = Arc::new(MovedClock(Mutex::new(t0)));
        let slots = UploadSlots::new(2);
        for index in 0..2 {
            slots.publish(index, Arc::new(VecTarget::default()));
        }
        let (channels, queues) = gpu_lanes(2, 2, SharedGpuHealth::new(), CancellationToken::new());
        let on_slots = |channel: GpuEncoderChannel| {
            channel
                .with_clock(Arc::clone(&clock))
                .with_upload_slots(Some(Arc::clone(&slots)))
        };
        let channels = GpuEncoderChannels {
            demand: on_slots(channels.demand),
            prefetch: on_slots(channels.prefetch),
        };
        let load = crate::dds::compute::GpuUnitLoad::with_clock(move || t0);
        load.latency.seed_at(gpu, t0);
        load.period.seed_at(gpu, t0);
        load.mark_ready();
        let unit = GpuUnit {
            adapter: test_adapter(),
            channels,
            load: Arc::new(load),
        };
        let units = ComputeUnits::new(mode, vec![unit]).with_clock(move || t0);
        if let Some(cpu) = cpu {
            units.scheduler().cpu().compress.seed_at(cpu, t0);
        }
        (Arc::new(units), queues)
    }

    /// The worker taking the next request of `queue`, which it starts.
    async fn take(queue: &mut tokio::sync::mpsc::Receiver<GpuEncodeRequest>) -> GpuEncodeRequest {
        let request = queue.recv().await.expect("the tile is sent");
        assert!(request.claim.start(), "the caller is still there");
        request
    }

    /// The worker's answer to `request`: its file, `result` deciding
    /// whether the GPU encoded it (the header and zeros) or failed it.
    fn processed(request: GpuEncodeRequest, failed: Option<&str>) {
        let result = match failed {
            None => Ok(request.output),
            Some(why) => Err(DdsError::CompressionFailed(why.to_string())),
        };
        let _ = request.response.send(GpuEncodeReply::Processed {
            result,
            timing: GpuTileTiming::default(),
        });
    }

    /// Encodes `tile` through `encoder` on `blocking` with the test as the
    /// GPU's worker, `worker` run beside the encode on this thread.
    async fn beside<W: Future>(
        encoder: &Arc<DdsEncoder>,
        tile: TileBuild,
        blocking: &CountingExecutor,
        worker: W,
    ) -> (EncodedTile, W::Output) {
        let cancel = CancellationToken::new();
        let (encoded, answered) =
            futures::join!(encoder.encode_tile(tile, &cancel, blocking), worker);
        (encoded.unwrap().unwrap(), answered)
    }

    /// NEW-7: each permit lent to a tile on the CPU route becomes one
    /// helper on the blocking executor beside the owner.
    /// Catches: lent permits left unused, or two helpers made of one.
    #[test]
    fn a_tile_lent_helpers_gives_each_one_a_helper() {
        let encoder = Arc::new(DdsEncoder::new(DdsFormat::BC1));
        let pools = ResourcePools::new(ResourcePoolConfig::new(1, 1, 8));
        let (counting, cancel) = (CountingExecutor::default(), CancellationToken::new());
        let encode = encoder.encode_tile(tile_build(464, lent(&pools, 3)), &cancel, &counting);
        futures::FutureExt::now_or_never(encode)
            .expect("inline")
            .unwrap()
            .unwrap();
        assert_eq!(counting.calls(), 1 + 3, "the owner and one helper a permit");
    }

    /// NEW-7: every permit lent to a CPU-route tile is back once it is
    /// built. Catches: a helper that keeps its permit.
    #[test]
    fn a_cpu_encoder_returns_every_lent_permit() {
        let encoder = Arc::new(DdsEncoder::new(DdsFormat::BC1));
        let pools = ResourcePools::new(ResourcePoolConfig::new(1, 1, 8));
        let tile = tile_build(465, lent(&pools, 3));
        assert_eq!(pools.in_flight(ResourceType::CPU), 3);
        let (counting, cancel) = (CountingExecutor::default(), CancellationToken::new());
        let encode = encoder.encode_tile(tile, &cancel, &counting);
        futures::FutureExt::now_or_never(encode)
            .expect("inline")
            .unwrap()
            .unwrap();
        assert_eq!(pools.in_flight(ResourceType::CPU), 0);
    }

    /// NEW-9 (and NEW-7 on the GPU route): a GPU tile's canvas is
    /// assembled by its owner and one helper a lent permit, its level 0
    /// written, and every lent permit is back before the request reaches
    /// the worker; the file is the GPU's, recorded once as the GPU's.
    /// Catches: permits held through the GPU's encode, helpers left
    /// unused, the canvas sent without its slot written.
    #[tokio::test]
    async fn permits_are_returned_before_the_tile_is_sent() {
        let (units, mut queues) = workerless(RouteMode::Auto, FAST, Some(SLOW));
        let pools = ResourcePools::new(ResourcePoolConfig::new(1, 1, 8));
        let counting = CountingExecutor::default();
        let worker = async {
            let request = take(&mut queues.demand).await;
            let at_the_send = (
                pools.in_flight(ResourceType::CPU),
                counting.calls(),
                request.slot.is_some(),
            );
            processed(request, None);
            at_the_send
        };
        let (tile, (held, calls, slotted)) = beside(
            &on(&units, GpuLane::Demand),
            tile_build(466, lent(&pools, 2)),
            &counting,
            worker,
        )
        .await;
        assert_eq!(held, 0, "lent permits are back before the send");
        assert_eq!(calls, 1 + 2 + 1, "the owner, two helpers and the write");
        assert!(slotted, "level 0 went in an upload slot");
        assert!(tile.dds == fake_gpu_file(), "the GPU's file");
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::Gpu),
            1
        );
        assert_eq!(units.gpus()[0].load.waiting(GpuLane::Demand), 0);
    }

    /// NEW-14, the structural stand-in for
    /// `a_routed_tile_waiting_on_its_gpu_holds_no_blocking_thread`: a GPU
    /// tile with no helpers runs two closures on the blocking executor,
    /// its canvas's assembly and its level 0 write, both before its
    /// request reaches the worker, and none for the wait for the reply.
    /// Catches: the wait for the worker moved onto a blocking thread.
    #[tokio::test]
    async fn a_gpu_tile_takes_its_blocking_calls_before_its_send_and_none_to_wait() {
        let (units, mut queues) = workerless(RouteMode::Forced, FAST, None);
        let counting = CountingExecutor::default();
        let worker = async {
            let request = take(&mut queues.prefetch).await;
            let at_the_send = counting.calls();
            processed(request, None);
            at_the_send
        };
        let (tile, at_the_send) = beside(
            &on(&units, GpuLane::Prefetch),
            tile_build(467, Vec::new()),
            &counting,
            worker,
        )
        .await;
        assert!(tile.dds == fake_gpu_file(), "the GPU's file");
        assert_eq!(at_the_send, 2, "the assembly and the write");
        assert_eq!(counting.calls(), 2, "none for the wait");
    }

    /// Compresses nothing: every encode on it fails.
    struct Refuses;

    impl crate::dds::ImageCompressor for Refuses {
        fn compress(&self, _image: &RgbaImage, _format: DdsFormat) -> Result<Vec<u8>, DdsError> {
            Err(DdsError::CompressionFailed("refused (test)".to_string()))
        }

        fn name(&self) -> &str {
            "refuses"
        }
    }

    /// NEW-10: a tile the scheduler puts on the CPU samples `C` with its
    /// compress time and is recorded once it is built; one whose build
    /// fails does neither. Catches: a record or a `C` sample for a tile
    /// that was not encoded, or none for one that was.
    #[test]
    fn a_cpu_tile_samples_c_and_is_recorded_only_when_it_succeeds() {
        let units = Arc::new(ComputeUnits::cpu_only());
        let scheduler = units.scheduler();
        let cpu_records = || scheduler.records(Unit::Cpu, GpuLane::Demand, Outcome::CpuSooner);
        let encode = |encoder: Arc<DdsEncoder>, seed| {
            futures::FutureExt::now_or_never(encoder.encode_tile(
                tile_build(seed, Vec::new()),
                &CancellationToken::new(),
                &CountingExecutor::default(),
            ))
            .expect("inline")
            .unwrap()
        };
        let refusing = Arc::new(
            DdsEncoder::new(DdsFormat::BC1)
                .with_compressor(Arc::new(Refuses))
                .with_scheduler(Arc::clone(&units), GpuLane::Demand),
        );
        assert!(encode(refusing, 468).is_err());
        assert_eq!(cpu_records(), 0);
        assert_eq!(scheduler.cpu().compress.get(), None);

        let tile = encode(on(&units, GpuLane::Demand), 468).unwrap();
        assert_eq!(cpu_records(), 1);
        assert_eq!(
            scheduler.cpu().compress.get(),
            Some(tile.encode),
            "its compress time, the first sample of C"
        );
    }

    /// NEW-10, the tile the GPU hands back: its image is encoded on the
    /// CPU, which samples `C` and records the tile as that GPU's fallback
    /// once it is encoded; a CPU encode that fails does neither.
    #[tokio::test]
    async fn a_handed_back_tile_samples_c_and_is_recorded_only_when_its_cpu_encode_succeeds() {
        let (units, mut queues) = workerless(RouteMode::Forced, FAST, None);
        let scheduler = units.scheduler();
        let fallbacks = || scheduler.records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuFallback);
        let hand_back = |queue: &mut tokio::sync::mpsc::Receiver<GpuEncodeRequest>| {
            let mut request = queue.try_recv().expect("the tile is sent");
            // As the worker's `hand_back` (its `release_places`, private to
            // the channel): the request's places go before the reply.
            request.reservation = None;
            request.slot = None;
            let _ = request.response.send(GpuEncodeReply::Returned {
                image: request.image,
                reason: "test: handed back".to_string(),
            });
        };
        let refusing = Arc::new(
            DdsEncoder::new(DdsFormat::BC1)
                .with_compressor(Arc::new(Refuses))
                .with_scheduler(Arc::clone(&units), GpuLane::Demand),
        );
        let cancel = CancellationToken::new();
        let counting = CountingExecutor::default();
        let (failed, ()) = futures::join!(
            refusing.encode_tile(tile_build(469, Vec::new()), &cancel, &counting),
            async { hand_back(&mut queues.demand) }
        );
        assert!(failed.unwrap().is_err());
        assert_eq!(fallbacks(), 0);
        assert_eq!(scheduler.cpu().compress.get(), None);

        let encoder = on(&units, GpuLane::Demand);
        let (tile, ()) = futures::join!(
            encoder.encode_tile(tile_build(469, Vec::new()), &cancel, &counting),
            async { hand_back(&mut queues.demand) }
        );
        let tile = tile.unwrap().unwrap();
        assert_eq!(fallbacks(), 1);
        assert_eq!(scheduler.cpu().compress.get(), Some(tile.encode));
    }

    /// NEW-11: the executor's shutdown is read before a tile's turn: a
    /// prefetch tile whose GPU's every place is held, stopped before its
    /// encode, ends at once in an encode error, nothing filled and its
    /// place returned, where the same tile not stopped waits its turn.
    /// Catches: the turn awaited before the stop is read (the stopped
    /// tile would wait for a place).
    #[tokio::test]
    async fn a_stopped_tile_is_an_encode_error_before_its_turn() {
        use crate::dds::compute::{Decision, PREFETCH_ASSEMBLY_AHEAD};
        let (units, _queues) = workerless(RouteMode::Forced, FAST, None);
        let cancel = CancellationToken::new();
        let held: Vec<_> = (0..PREFETCH_ASSEMBLY_AHEAD)
            .map(|_| {
                let Decision::Gpu(mut ticket) = units.scheduler().decide(GpuLane::Prefetch) else {
                    panic!("forced to the GPU");
                };
                let turn =
                    futures::FutureExt::now_or_never(units.wait_to_assemble(&mut ticket, &cancel))
                        .expect("a place is free")
                        .unwrap();
                (ticket, turn)
            })
            .collect();
        let encoder = on(&units, GpuLane::Prefetch);
        let counting = CountingExecutor::default();

        let waiting = encoder.encode_tile(tile_build(470, Vec::new()), &cancel, &counting);
        assert!(
            futures::FutureExt::now_or_never(waiting).is_none(),
            "not stopped, it waits its turn"
        );

        let source = Arc::new(NoiseSource::new(470));
        let tile = TileBuild {
            source: source.clone(),
            helpers: Vec::new(),
            stop: CancellationToken::new(),
        };
        tile.stop.cancel();
        let ended = futures::FutureExt::now_or_never(encoder.encode_tile(tile, &cancel, &counting))
            .expect("the stop is read first")
            .unwrap();
        let err = ended.unwrap_err();
        assert!(err.message.contains("shutting down"), "{}", err.message);
        assert_eq!(source.fill_counts().iter().sum::<u32>(), 0);
        assert_eq!(counting.calls(), 0);
        assert_eq!(
            units.gpus()[0].load.waiting(GpuLane::Prefetch),
            PREFETCH_ASSEMBLY_AHEAD,
            "its own place returned"
        );
        drop(held);
    }

    /// Fills like `NoiseSource` and keeps whether the port asked it to keep
    /// its chunks before its first fill.
    struct KeptFirst {
        inner: NoiseSource,
        kept: std::sync::atomic::AtomicBool,
        kept_at_first_fill: Mutex<Option<bool>>,
    }

    impl ChunkRowSource for KeptFirst {
        fn fill(&self, chunk_row: u32, pixels: &mut [u8]) {
            self.kept_at_first_fill
                .lock()
                .unwrap()
                .get_or_insert(self.kept.load(Ordering::SeqCst));
            self.inner.fill(chunk_row, pixels);
        }

        fn keep_for_rebuild(&self) {
            self.kept.store(true, Ordering::SeqCst);
        }
    }

    /// NEW-12: a GPU tile's chunks are kept for a rebuild before its
    /// canvas is assembled, so a tile the GPU takes and fails is built
    /// again from them: ISPC's bytes, each chunk row filled for the canvas
    /// and again for the build, recorded once as the GPU's fallback.
    /// Catches: the chunks kept after the canvas took them (too late for a
    /// source that frees each row as it is decoded), or not at all.
    #[tokio::test]
    async fn the_chunks_are_kept_for_a_rebuild_before_the_canvas_is_assembled() {
        let (units, mut queues) = workerless(RouteMode::Forced, FAST, None);
        let source = Arc::new(KeptFirst {
            inner: NoiseSource::new(471),
            kept: Default::default(),
            kept_at_first_fill: Mutex::new(None),
        });
        let tile = TileBuild {
            source: source.clone(),
            helpers: Vec::new(),
            stop: CancellationToken::new(),
        };
        let worker = async {
            let request = take(&mut queues.demand).await;
            processed(request, Some("test: readback failed"));
        };
        let (tile, ()) = beside(
            &on(&units, GpuLane::Demand),
            tile,
            &CountingExecutor::default(),
            worker,
        )
        .await;
        assert_eq!(*source.kept_at_first_fill.lock().unwrap(), Some(true));
        assert_eq!(source.inner.fill_counts(), vec![2; 16]);
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 471),
        );
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuFallback),
            1
        );
    }

    // ------------------------------------------------------------------
    // A prefetch tile that lends its slot to demand (#486)
    // ------------------------------------------------------------------

    use crate::dds::gpu_channel::{
        Clock, PipelinedProcessor, SharedClock, SlotOutcome, TILE_DEADLINE, WATCH_EVERY,
    };
    use crate::dds::gpu_upload::{SlotClaim, UploadSlots};

    /// What an encode through the port came to.
    type Encoded = Result<Result<EncodedTile, TextureEncodeError>, ExecutorError>;

    /// One GPU unit, as [`scheduled_with`], whose finishes are gated: a
    /// tile whose finish `finishing` reports is in flight until a message
    /// on `open` lets it through (dropped, every finish passes).
    struct Gated {
        units: Arc<ComputeUnits>,
        worker: GpuWorkerHandle,
        slots: Arc<UploadSlots>,
        seen: Arc<Mutex<Vec<Level0>>>,
        open: std::sync::mpsc::Sender<()>,
        finishing: tokio::sync::mpsc::UnboundedReceiver<u32>,
    }

    impl Gated {
        async fn start() -> Self {
            let (processor, open, finishing) = SlottedProcessor::new().gate_finishes();
            let slots = processor.upload_slots().expect("slotted");
            let (units, worker, seen) =
                scheduled_with(processor, RouteMode::Auto, FAST, SLOW).await;
            Self {
                units,
                worker,
                slots,
                seen,
                open,
                finishing,
            }
        }

        /// A tile of `lane` on its way through the port, on a task of its
        /// own.
        fn tile(
            &self,
            lane: GpuLane,
            seed: u32,
            cancel: &CancellationToken,
        ) -> tokio::task::JoinHandle<Encoded> {
            let encoder = on(&self.units, lane);
            let cancel = cancel.clone();
            tokio::spawn(async move {
                encoder
                    .encode_tile(tile_build(seed, Vec::new()), &cancel, &TokioExecutor::new())
                    .await
            })
        }

        /// The next tile to reach its finish: it is in flight.
        async fn in_flight(&mut self) {
            tokio::time::timeout(GUARD, self.finishing.recv())
                .await
                .expect("a tile in flight within the guard")
                .expect("the worker is alive");
        }

        /// A demand caller's slot, on the first poll.
        fn demand_slot(&self) -> SlotClaim {
            let channel = self.units.gpus()[0].channel(GpuLane::Demand);
            let token = CancellationToken::new();
            match futures::FutureExt::now_or_never(channel.claim_slot(&token)) {
                Some(SlotOutcome::Claimed(slot)) => slot,
                other => panic!("expected a slot at once, got {other:?}"),
            }
        }

        fn records(&self, lane: GpuLane, outcome: Outcome) -> u64 {
            self.units.scheduler().records(Unit::Gpu(0), lane, outcome)
        }

        /// Prefetch tile 480 in flight, prefetch tile 481 written ahead and
        /// queued, and a demand caller that took 481's slot and has not
        /// sent: 481's request is void. Then tile 480 finishes, 481 is
        /// answered as yielded and waits to claim again, behind the demand
        /// tile that is coming. Returns the demand claim and the two tiles.
        async fn with_a_yielded_tile_waiting(
            &mut self,
            cancel: &CancellationToken,
        ) -> (
            SlotClaim,
            tokio::task::JoinHandle<Encoded>,
            tokio::task::JoinHandle<Encoded>,
        ) {
            let first = self.tile(GpuLane::Prefetch, 480, &CancellationToken::new());
            self.in_flight().await;
            let ahead = self.tile(GpuLane::Prefetch, 481, cancel);
            until("the second tile is written ahead and sent", || {
                self.slots.states() == ["prefetch begun", "prefetch sent"]
            })
            .await;
            let demand = self.demand_slot();
            assert_eq!(demand.index(), 1, "the slot of the tile written ahead");
            self.open.send(()).unwrap();
            until("the yielded tile waits to claim again", || {
                self.slots.waiters(GpuLane::Prefetch) == 1
            })
            .await;
            assert_eq!(self.seen.lock().unwrap().len(), 1, "tile 481 was not begun");
            (demand, first, ahead)
        }

        async fn stop(mut self) {
            drop(self.units);
            let _ = self.worker.stop(Duration::from_secs(5)).await;
        }
    }

    /// How long the GPU tests wait for an event before they fail: a guard
    /// against a hang, never a measure. Their tiles are 4096 tiles put
    /// together, written into a 64 MiB upload slot or built by chunk row in
    /// a debug build, several at once, which on a loaded machine took long
    /// enough for 10 s guards to run out with nothing wrong (#539).
    const GUARD: Duration = Duration::from_secs(60);

    /// Waits until `done` holds; a failure guard on a state, never a
    /// measure of time.
    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let give_up = std::time::Instant::now() + GUARD;
        while !done() {
            assert!(
                std::time::Instant::now() < give_up,
                "{what}: not within the guard"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn joined(tile: tokio::task::JoinHandle<Encoded>) -> Encoded {
        tokio::time::timeout(GUARD, tile)
            .await
            .expect("the tile is answered within the guard")
            .expect("the encode task did not panic")
    }

    /// Runs each closure on the runtime's blocking pool, as `TokioExecutor`
    /// does, and counts the closures running now and those started: the
    /// blocking threads an encode holds, and the ones it took.
    #[derive(Default)]
    struct ThreadsInUse {
        now: Arc<AtomicUsize>,
        started: Arc<AtomicUsize>,
    }

    impl BlockingExecutor for ThreadsInUse {
        fn execute_blocking<F, R>(
            &self,
            f: F,
        ) -> Pin<Box<dyn Future<Output = Result<R, ExecutorError>> + Send>>
        where
            F: FnOnce() -> R + Send + 'static,
            R: Send + 'static,
        {
            let (now, started) = (Arc::clone(&self.now), Arc::clone(&self.started));
            TokioExecutor::new().execute_blocking(move || {
                started.fetch_add(1, Ordering::SeqCst);
                now.fetch_add(1, Ordering::SeqCst);
                let result = f();
                now.fetch_sub(1, Ordering::SeqCst);
                result
            })
        }
    }

    /// The acceptance of #422 on the routed path: a tile sent through the
    /// port holds no blocking thread while it waits on its GPU's worker.
    /// Its CPU work runs on the blocking executor (its canvas assembled,
    /// then level 0 written into its upload slot: two closures) and is
    /// over before the request is sent; the wait for the worker is
    /// awaited, on either lane.
    /// Catches: the wait for the worker moved onto a blocking thread, or
    /// the write's thread kept until the reply.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_routed_tile_waiting_on_its_gpu_holds_no_blocking_thread() {
        let mut gated = Gated::start().await;
        let blocking = Arc::new(ThreadsInUse::default());
        for (n, lane) in GpuLane::ALL.into_iter().enumerate() {
            let encoder = on(&gated.units, lane);
            let executor = Arc::clone(&blocking);
            let tile = tokio::spawn(async move {
                encoder
                    .encode_tile(
                        tile_build(470, Vec::new()),
                        &CancellationToken::new(),
                        &*executor,
                    )
                    .await
            });
            // The worker has the tile, and holds it at its finish.
            gated.in_flight().await;
            assert_eq!(
                blocking.started.load(Ordering::SeqCst),
                2 * (n + 1),
                "{lane:?}: the canvas and level 0 were made on blocking threads"
            );
            assert_eq!(
                blocking.now.load(Ordering::SeqCst),
                0,
                "{lane:?}: no blocking thread is held while the GPU has the tile"
            );
            gated.open.send(()).unwrap();
            let tile = joined(tile).await.unwrap().unwrap();
            assert!(tile.dds == fake_gpu_file(), "{lane:?}: the GPU's file");
            assert_eq!(
                (
                    blocking.started.load(Ordering::SeqCst),
                    blocking.now.load(Ordering::SeqCst)
                ),
                (2 * (n + 1), 0),
                "{lane:?}: the reply took no blocking thread"
            );
            assert_eq!(gated.records(lane, Outcome::Gpu), 1);
        }
        gated.stop().await;
    }

    /// The re-claim loop: a prefetch tile whose slot went to a demand tile
    /// claims again once no demand tile is coming, is written again, sent
    /// again and encoded on the GPU, once. It is not encoded on the CPU,
    /// is recorded once, as a GPU tile, counts as `yielded` and returns its
    /// place. Catches: a yielded tile sent to the CPU, lost, encoded
    /// twice, or its reservation kept or dropped early.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_yielded_prefetch_tile_claims_again_and_is_encoded_on_the_gpu_once() {
        let mut gated = Gated::start().await;
        let (demand, first, ahead) = gated
            .with_a_yielded_tile_waiting(&CancellationToken::new())
            .await;
        let load = Arc::clone(&gated.units.gpus()[0].load);
        assert_eq!(
            load.waiting(GpuLane::Prefetch),
            1,
            "the yielded tile keeps its place on the GPU"
        );
        assert_eq!(gated.records(GpuLane::Prefetch, Outcome::Gpu), 1);

        drop(demand); // the demand tile never comes
        gated.in_flight().await;
        gated.open.send(()).unwrap();
        for tile in [first, ahead] {
            let tile = joined(tile).await.unwrap().unwrap();
            assert!(tile.dds == fake_gpu_file(), "the GPU's file");
        }
        assert_eq!(
            *gated.seen.lock().unwrap(),
            vec![Level0::Caller { matches: true }; 2],
            "each tile begun once, from its own slot"
        );
        assert_eq!(gated.records(GpuLane::Prefetch, Outcome::Gpu), 2);
        assert_eq!(gated.records(GpuLane::Prefetch, Outcome::CpuFallback), 0);
        assert_eq!(load.waiting(GpuLane::Prefetch), 0);
        let sample = gated.units.gpus()[0]
            .channel(GpuLane::Prefetch)
            .stats()
            .take_sample()
            .expect("the tiles");
        assert_eq!(
            (
                sample.tiles(),
                sample.yielded,
                sample.fallback,
                sample.failed
            ),
            (2, 1, 0, 0)
        );
        assert_eq!(gated.slots.states(), vec!["free", "free"]);
        gated.stop().await;
    }

    /// A yielded tile whose job is cancelled while it waits to claim again
    /// is skipped: nothing encoded, nothing recorded, its place returned,
    /// no slot kept.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_yielded_tile_cancelled_while_it_waits_again_is_skipped() {
        let mut gated = Gated::start().await;
        let cancel = CancellationToken::new();
        let (demand, first, ahead) = gated.with_a_yielded_tile_waiting(&cancel).await;

        cancel.cancel();
        let err = joined(ahead).await.unwrap().unwrap_err();
        assert!(err.message.contains("cancelled"), "{}", err.message);
        drop(demand);
        joined(first).await.unwrap().unwrap();
        assert_eq!(gated.records(GpuLane::Prefetch, Outcome::Gpu), 1);
        assert_eq!(gated.records(GpuLane::Prefetch, Outcome::CpuFallback), 0);
        assert_eq!(
            gated.units.gpus()[0].load.waiting(GpuLane::Prefetch),
            0,
            "its place went back"
        );
        assert_eq!(gated.slots.states(), vec!["free", "free"]);
        assert_eq!(gated.seen.lock().unwrap().len(), 1);
        gated.stop().await;
    }

    /// A GPU that fails while a yielded tile waits to claim again refuses
    /// the claim, and the tile is the ISPC encode, recorded as a fallback,
    /// as for any refused claim.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_yielded_tile_is_the_ispc_encode_when_its_gpu_fails_meanwhile() {
        let mut gated = Gated::start().await;
        let (demand, first, ahead) = gated
            .with_a_yielded_tile_waiting(&CancellationToken::new())
            .await;

        gated.units.gpus()[0]
            .health()
            .fail("test: the device was lost");
        let tile = joined(ahead).await.unwrap().unwrap();
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 481),
        );
        assert_eq!(gated.records(GpuLane::Prefetch, Outcome::CpuFallback), 1);
        assert_eq!(gated.seen.lock().unwrap().len(), 1, "never begun");
        joined(first).await.unwrap().unwrap();
        drop(demand);
        gated.stop().await;
    }

    /// The worker shut down while a yielded tile waits to claim again: the
    /// tile fails with the shutdown, as any tile waiting for a slot.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_yielded_tile_fails_with_the_shutdown_when_the_worker_stops_meanwhile() {
        let mut gated = Gated::start().await;
        let (demand, first, ahead) = gated
            .with_a_yielded_tile_waiting(&CancellationToken::new())
            .await;

        let _ = gated.worker.stop(Duration::from_secs(5)).await;
        let err = joined(ahead).await.unwrap().unwrap_err();
        assert!(
            err.message.contains("GPU worker shut down"),
            "{}",
            err.message
        );
        assert_eq!(gated.records(GpuLane::Prefetch, Outcome::CpuFallback), 0);
        joined(first).await.unwrap().unwrap();
        drop(demand);
        assert_eq!(gated.slots.states(), vec!["gone", "gone"]);
    }

    /// A clock the test moves.
    struct MovedClock(Mutex<std::time::Instant>);

    impl Clock for MovedClock {
        fn now(&self) -> std::time::Instant {
            *self.0.lock().unwrap()
        }
    }

    /// The queue-age valve at the slot grant, through the port: a demand
    /// tile that waited past the deadline for a slot writes nothing, is
    /// the ISPC encode, recorded once as a fallback, and returns its place.
    /// Catches: the tile failed or lost, written into the slot all the
    /// same, or its reservation kept.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_demand_tile_that_waited_too_long_for_a_slot_is_the_ispc_encode() {
        let clock = Arc::new(MovedClock(Mutex::new(std::time::Instant::now())));
        let processor = SlottedProcessor::new();
        let slots = processor.upload_slots().expect("slotted");
        let shared: SharedClock = clock.clone();
        let (units, mut worker, seen) =
            scheduled_on(processor, RouteMode::Auto, FAST, SLOW, Some(shared)).await;
        let channel = units.gpus()[0].channel(GpuLane::Demand);
        let token = CancellationToken::new();
        let mut held = Vec::new();
        for _ in 0..2 {
            match futures::FutureExt::now_or_never(channel.claim_slot(&token)) {
                Some(SlotOutcome::Claimed(slot)) => held.push(slot),
                other => panic!("expected a slot at once, got {other:?}"),
            }
        }

        let encoder = on(&units, GpuLane::Demand);
        let tile = tokio::spawn(async move {
            encoder
                .encode_tile(
                    tile_build(482, Vec::new()),
                    &CancellationToken::new(),
                    &TokioExecutor::new(),
                )
                .await
        });
        until("the tile waits for a slot", || {
            slots.waiters(GpuLane::Demand) == 1
        })
        .await;
        *clock.0.lock().unwrap() += TILE_DEADLINE + Duration::from_millis(1);
        held.pop(); // a slot is free: the tile's turn comes, too late

        let tile = joined(tile).await.unwrap().unwrap();
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 482),
        );
        assert!(seen.lock().unwrap().is_empty(), "nothing reached the GPU");
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuFallback),
            1
        );
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::Gpu),
            0
        );
        assert_eq!(
            units.gpus()[0].load.waiting(GpuLane::Demand),
            0,
            "its place went back"
        );
        assert_eq!(
            slots.states(),
            vec!["demand", "free"],
            "the slot it was refused is free, unwritten"
        );
        drop(held);
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    // ------------------------------------------------------------------
    // A GPU stuck in a driver call (#529)
    // ------------------------------------------------------------------

    /// One GPU unit under `gpu` (every tile to the GPU, waiting for a
    /// slot) whose finishes never return until `open` says so, on a clock
    /// the test moves: a GPU stuck in a driver call.
    async fn stuck_unit() -> (
        Arc<ComputeUnits>,
        GpuWorkerHandle,
        Arc<UploadSlots>,
        Arc<MovedClock>,
        std::sync::mpsc::Sender<()>,
        tokio::sync::mpsc::UnboundedReceiver<u32>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let clock = Arc::new(MovedClock(Mutex::new(std::time::Instant::now())));
        let (processor, open, finishing) = SlottedProcessor::new().gate_finishes();
        let slots = processor.upload_slots().expect("slotted");
        let dropped = processor.dropped();
        let shared: SharedClock = clock.clone();
        let (units, worker, _) =
            scheduled_on(processor, RouteMode::Forced, FAST, SLOW, Some(shared)).await;
        (units, worker, slots, clock, open, finishing, dropped)
    }

    /// A GPU whose tile never comes back (#529): once that tile has run
    /// `STUCK_AFTER` on the worker's clock, with no new tile to trigger a
    /// decision, the GPU is failed as stuck, and every caller still waiting
    /// for it leaves and is built on the CPU, byte for byte the whole-image
    /// encode: the stuck tile's caller and the demand tile queued behind it
    /// (built again from their chunks, their images being the worker's), a
    /// demand tile and a prefetch tile waiting for an upload slot (their
    /// images handed back). Each is counted once, as a fallback; nothing
    /// more is routed to the GPU. When the driver call returns at last, the
    /// worker's late answers reach nobody, nothing is counted twice, the
    /// slots close, the depth is zero and the device is left undropped.
    /// Catches: callers held until X-Plane's timeout, a caller answered
    /// twice, a rule that waits for a new tile, or the device dropped.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn every_tile_waiting_for_a_stuck_gpu_is_built_on_the_cpu() {
        use crate::dds::compute::STUCK_AFTER;
        let (units, mut worker, slots, clock, open, mut finishing, dropped) = stuck_unit().await;
        let tile = |lane: GpuLane, seed: u32| {
            let encoder = on(&units, lane);
            tokio::spawn(async move {
                encoder
                    .encode_tile(
                        tile_build(seed, Vec::new()),
                        &CancellationToken::new(),
                        &TokioExecutor::new(),
                    )
                    .await
            })
        };
        let stuck = tile(GpuLane::Demand, 600);
        tokio::time::timeout(GUARD, finishing.recv())
            .await
            .expect("the first tile reaches its finish")
            .expect("the worker is alive");
        let queued = tile(GpuLane::Demand, 601);
        until("the second tile is written and sent", || {
            slots.states() == ["demand begun", "demand sent"]
        })
        .await;
        let waiting = tile(GpuLane::Demand, 602);
        let prefetch = tile(GpuLane::Prefetch, 603);
        until("a demand and a prefetch tile wait for a slot", || {
            slots.waiters(GpuLane::Demand) == 1 && slots.waiters(GpuLane::Prefetch) == 1
        })
        .await;
        let health = units.gpus()[0].health().clone();
        assert!(!health.is_failed());

        *clock.0.lock().unwrap() += STUCK_AFTER;
        for (seed, tile) in [(600, stuck), (601, queued), (602, waiting), (603, prefetch)] {
            let tile = joined(tile).await.unwrap().unwrap();
            assert_same_bytes(
                &tile.dds,
                &whole_image(&DdsEncoder::new(DdsFormat::BC1), seed),
            );
        }
        assert!(health.is_stuck());
        let reason = health.failure().unwrap_or_default().to_string();
        assert!(reason.contains("stuck"), "{reason}");
        until("the watch thread ends once the GPU is stuck", || {
            worker.watch_ended()
        })
        .await;
        let records = |lane, outcome| units.scheduler().records(Unit::Gpu(0), lane, outcome);
        assert_eq!(records(GpuLane::Demand, Outcome::CpuFallback), 3);
        assert_eq!(records(GpuLane::Prefetch, Outcome::CpuFallback), 1);
        assert!(matches!(
            units.scheduler().decide(GpuLane::Demand),
            Decision::Cpu(Outcome::CpuFallback)
        ));

        // The driver call returns at last.
        drop(open);
        worker
            .wait(GUARD)
            .await
            .expect("the worker ends once its call returns")
            .expect("the loop never panics");
        assert!(
            !dropped.load(std::sync::atomic::Ordering::SeqCst),
            "a stuck GPU's device is left undropped"
        );
        assert_eq!(slots.states(), vec!["gone", "gone"]);
        for (lane, fallback) in [(GpuLane::Demand, 3), (GpuLane::Prefetch, 1)] {
            let stats = units.gpus()[0].channel(lane).stats();
            assert_eq!(stats.depth(), 0, "{lane:?}");
            let sample = stats.take_sample().expect("a busy sample");
            assert_eq!(
                (
                    sample.tiles(),
                    sample.failed,
                    sample.fallback,
                    sample.cancelled
                ),
                (0, 0, fallback, 0),
                "{lane:?}: each tile counted once"
            );
        }
        assert_eq!(units.gpus()[0].load.waiting(GpuLane::Demand), 0);
        assert_eq!(units.gpus()[0].load.waiting(GpuLane::Prefetch), 0);
    }

    /// A demand tile in flight that runs late holds the tiles behind it
    /// (#529): once their own wait is past the deadline behind it, the
    /// demand tile queued behind it and the one waiting for an upload slot
    /// leave and are built on the CPU, byte for byte the whole-image encode,
    /// counted once as fallbacks; a moment before the deadline they wait. The
    /// GPU is not failed, the late tile is still the GPU's, and a prefetch
    /// tile, which has no deadline, waits and is encoded on the GPU.
    /// Catches: callers held until the stuck threshold, a caller that
    /// leaves a GPU in time, a prefetch tile sent away, or the GPU failed.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn demand_tiles_behind_a_late_gpu_tile_leave_for_the_cpu_at_the_deadline() {
        let (units, mut worker, slots, clock, open, mut finishing, _) = stuck_unit().await;
        let tile = |lane: GpuLane, seed: u32| {
            let encoder = on(&units, lane);
            tokio::spawn(async move {
                encoder
                    .encode_tile(
                        tile_build(seed, Vec::new()),
                        &CancellationToken::new(),
                        &TokioExecutor::new(),
                    )
                    .await
            })
        };
        let late = tile(GpuLane::Demand, 620);
        tokio::time::timeout(GUARD, finishing.recv())
            .await
            .expect("the first tile reaches its finish")
            .expect("the worker is alive");
        let queued = tile(GpuLane::Demand, 621);
        until("the second tile is written and sent", || {
            slots.states() == ["demand begun", "demand sent"]
        })
        .await;
        let waiting = tile(GpuLane::Demand, 622);
        let prefetch = tile(GpuLane::Prefetch, 623);
        until("a demand and a prefetch tile wait for a slot", || {
            slots.waiters(GpuLane::Demand) == 1 && slots.waiters(GpuLane::Prefetch) == 1
        })
        .await;

        *clock.0.lock().unwrap() += TILE_DEADLINE;
        // Several of the watch thread's wake-ups: at the deadline, not
        // past it, nobody leaves.
        tokio::time::sleep(WATCH_EVERY * 3).await;
        assert!(!queued.is_finished() && !waiting.is_finished());
        *clock.0.lock().unwrap() += Duration::from_millis(1);
        for (seed, tile) in [(621, queued), (622, waiting)] {
            let tile = joined(tile).await.unwrap().unwrap();
            assert_same_bytes(
                &tile.dds,
                &whole_image(&DdsEncoder::new(DdsFormat::BC1), seed),
            );
        }
        let health = units.gpus()[0].health().clone();
        assert!(!health.is_failed(), "a late tile fails nothing by itself");
        assert!(!prefetch.is_finished(), "prefetch has no deadline");

        // The late tile, then the prefetch tile, finish on the GPU.
        open.send(()).unwrap();
        let late = joined(late).await.unwrap().unwrap();
        assert!(late.dds == fake_gpu_file(), "the late tile is the GPU's");
        drop(open);
        let prefetch = joined(prefetch).await.unwrap().unwrap();
        assert!(
            prefetch.dds == fake_gpu_file(),
            "the prefetch tile is the GPU's"
        );

        let records = |lane, outcome| units.scheduler().records(Unit::Gpu(0), lane, outcome);
        assert_eq!(
            (
                records(GpuLane::Demand, Outcome::CpuFallback),
                records(GpuLane::Demand, Outcome::Gpu),
                records(GpuLane::Prefetch, Outcome::Gpu),
            ),
            (2, 1, 1)
        );
        let sample = units.gpus()[0]
            .channel(GpuLane::Demand)
            .stats()
            .take_sample()
            .expect("a busy sample");
        assert_eq!(
            (
                sample.tiles(),
                sample.fallback,
                sample.failed,
                sample.cancelled
            ),
            (1, 2, 0, 0),
            "each demand tile counted once"
        );
        assert!(!health.is_failed());
        drop(units);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// A unit's watch thread ends with its worker (#529). Catches: a watch
    /// thread left running for the session after its unit stopped.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_units_watch_thread_ends_with_its_worker() {
        let (units, mut worker, _slots, _clock, open, _finishing, _) = stuck_unit().await;
        assert!(!worker.watch_ended(), "watching while the worker runs");
        drop(open);
        worker
            .stop(GUARD)
            .await
            .expect("the worker ends")
            .expect("the loop never panics");
        until("the watch thread ends", || worker.watch_ended()).await;
        drop(units);
    }

    /// A job cancelled once the GPU has started its tile waits for the
    /// tile (#385), until the GPU is found stuck (#529): the caller leaves
    /// then, and the tile, started and lost, is not built again; it is
    /// reported as such, never as skipped before it started, and counted
    /// cancelled. Catches: a caller held by a stuck GPU because its job was
    /// cancelled, a cancelled tile rebuilt, or the wrong message.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_started_tile_whose_job_is_cancelled_leaves_a_stuck_gpu_not_rebuilt() {
        use crate::dds::compute::STUCK_AFTER;
        let (units, mut worker, _slots, clock, open, mut finishing, _) = stuck_unit().await;
        let encoder = on(&units, GpuLane::Demand);
        let job = CancellationToken::new();
        let cancel = job.clone();
        let tile = tokio::spawn(async move {
            encoder
                .encode_tile(tile_build(630, Vec::new()), &cancel, &TokioExecutor::new())
                .await
        });
        tokio::time::timeout(GUARD, finishing.recv())
            .await
            .expect("the tile reaches its finish")
            .expect("the worker is alive");
        job.cancel();
        tokio::time::sleep(WATCH_EVERY * 2).await;
        assert!(!tile.is_finished(), "a started tile is waited for");

        *clock.0.lock().unwrap() += STUCK_AFTER;
        let err = joined(tile).await.unwrap().unwrap_err();
        assert!(
            err.message.contains("not built again") && err.message.contains("stuck"),
            "{}",
            err.message
        );
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Demand, Outcome::CpuFallback),
            0
        );
        let sample = units.gpus()[0]
            .channel(GpuLane::Demand)
            .stats()
            .take_sample()
            .expect("a busy sample");
        assert_eq!(
            (sample.cancelled, sample.fallback, sample.failed),
            (1, 0, 0)
        );
        drop(open);
        let _ = worker.wait(Duration::from_secs(10)).await;
    }

    /// A caller waiting for an upload slot stops waiting when its GPU
    /// fails, stuck or not (#529): it does not wait for the worker to close
    /// the slots. Catches: a waiter held until the slots close.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_slot_waiter_is_refused_when_its_gpu_fails() {
        let (units, mut worker, slots, _clock, _open, _finishing, _) = stuck_unit().await;
        let channel = units.gpus()[0].channel(GpuLane::Demand);
        let token = CancellationToken::new();
        let held: Vec<SlotClaim> = (0..2)
            .map(
                |_| match futures::FutureExt::now_or_never(channel.claim_slot(&token)) {
                    Some(SlotOutcome::Claimed(slot)) => slot,
                    other => panic!("expected a slot at once, got {other:?}"),
                },
            )
            .collect();
        let waiter = {
            let units = Arc::clone(&units);
            tokio::spawn(async move {
                let token = CancellationToken::new();
                units.gpus()[0]
                    .channel(GpuLane::Demand)
                    .claim_slot(&token)
                    .await
            })
        };
        until("the caller waits for a slot", || {
            slots.waiters(GpuLane::Demand) == 1
        })
        .await;
        let health = units.gpus()[0].health().clone();
        health.fail("test: device lost");
        match tokio::time::timeout(GUARD, waiter)
            .await
            .expect("answered within the guard")
            .expect("the task did not panic")
        {
            SlotOutcome::Refused(reason) => assert_eq!(reason, "test: device lost"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(!health.is_stuck());
        drop(held);
        let _ = worker.stop(Duration::from_secs(5)).await;
    }

    /// A shutdown while the GPU is stuck (#529): the stop is bounded, the
    /// tile's caller is built on the CPU once the GPU is found stuck, and
    /// when the call returns the worker ends without dropping the device.
    /// Catches: a stop that waits for the stuck call, or a shutdown that
    /// drops a stuck GPU's device.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_stuck_gpu_does_not_hold_up_the_shutdown() {
        use crate::dds::compute::STUCK_AFTER;
        let (units, mut worker, _slots, clock, open, mut finishing, dropped) = stuck_unit().await;
        let encoder = on(&units, GpuLane::Demand);
        let stuck = tokio::spawn(async move {
            encoder
                .encode_tile(
                    tile_build(610, Vec::new()),
                    &CancellationToken::new(),
                    &TokioExecutor::new(),
                )
                .await
        });
        tokio::time::timeout(GUARD, finishing.recv())
            .await
            .expect("the tile reaches its finish")
            .expect("the worker is alive");
        let asked = std::time::Instant::now();
        assert!(
            worker.stop(Duration::from_millis(200)).await.is_none(),
            "the worker is stuck"
        );
        assert!(
            asked.elapsed() < Duration::from_secs(5),
            "the stop is bounded"
        );

        *clock.0.lock().unwrap() += STUCK_AFTER;
        let tile = joined(stuck).await.unwrap().unwrap();
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 610),
        );

        drop(open);
        worker
            .wait(GUARD)
            .await
            .expect("the worker ends once its call returns")
            .expect("the loop never panics");
        assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    // ------------------------------------------------------------------
    // Prefetch tiles assembled ahead of the worker (#532)
    // ------------------------------------------------------------------

    use crate::dds::chunk_row::test_sources::Placed;
    use crate::dds::compute::PREFETCH_ASSEMBLY_AHEAD;

    /// A tile on its way through the port, on a task of its own, and its
    /// chunk rows.
    struct Routed {
        seed: u32,
        source: Arc<Placed>,
        cancel: CancellationToken,
        stop: CancellationToken,
        task: tokio::task::JoinHandle<Encoded>,
    }

    impl Gated {
        /// A tile of `lane` whose chunk rows the test can see.
        fn routed(&self, lane: GpuLane, seed: u32) -> Routed {
            let source = Arc::new(Placed::new(seed));
            let (cancel, stop) = (CancellationToken::new(), CancellationToken::new());
            let tile = TileBuild {
                source: source.clone(),
                helpers: Vec::new(),
                stop: stop.clone(),
            };
            let encoder = on(&self.units, lane);
            let job = cancel.clone();
            let task = tokio::spawn(async move {
                encoder.encode_tile(tile, &job, &TokioExecutor::new()).await
            });
            Routed {
                seed,
                source,
                cancel,
                stop,
                task,
            }
        }

        fn load(&self) -> Arc<crate::dds::compute::GpuUnitLoad> {
            Arc::clone(&self.units.gpus()[0].load)
        }

        /// Both upload slots held by demand callers that have not sent,
        /// and prefetch tiles routed to the GPU until every place is
        /// taken: each of them is assembled and waits for a slot. Returns
        /// the demand claims and the tiles.
        async fn with_every_place_held(&self, first_seed: u32) -> (Vec<SlotClaim>, Vec<Routed>) {
            let held = vec![self.demand_slot(), self.demand_slot()];
            let tiles: Vec<Routed> = (0..PREFETCH_ASSEMBLY_AHEAD as u32)
                .map(|i| self.routed(GpuLane::Prefetch, first_seed + i))
                .collect();
            until("every place is held by a tile waiting for a slot", || {
                self.slots.waiters(GpuLane::Prefetch) == PREFETCH_ASSEMBLY_AHEAD
            })
            .await;
            assert!(tiles.iter().all(|tile| tile.source.assembled()));
            assert_eq!(self.load().assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);
            (held, tiles)
        }

        /// A prefetch tile routed while every place is held: it has its
        /// place among the GPU's waiting tiles, the `waiting`th, and waits
        /// its turn to be assembled.
        async fn waiting_its_turn(&self, seed: u32, waiting: usize) -> Routed {
            let tile = self.routed(GpuLane::Prefetch, seed);
            // Routed and parked in one poll: the decision reserves, and
            // the wait for a place follows it with no await between.
            until("the tile is routed to the GPU", || {
                self.load().waiting(GpuLane::Prefetch) == waiting
            })
            .await;
            assert!(tile.source.untouched(), "not assembled while it waits");
            tile
        }

        /// Lets every tile through and expects each encoded on the GPU.
        async fn finish_on_the_gpu(self, held: Vec<SlotClaim>, tiles: Vec<Routed>) {
            drop(held);
            for _ in 0..tiles.len() {
                let _ = self.open.send(());
            }
            for tile in tiles {
                let seed = tile.seed;
                let encoded = joined(tile.task).await.unwrap().unwrap();
                assert!(
                    encoded.dds == fake_gpu_file(),
                    "tile {seed}: the GPU's file"
                );
            }
            assert_eq!(self.load().assembled_ahead(), 0, "every place went back");
            assert_eq!(self.load().waiting(GpuLane::Prefetch), 0);
            self.stop().await;
        }
    }

    /// Six prefetch tiles routed to a GPU whose slots are held: four are
    /// assembled and wait for a slot, two wait before they are assembled
    /// and have filled no chunk row. When the worker begins one of the
    /// four, its place goes to a fifth tile, which is assembled; the tile
    /// written ahead behind the one in flight keeps its place, so the
    /// sixth still waits. In the end all six are encoded on the GPU.
    /// Catches: no bound (six canvases), a place never returned (the
    /// fifth never assembled), a place returned at the send (the sixth
    /// assembled while a tile written ahead still holds its canvas).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn at_most_four_prefetch_tiles_are_assembled_ahead_of_a_gpus_worker() {
        let mut gated = Gated::start().await;
        let (held, mut tiles) = gated.with_every_place_held(500).await;
        tiles.push(gated.waiting_its_turn(504, 5).await);
        tiles.push(gated.waiting_its_turn(505, 6).await);
        let assembled = |tiles: &[Routed]| tiles.iter().filter(|t| t.source.assembled()).count();
        let untouched = |tiles: &[Routed]| tiles.iter().filter(|t| t.source.untouched()).count();
        assert_eq!((assembled(&tiles), untouched(&tiles)), (4, 2));

        drop(held);
        gated.in_flight().await;
        until("a fifth tile is assembled and waits for a slot", || {
            gated.slots.states() == ["prefetch begun", "prefetch sent"]
                && gated.slots.waiters(GpuLane::Prefetch) == 3
        })
        .await;
        assert_eq!((assembled(&tiles), untouched(&tiles)), (5, 1));
        assert_eq!(gated.load().assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);

        let units = Arc::clone(&gated.units);
        gated.finish_on_the_gpu(Vec::new(), tiles).await;
        assert_eq!(
            units
                .scheduler()
                .records(Unit::Gpu(0), GpuLane::Prefetch, Outcome::Gpu),
            6
        );
    }

    /// The prefetch backlog is in the lane's queue depth: six prefetch
    /// tiles routed to a GPU whose slots are held are six in the depth, the
    /// two that wait their turn with the four that hold a canvas, each
    /// counted once. A tile leaves the depth as it ends: cancelled while
    /// it waits its turn, or begun and finished. Catches: the depth taken
    /// at the first ask for a slot only (four), a tile counted by the wait
    /// and again by the send (ten), a place in the depth kept after the
    /// tile's end.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn tiles_waiting_their_turn_are_in_the_lanes_queue_depth() {
        let gated = Gated::start().await;
        let stats = Arc::clone(gated.units.gpus()[0].channel(GpuLane::Prefetch).stats());
        let (held, mut tiles) = gated.with_every_place_held(580).await;
        let cancelled = gated.waiting_its_turn(584, 5).await;
        tiles.push(gated.waiting_its_turn(585, 6).await);
        assert_eq!(stats.depth(), 6);

        cancelled.cancel.cancel();
        joined(cancelled.task).await.unwrap().unwrap_err();
        assert_eq!(stats.depth(), 5, "the cancelled tile left the depth");
        let sample = stats.take_sample().expect("the backlog");
        assert_eq!((sample.depth_now, sample.depth_max), (5, 6));
        let demand = gated.units.gpus()[0].channel(GpuLane::Demand).stats();
        assert_eq!(demand.depth(), 0, "the prefetch lane's backlog only");

        gated.finish_on_the_gpu(held, tiles).await;
        assert_eq!(stats.depth(), 0, "every tile begun and finished left it");
    }

    /// A job cancelled while its tile waits its turn ends the tile there:
    /// cancelled, counted so, nothing assembled, its place among the
    /// waiting returned, and no place taken from the tiles that hold one.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_cancelled_while_it_waits_its_turn_is_not_assembled() {
        let gated = Gated::start().await;
        let (held, tiles) = gated.with_every_place_held(510).await;
        let waiting = gated.waiting_its_turn(514, 5).await;

        waiting.cancel.cancel();
        let err = joined(waiting.task).await.unwrap().unwrap_err();
        assert!(err.message.contains("cancelled"), "{}", err.message);
        assert!(waiting.source.untouched());
        assert_eq!(gated.load().waiting(GpuLane::Prefetch), 4);
        assert_eq!(gated.load().assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);
        let sample = gated.units.gpus()[0]
            .channel(GpuLane::Prefetch)
            .stats()
            .take_sample()
            .expect("the cancelled tile");
        assert_eq!(
            (sample.cancelled, sample.fallback, sample.failed),
            (1, 0, 0)
        );
        assert_eq!(gated.records(GpuLane::Prefetch, Outcome::CpuFallback), 0);
        gated.finish_on_the_gpu(held, tiles).await;
    }

    /// The executor's shutdown ends a tile's wait for its turn as it stops
    /// a build: an encode error, nothing assembled, its place returned.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_waiting_its_turn_ends_with_the_executors_shutdown() {
        let gated = Gated::start().await;
        let (held, tiles) = gated.with_every_place_held(520).await;
        let waiting = gated.waiting_its_turn(524, 5).await;

        waiting.stop.cancel();
        let err = joined(waiting.task).await.unwrap().unwrap_err();
        assert!(err.message.contains("shutting down"), "{}", err.message);
        assert!(waiting.source.untouched());
        assert_eq!(gated.load().waiting(GpuLane::Prefetch), 4);
        gated.finish_on_the_gpu(held, tiles).await;
    }

    /// A GPU that fails while tiles wait their turn leaves them to the CPU
    /// route: built by chunk row with no canvas made, ISPC's bytes, each
    /// recorded once as a fallback of that GPU and counted so, its place
    /// among the waiting returned. The tiles that held a place go to the
    /// CPU with their canvas, as any tile whose slot is refused. Catches:
    /// a waiting tile left waiting, assembled for a GPU that is gone,
    /// failed, or recorded as a CPU decision.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_gpu_failing_while_tiles_wait_their_turn_leaves_them_to_the_cpu() {
        let gated = Gated::start().await;
        let (held, mut tiles) = gated.with_every_place_held(530).await;
        let waiting = [
            gated.waiting_its_turn(534, 5).await,
            gated.waiting_its_turn(535, 6).await,
        ];
        let stats = Arc::clone(gated.units.gpus()[0].channel(GpuLane::Prefetch).stats());
        assert_eq!(stats.depth(), 6);

        gated.units.gpus()[0]
            .health()
            .fail("test: the device was lost");
        for tile in waiting {
            let encoded = joined(tile.task).await.unwrap().unwrap();
            assert_same_bytes(
                &encoded.dds,
                &whole_image(&DdsEncoder::new(DdsFormat::BC1), tile.seed),
            );
            assert!(
                !tile.source.in_one_canvas(),
                "tile {}: built by chunk row, no canvas",
                tile.seed
            );
        }
        for tile in tiles.drain(..) {
            let encoded = joined(tile.task).await.unwrap().unwrap();
            assert_same_bytes(
                &encoded.dds,
                &whole_image(&DdsEncoder::new(DdsFormat::BC1), tile.seed),
            );
        }
        assert_eq!(gated.records(GpuLane::Prefetch, Outcome::CpuFallback), 6);
        assert_eq!(
            gated
                .units
                .scheduler()
                .records(Unit::Cpu, GpuLane::Prefetch, Outcome::CpuFallback),
            0
        );
        let sample = gated.units.gpus()[0]
            .channel(GpuLane::Prefetch)
            .stats()
            .take_sample()
            .expect("the tiles handed back");
        assert_eq!(
            (sample.fallback, sample.cancelled, sample.failed),
            (6, 0, 0)
        );
        assert_eq!(
            stats.depth(),
            0,
            "every tile left for the CPU left the depth"
        );
        assert_eq!(gated.load().waiting(GpuLane::Prefetch), 0);
        assert_eq!(gated.load().assembled_ahead(), 0);
        assert!(gated.seen.lock().unwrap().is_empty(), "the GPU saw no tile");
        drop(held);
        gated.stop().await;
    }

    /// The worker shut down while a tile waits its turn: the tile fails
    /// with the shutdown, unassembled, as a tile waiting for a slot does.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_tile_waiting_its_turn_fails_with_the_shutdown_when_the_worker_stops() {
        let mut gated = Gated::start().await;
        let (held, tiles) = gated.with_every_place_held(540).await;
        let waiting = gated.waiting_its_turn(544, 5).await;

        let _ = gated.worker.stop(Duration::from_secs(5)).await;
        let err = joined(waiting.task).await.unwrap().unwrap_err();
        assert!(
            err.message.contains("GPU worker shut down"),
            "{}",
            err.message
        );
        assert!(waiting.source.untouched());
        for tile in tiles {
            joined(tile.task).await.unwrap().unwrap_err();
        }
        assert_eq!(gated.load().waiting(GpuLane::Prefetch), 0);
        assert_eq!(gated.load().assembled_ahead(), 0);
        drop(held);
    }

    /// A tile that gave its slot to demand has its canvas back and keeps
    /// its place while it waits to claim again: of four more prefetch
    /// tiles, three are assembled and the fourth waits. Catches: the
    /// place returned at the send or at the yield (four canvases beside
    /// the yielded tile's).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_yielded_tile_keeps_its_place_while_it_waits_to_claim_again() {
        let mut gated = Gated::start().await;
        let (demand, first, ahead) = gated
            .with_a_yielded_tile_waiting(&CancellationToken::new())
            .await;
        assert_eq!(gated.load().assembled_ahead(), 1, "the yielded tile's");

        let more: Vec<Routed> = (0..4)
            .map(|i| gated.routed(GpuLane::Prefetch, 550 + i))
            .collect();
        until(
            "three more tiles are assembled, the fourth is routed",
            || {
                gated.slots.waiters(GpuLane::Prefetch) == 4
                    && gated.load().waiting(GpuLane::Prefetch) == 5
            },
        )
        .await;
        assert_eq!(more.iter().filter(|t| t.source.assembled()).count(), 3);
        assert_eq!(more.iter().filter(|t| t.source.untouched()).count(), 1);
        assert_eq!(gated.load().assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);

        drop(demand); // the demand tile never comes
        joined(first).await.unwrap().unwrap();
        for _ in 0..5 {
            let _ = gated.open.send(());
        }
        let yielded = joined(ahead).await.unwrap().unwrap();
        assert!(
            yielded.dds == fake_gpu_file(),
            "the yielded tile, on the GPU"
        );
        gated.finish_on_the_gpu(Vec::new(), more).await;
    }

    /// Demand takes no place and waits for none: with four prefetch tiles
    /// holding every place and a fifth waiting its turn, a demand tile is
    /// assembled and sent at once, into the slot of the prefetch tile
    /// written ahead. Catches: demand counted among the tiles assembled
    /// ahead, or made to wait for a place.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_demand_tile_is_assembled_at_once_while_prefetch_holds_every_place() {
        let mut gated = Gated::start().await;
        let in_flight = gated.routed(GpuLane::Prefetch, 560);
        gated.in_flight().await;
        let mut tiles: Vec<Routed> = (0..PREFETCH_ASSEMBLY_AHEAD as u32)
            .map(|i| gated.routed(GpuLane::Prefetch, 561 + i))
            .collect();
        until(
            "one tile is written ahead and three wait for a slot",
            || {
                gated.slots.states() == ["prefetch begun", "prefetch sent"]
                    && gated.slots.waiters(GpuLane::Prefetch) == 3
            },
        )
        .await;
        assert_eq!(gated.load().assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);
        tiles.push(gated.waiting_its_turn(565, 5).await);

        let demand = gated.routed(GpuLane::Demand, 566);
        until("the demand tile is written and sent", || {
            gated.slots.states() == ["prefetch begun", "demand sent"]
        })
        .await;
        assert!(demand.source.assembled());
        assert!(tiles[4].source.untouched(), "prefetch still waits its turn");
        assert_eq!(gated.load().assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);

        for _ in 0..2 {
            let _ = gated.open.send(());
        }
        let encoded = joined(demand.task).await.unwrap().unwrap();
        assert!(
            encoded.dds == fake_gpu_file(),
            "the demand tile, on the GPU"
        );
        tiles.push(in_flight);
        gated.finish_on_the_gpu(Vec::new(), tiles).await;
    }

    /// A tile whose encode is dropped gives up what it had: dropped while
    /// it waits its turn, its place among the waiting; dropped while it
    /// holds a place, the place, which the next waiting tile takes and is
    /// assembled. Catches: a place leaked by a dropped future.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_dropped_encode_gives_its_turn_or_its_place_back() {
        let gated = Gated::start().await;
        let (held, mut tiles) = gated.with_every_place_held(570).await;
        let left = gated.waiting_its_turn(574, 5).await;
        let next = gated.waiting_its_turn(575, 6).await;

        left.task.abort();
        assert!(left.task.await.unwrap_err().is_cancelled());
        assert_eq!(gated.load().waiting(GpuLane::Prefetch), 5);
        let prefetch = gated.units.gpus()[0].channel(GpuLane::Prefetch);
        assert_eq!(prefetch.stats().depth(), 5, "and its place in the depth");
        assert!(next.source.untouched(), "no place was freed");

        let holder = tiles.remove(0);
        holder.task.abort();
        assert!(holder.task.await.unwrap_err().is_cancelled());
        until("the next tile takes the place and is assembled", || {
            gated.slots.waiters(GpuLane::Prefetch) == PREFETCH_ASSEMBLY_AHEAD
        })
        .await;
        assert!(next.source.assembled());
        assert!(left.source.untouched());
        assert_eq!(gated.load().assembled_ahead(), PREFETCH_ASSEMBLY_AHEAD);
        tiles.push(next);
        gated.finish_on_the_gpu(held, tiles).await;
    }
}
