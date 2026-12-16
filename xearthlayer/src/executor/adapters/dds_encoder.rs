//! The executor's encode port on `DdsEncoder` (#446).
//!
//! A job's encode goes in two steps (#422): `DdsEncoder::encode_awaiting`
//! is awaited, so a GPU encoder's wait for its worker parks no thread, and
//! whatever CPU work is left ([`AwaitedEncode::Cpu`]: the whole encode with
//! a CPU encoder, or an image the GPU handed back) runs on the task's
//! blocking executor, under its CPU permit.
//!
//! `encode_tile` (#449, #450) builds a tile from its chunk rows: on the CPU
//! by `ChunkRowBuild`, its owner and any lent helpers on blocking threads;
//! with a GPU backend as one assembled image.

use crate::dds::{AwaitedEncode, ChunkRowOutcome, DdsEncoder};
use crate::executor::{
    encode_canvas, BlockingExecutor, EncodedTile, ExecutorError, TextureEncodeError,
    TextureEncoderAsync, TileBuild,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

impl TextureEncoderAsync for DdsEncoder {
    fn encode_blocking(&self, image: image::RgbaImage) -> Result<Vec<u8>, TextureEncodeError> {
        DdsEncoder::encode(self, image).map_err(TextureEncodeError::from)
    }

    async fn encode<X: BlockingExecutor>(
        self: &Arc<Self>,
        image: image::RgbaImage,
        cancel: &CancellationToken,
        blocking: &X,
    ) -> Result<Result<Vec<u8>, TextureEncodeError>, ExecutorError> {
        let image = match self.encode_awaiting(image, cancel).await {
            Ok(AwaitedEncode::Cpu(image)) => image,
            Ok(AwaitedEncode::Encoded(data)) => return Ok(Ok(data)),
            Ok(AwaitedEncode::Cancelled) => {
                return Ok(Err(TextureEncodeError::new(
                    "encode skipped: the job was cancelled before it started",
                )))
            }
            Err(e) => return Ok(Err(e.into())),
        };
        let encoder = Arc::clone(self);
        blocking
            .execute_blocking(move || {
                encoder
                    .encode_on_cpu(image)
                    .map_err(TextureEncodeError::from)
            })
            .await
    }

    fn uses_build_helpers(&self) -> bool {
        !self.has_gpu()
    }

    /// With no GPU backend, the chunk-row build (#449): its owner on one
    /// blocking thread under the task's CPU permit, and one helper per lent
    /// permit on threads of their own (#450), all driven together because
    /// the blocking executor starts a closure only when its future is
    /// polled. With a GPU backend, the whole image, encoded as before.
    async fn encode_tile<X: BlockingExecutor>(
        self: &Arc<Self>,
        tile: TileBuild,
        cancel: &CancellationToken,
        blocking: &X,
    ) -> Result<Result<EncodedTile, TextureEncodeError>, ExecutorError> {
        if self.has_gpu() {
            return encode_canvas(self, tile, cancel, blocking).await;
        }
        // `cancel` is deliberately not read on this path: a job's cancel lets
        // the build finish (#385), and only `stop` ends it.
        let TileBuild {
            source,
            helpers,
            stop,
        } = tile;
        let build = match self.chunk_row_build(source, stop) {
            Ok(build) => build,
            Err(e) => return Ok(Err(e.into())),
        };
        let helper_runs: Vec<_> = helpers
            .into_iter()
            .map(|permit| {
                let helper = build.helper();
                blocking.execute_blocking(move || {
                    // Returned when this helper finds no chunk row left.
                    let _permit = permit;
                    helper.run();
                })
            })
            .collect();
        let owner = blocking.execute_blocking(move || build.run());
        let (owner, helpers) = futures::join!(owner, futures::future::join_all(helper_runs));
        for result in helpers {
            if let Err(e) = result {
                warn!(error = %e, "A chunk-row helper failed");
            }
        }
        Ok(match owner? {
            Ok(ChunkRowOutcome::Built(tile)) => Ok(EncodedTile {
                dds: tile.dds,
                decode: tile.fill,
                encode: tile.compress,
            }),
            Ok(ChunkRowOutcome::Stopped) => Err(TextureEncodeError::new(
                "build stopped: the executor is shutting down",
            )),
            Err(e) => Err(e.into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::{ChainOutcome, DdsError, DdsFormat, IspcCompressor, MipmapCompressor};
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

    /// With a GPU backend the tile is one image for the GPU; here it hands
    /// the image back and the fallback encodes it: the same bytes.
    #[tokio::test]
    async fn with_a_gpu_backend_the_tile_is_encoded_as_one_image() {
        let encoder = Arc::new(
            DdsEncoder::new(DdsFormat::BC1)
                .with_mipmap_compressor(Arc::new(HandsBack), Arc::new(IspcCompressor)),
        );
        assert!(!encoder.uses_build_helpers());
        let pools = ResourcePools::new(ResourcePoolConfig::new(1, 1, 4));
        let permits = vec![pools.try_acquire(ResourceType::CPU).unwrap()];
        let tile = encoder
            .encode_tile(
                tile_build(461, permits),
                &CancellationToken::new(),
                &CountingExecutor::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_same_bytes(
            &tile.dds,
            &whole_image(&DdsEncoder::new(DdsFormat::BC1), 461),
        );
        assert_eq!(
            pools.in_flight(ResourceType::CPU),
            0,
            "a lent permit is returned at once"
        );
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

    #[test]
    fn expected_size_is_the_read_gate_size_for_a_4096_tile() {
        assert_eq!(
            DdsEncoder::new(DdsFormat::BC1).expected_size(4096, 4096),
            crate::fuse::EXPECTED_DDS_SIZE
        );
    }

    // ------------------------------------------------------------------
    // The awaited encode (#422)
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

    /// A mipmap backend that hands every image back, as a failed GPU does.
    struct HandsBack;

    impl MipmapCompressor for HandsBack {
        fn compress_mipmap_chain(
            &self,
            image: image::RgbaImage,
            _format: DdsFormat,
            _mipmap_count: usize,
            _output: Vec<u8>,
        ) -> Result<ChainOutcome, crate::dds::DdsError> {
            Ok(ChainOutcome::Returned {
                image,
                reason: "GPU failed: test".to_string(),
            })
        }

        fn name(&self) -> &str {
            "hands-back"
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

    /// An image the GPU hands back is encoded by the fallback on the
    /// blocking executor, under the task's CPU permit, byte for byte what
    /// ISPC makes.
    #[tokio::test]
    async fn a_handed_back_image_is_the_ispc_encode_on_one_blocking_call() {
        let gpu = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_compressor(Arc::new(HandsBack), Arc::new(IspcCompressor));
        let adapter = Arc::new(gpu);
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

    /// An image handed back after its job was cancelled is not encoded on
    /// the CPU either: that encode is not paid for yet. The error ends the
    /// job as cancelled.
    #[tokio::test]
    async fn a_handed_back_image_of_a_cancelled_job_takes_no_blocking_call() {
        let gpu = DdsEncoder::new(DdsFormat::BC1)
            .with_mipmap_compressor(Arc::new(HandsBack), Arc::new(IspcCompressor));
        let adapter = Arc::new(gpu);
        let blocking = CountingExecutor::default();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = TextureEncoderAsync::encode(&adapter, varied(64, 64), &cancel, &blocking)
            .await
            .unwrap();
        assert!(result.unwrap_err().message.contains("cancelled"));
        assert_eq!(blocking.0.load(Ordering::SeqCst), 0);
    }
}
