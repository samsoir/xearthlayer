//! Provider adapter for the executor framework.
//!
//! [`AsyncProviderAdapter`] adapts an `AsyncProvider` to the executor's
//! `ChunkProvider` trait, with non-blocking I/O throughout, and
//! `map_provider_error` decides which provider errors are retried.

use crate::executor::{ChunkDownloadError, ChunkProvider};
use crate::provider::{AsyncProvider, ProviderError};
use bytes::Bytes;
use std::sync::Arc;

/// Maps provider errors to chunk download errors with retry semantics.
///
/// # HTTP 404
///
/// A 404 for a chunk is permanent (#301): every provider XEarthLayer ships
/// answers 404 when it has no tile at that position and zoom, and nothing
/// else. Token and session problems use other codes, so they stay retryable
/// and the provider's own refresh gets its chance:
///
/// - Apple: 404 outside coverage; expired tokens are 400, 403 or 410 and the
///   provider refreshes and retries once itself
/// - ArcGIS World Imagery and USGS (both ArcGIS tile servers): 404 for a
///   tile the cache does not hold
/// - Bing: 404 when no tile exists at the zoom (the usual answer is a
///   placeholder image, which arrives as a 200)
/// - Google GO2 (`khm`): 404 for a missing tile
/// - Google Map Tiles API: 404 for a missing tile; a bad session or key is
///   400 or 403
/// - MapBox: 404 "Tile not found"
///
/// Retrying a 404 cannot succeed; it only spends permits and backoff time in
/// the minutes when the pipeline is already under load.
fn map_provider_error(err: ProviderError) -> ChunkDownloadError {
    match err {
        // Transport failures (connect, send, read) are transient
        ProviderError::HttpError(msg) | ProviderError::Connect(msg) => {
            ChunkDownloadError::retryable(msg)
        }
        // No imagery at this position: retrying cannot succeed, and a tile
        // missing it is as whole as it will ever be (#523). The message is
        // the error's own text, whose URL shows no credential.
        e @ ProviderError::HttpStatus { status: 404, .. } => {
            ChunkDownloadError::no_imagery(e.to_string())
        }
        // Any other status (5xx, 429, token expiry) may clear on retry
        e @ ProviderError::HttpStatus { .. } => ChunkDownloadError::retryable(e.to_string()),
        // These are permanent failures - retrying won't help
        ProviderError::UnsupportedCoordinates { row, col, zoom } => {
            ChunkDownloadError::permanent(format!(
                "unsupported coordinates: ({}, {}) at zoom {}",
                row, col, zoom
            ))
        }
        ProviderError::UnsupportedZoom(zoom) => {
            ChunkDownloadError::permanent(format!("unsupported zoom level: {}", zoom))
        }
        ProviderError::InvalidResponse(msg) => {
            ChunkDownloadError::permanent(format!("invalid response: {}", msg))
        }
        ProviderError::ProviderSpecific(msg) => {
            // Provider-specific errors could be either - assume permanent to be safe
            ChunkDownloadError::permanent(format!("provider error: {}", msg))
        }
    }
}

/// Adapts an async `AsyncProvider` to the `ChunkProvider` trait.
///
/// Non-blocking I/O throughout, so downloads never hold a blocking thread.
///
/// # Example
///
/// ```ignore
/// use xearthlayer::provider::{AsyncBingMapsProvider, AsyncReqwestClient};
/// use xearthlayer::executor::AsyncProviderAdapter;
/// use std::sync::Arc;
///
/// let http = AsyncReqwestClient::new()?;
/// let provider = Arc::new(AsyncBingMapsProvider::new(http));
/// let adapter = AsyncProviderAdapter::new(provider);
/// // adapter implements ChunkProvider with true async I/O
/// ```
pub struct AsyncProviderAdapter<P: AsyncProvider> {
    provider: Arc<P>,
}

impl<P: AsyncProvider> AsyncProviderAdapter<P> {
    /// Creates a new async provider adapter from an owned provider.
    pub fn new(provider: P) -> Self {
        Self {
            provider: Arc::new(provider),
        }
    }

    /// Creates a new async provider adapter from an Arc-wrapped provider.
    ///
    /// Use this when you need to share the provider across multiple adapters.
    pub fn from_arc(provider: Arc<P>) -> Self {
        Self { provider }
    }
}

