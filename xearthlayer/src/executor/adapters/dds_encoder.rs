//! The executor's encode port on `DdsEncoder` (#446).
//!
//! A job's encode goes in two steps (#422): `DdsEncoder::encode_awaiting`
//! is awaited, so a GPU encoder's wait for its worker parks no thread, and
//! whatever CPU work is left ([`AwaitedEncode::Cpu`]: the whole encode with
//! a CPU encoder, or an image the GPU handed back) runs on the task's
//! blocking executor, under its CPU permit.

use crate::dds::{AwaitedEncode, DdsEncoder};
use crate::executor::{BlockingExecutor, ExecutorError, TextureEncodeError, TextureEncoderAsync};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::DdsError;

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

    use crate::dds::{ChainOutcome, DdsFormat, IspcCompressor, MipmapCompressor};
    use crate::executor::traits::BlockingExecutor;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