impl<P: AsyncProvider + 'static> ChunkProvider for AsyncProviderAdapter<P> {
    async fn download_chunk(
        &self,
        row: u32,
        col: u32,
        zoom: u8,
    ) -> Result<Bytes, ChunkDownloadError> {
        self.provider
            .download_chunk(row, col, zoom)
            .await
            .map_err(map_provider_error)
            .map(Bytes::from)
    }

    fn name(&self) -> &str {
        self.provider.name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mock for async AsyncProvider
    struct MockAsyncProvider {
        name: String,
        response: Result<Vec<u8>, ProviderError>,
    }

    impl MockAsyncProvider {
        fn success(data: Vec<u8>) -> Self {
            Self {
                name: "mock_async".to_string(),
                response: Ok(data),
            }
        }

        fn failing(err: ProviderError) -> Self {
            Self {
                name: "mock_async".to_string(),
                response: Err(err),
            }
        }
    }

    impl AsyncProvider for MockAsyncProvider {
        async fn download_chunk(
            &self,
            _row: u32,
            _col: u32,
            _zoom: u8,
        ) -> Result<Vec<u8>, ProviderError> {
            self.response.clone()
        }

        fn name(&self) -> &str {
            &self.name
        }

        fn min_zoom(&self) -> u8 {
            0
        }

        fn max_zoom(&self) -> u8 {
            22
        }
    }

    // AsyncProviderAdapter tests

    #[tokio::test]
    async fn test_async_provider_adapter_success() {
        let provider = MockAsyncProvider::success(vec![1, 2, 3]);
        let adapter = AsyncProviderAdapter::new(provider);

        let result = adapter.download_chunk(100, 200, 16).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn test_async_provider_adapter_connect_failure_is_retryable() {
        let provider = MockAsyncProvider::failing(ProviderError::Connect("refused".to_string()));
        let adapter = AsyncProviderAdapter::new(provider);

        let err = adapter.download_chunk(100, 200, 16).await.unwrap_err();
        assert!(err.is_retryable);
    }

    #[tokio::test]
    async fn test_async_provider_adapter_unsupported_zoom_is_permanent() {
        let provider = MockAsyncProvider::failing(ProviderError::UnsupportedZoom(25));
        let adapter = AsyncProviderAdapter::new(provider);

        let err = adapter.download_chunk(100, 200, 25).await.unwrap_err();
        assert!(!err.is_retryable);
        assert!(
            !err.no_imagery,
            "permanent, but not the provider saying it has no imagery here"
        );
    }

    #[tokio::test]
    async fn test_async_provider_adapter_http_error_is_retryable() {
        let provider = MockAsyncProvider::failing(ProviderError::HttpError("timeout".to_string()));
        let adapter = AsyncProviderAdapter::new(provider);

        let result = adapter.download_chunk(100, 200, 16).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.is_retryable);
    }

    #[test]
    fn test_async_provider_adapter_name() {
        let provider = MockAsyncProvider::success(vec![]);
        let adapter = AsyncProviderAdapter::new(provider);
        assert_eq!(adapter.name(), "mock_async");
    }

    // Issue #301: the retry decision must come from the real HTTP response,
    // so these tests go through a real client against a local server.

    /// Serves `status_line` to every connection and returns the address.
    async fn serve_status(status_line: &'static str) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buf[..n]),
                        }
                    }
                    let response = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        addr
    }

    fn adapter_for(
        addr: std::net::SocketAddr,
    ) -> AsyncProviderAdapter<
        crate::provider::AsyncBingMapsProvider<crate::provider::AsyncReqwestClient>,
    > {
        let http = crate::provider::AsyncReqwestClient::new().unwrap();
        let provider = crate::provider::AsyncBingMapsProvider::with_base_url(
            http,
            format!("http://{addr}/a{{quadkey}}.jpeg?g=1"),
        );
        AsyncProviderAdapter::new(provider)
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn http_404_from_the_provider_is_permanent() {
        let addr = serve_status("404 Not Found").await;
        let adapter = adapter_for(addr);

        let err = adapter.download_chunk(100, 200, 16).await.unwrap_err();

        assert!(
            !err.is_retryable,
            "a 404 means the provider has no imagery here; retrying cannot succeed: {err}"
        );
        assert!(err.no_imagery, "a 404 is no imagery here (#523): {err}");
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn http_503_from_the_provider_is_retryable() {
        let addr = serve_status("503 Service Unavailable").await;
        let adapter = adapter_for(addr);

        let err = adapter.download_chunk(100, 200, 16).await.unwrap_err();

        assert!(err.is_retryable, "a 503 is transient: {err}");
        assert!(!err.no_imagery, "{err}");
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_status_error_message_never_shows_a_credential() {
        let addr = serve_status("404 Not Found").await;
        let http = crate::provider::AsyncReqwestClient::new().unwrap();
        let provider = crate::provider::AsyncBingMapsProvider::with_base_url(
            http,
            format!("http://{addr}/a{{quadkey}}.jpeg?g=1&key=SECRETKEY"),
        );
        let adapter = AsyncProviderAdapter::new(provider);

        let err = adapter.download_chunk(100, 200, 16).await.unwrap_err();

        assert!(!err.is_retryable, "{err}");
        assert!(!err.message.contains("SECRETKEY"), "{err}");
        assert!(err.message.starts_with("HTTP 404 from http://"), "{err}");
    }

    #[test]
    fn status_errors_keep_their_retry_class_and_lose_their_credentials() {
        let apple =
            "https://gspe11-ssl.ls.apple.com/tile?z=16&x=1&y=2&v=10491&accessKey=APPLESECRET";
        let google =
            "https://tile.googleapis.com/v1/2dtiles/16/1/2?session=SESSIONSECRET&key=GOOGLESECRET";
        for (status, url, retryable) in
            [(404, apple, false), (429, google, true), (503, apple, true)]
        {
            let err = map_provider_error(ProviderError::HttpStatus {
                status,
                url: url.to_string(),
            });
            assert_eq!(err.is_retryable, retryable, "{status}");
            assert_eq!(err.no_imagery, status == 404, "{status}");
            assert!(err
                .message
                .starts_with(&format!("HTTP {status} from https://")));
            for secret in ["APPLESECRET", "SESSIONSECRET", "GOOGLESECRET"] {
                assert!(!err.message.contains(secret), "{}", err.message);
            }
        }
    }
}
