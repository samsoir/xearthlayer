//! Apple Maps satellite imagery provider.
//!
//! Provides access to Apple Maps satellite imagery via their MapKit JS API.
//! Uses DuckDuckGo's map integration to obtain access tokens.
//!
//! # URL Pattern
//!
//! `https://sat-cdn.apple-mapkit.com/tile?style=7&size=1&scale=1&z={zoom}&x={col}&y={row}&v={version}&accessKey={token}`
//!
//! - `style=7` - Satellite imagery
//! - `size=1` and `scale=1` - Standard tile size
//! - `v` - API version number
//! - `accessKey` - Dynamic access token
//!
//! # Token Acquisition
//!
//! Tokens are obtained through a two-step process:
//! 1. Fetch a bearer token from DuckDuckGo's local.js endpoint
//! 2. Use that to authenticate with Apple's MapKit bootstrap API
//! 3. Extract the access key and version from the satellite tile source
//!
//! Tokens may expire, requiring automatic refresh on 400/403/410 responses.
//!
//! # Coordinate System
//!
//! Uses standard Web Mercator XYZ tile coordinates:
//! - X: Column (0 to 2^zoom - 1, west to east)
//! - Y: Row (0 to 2^zoom - 1, north to south)
//! - Z: Zoom level (0 to 20)

mod credentials;
#[allow(dead_code)] // used by the shell from Task 6
mod selection;

pub use selection::AppleHost;

use crate::provider::{AsyncHttpClient, AsyncProvider, HttpClient, Provider, ProviderError};
use credentials::{fetch_credentials_async, fetch_credentials_sync, AppleTokenManager};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{error, info, warn};

/// Timeout for acquiring the refresh lock.
/// Prevents indefinite blocking if token refresh hangs.
const REFRESH_LOCK_TIMEOUT: Duration = Duration::from_secs(15);

/// Origin header required by Apple Maps (tokens are bound to this origin).
const APPLE_ORIGIN: &str = "https://duckduckgo.com";

/// Referer header required by Apple Maps.
const APPLE_REFERER: &str = "https://duckduckgo.com/";

/// Minimum zoom level supported by Apple Maps.
const MIN_ZOOM: u8 = 0;

/// Maximum zoom level supported by Apple Maps satellite imagery.
const MAX_ZOOM: u8 = 20;

/// Shared status for Apple Maps token health.
///
/// This can be cloned and shared with the UI to display token status.
#[derive(Clone, Default)]
pub struct AppleTokenStatus {
    inner: Arc<AppleTokenStatusInner>,
}

#[derive(Default)]
struct AppleTokenStatusInner {
    /// Number of successful token refreshes
    refresh_success_count: AtomicU64,
    /// Number of failed token refresh attempts
    refresh_failure_count: AtomicU64,
    /// Last refresh error message (if any)
    last_error: RwLock<Option<String>>,
    /// Timestamp of last successful refresh
    last_success: RwLock<Option<Instant>>,
    /// Whether the token is currently valid
    token_valid: RwLock<bool>,
}

impl AppleTokenStatus {
    /// Create a new status tracker with token initially valid.
    pub fn new_valid() -> Self {
        let status = Self::default();
        *status.inner.token_valid.write().unwrap() = true;
        status
    }

    /// Record a successful token refresh.
    pub fn record_success(&self) {
        self.inner
            .refresh_success_count
            .fetch_add(1, Ordering::Relaxed);
        *self.inner.last_success.write().unwrap() = Some(Instant::now());
        *self.inner.last_error.write().unwrap() = None;
        *self.inner.token_valid.write().unwrap() = true;
    }

    /// Record a failed token refresh.
    pub fn record_failure(&self, error: &str) {
        self.inner
            .refresh_failure_count
            .fetch_add(1, Ordering::Relaxed);
        *self.inner.last_error.write().unwrap() = Some(error.to_string());
        *self.inner.token_valid.write().unwrap() = false;
    }

    /// Check if the token is currently valid.
    pub fn is_valid(&self) -> bool {
        *self.inner.token_valid.read().unwrap()
    }

    /// Get the last error message, if any.
    pub fn last_error(&self) -> Option<String> {
        self.inner.last_error.read().unwrap().clone()
    }

    /// Get the number of successful refreshes.
    pub fn refresh_success_count(&self) -> u64 {
        self.inner.refresh_success_count.load(Ordering::Relaxed)
    }

    /// Get the number of failed refresh attempts.
    pub fn refresh_failure_count(&self) -> u64 {
        self.inner.refresh_failure_count.load(Ordering::Relaxed)
    }

    /// Get a snapshot for display.
    pub fn snapshot(&self) -> AppleTokenStatusSnapshot {
        AppleTokenStatusSnapshot {
            is_valid: self.is_valid(),
            refresh_success_count: self.refresh_success_count(),
            refresh_failure_count: self.refresh_failure_count(),
            last_error: self.last_error(),
        }
    }
}

/// Snapshot of Apple token status for UI display.
#[derive(Clone, Debug)]
pub struct AppleTokenStatusSnapshot {
    pub is_valid: bool,
    pub refresh_success_count: u64,
    pub refresh_failure_count: u64,
    pub last_error: Option<String>,
}

/// Apple Maps satellite imagery provider.
///
/// Provides access to Apple Maps satellite imagery via DuckDuckGo's
/// MapKit integration. Tokens are automatically acquired and refreshed.
///
/// # Example
///
/// ```ignore
/// use xearthlayer::provider::{AppleMapsProvider, ReqwestClient};
///
/// let client = ReqwestClient::new().unwrap();
/// let provider = AppleMapsProvider::new(client)?;
/// // Use provider with TileOrchestrator...
/// ```
pub struct AppleMapsProvider<C: HttpClient> {
    http_client: C,
    token_manager: AppleTokenManager,
}

impl<C: HttpClient + Clone> AppleMapsProvider<C> {
    /// Creates a new Apple Maps provider.
    ///
    /// This will fetch initial credentials from DuckDuckGo/Apple.
    ///
    /// # Errors
    ///
    /// Returns an error if credential acquisition fails.
    pub fn new(http_client: C) -> Result<Self, ProviderError> {
        let credentials = fetch_credentials_sync(&http_client)?;
        Ok(Self {
            http_client,
            token_manager: AppleTokenManager::with_credentials(credentials),
        })
    }

    /// Builds the tile URL for the given coordinates.
    fn build_url(&self, row: u32, col: u32, zoom: u8) -> String {
        let creds = self.token_manager.get_credentials();
        format!(
            "{}?style=7&size=1&scale=1&z={}&x={}&y={}&v={}&accessKey={}",
            creds.sat_cdn_base, zoom, col, row, creds.version, creds.access_key
        )
    }

    /// Refresh credentials after an authentication failure.
    ///
    /// Fetches new credentials and atomically swaps them into the token manager.
    /// Old credentials remain available during the fetch to avoid race conditions
    /// with concurrent requests.
    fn refresh_credentials(&self) -> Result<(), ProviderError> {
        // Note: We intentionally do NOT clear credentials before fetching.
        // Clearing creates a window where concurrent requests would fail.
        // Instead, set_credentials() atomically swaps to new credentials.
        let credentials = fetch_credentials_sync(&self.http_client)?;
        self.token_manager.set_credentials(credentials);
        Ok(())
    }
}

impl<C: HttpClient + Clone> Provider for AppleMapsProvider<C> {
    fn download_chunk(&self, row: u32, col: u32, zoom: u8) -> Result<Vec<u8>, ProviderError> {
        if !self.supports_zoom(zoom) {
            return Err(ProviderError::UnsupportedZoom(zoom));
        }

        let url = self.build_url(row, col, zoom);
        match self.http_client.get(&url) {
            Ok(data) => Ok(data),
            Err(ProviderError::HttpStatus {
                status: 400 | 403 | 410,
                ..
            }) => {
                // Token expired or invalid, refresh and retry
                // Apple Maps may return 400, 403, or 410 for expired tokens
                self.refresh_credentials()?;
                let url = self.build_url(row, col, zoom);
                self.http_client.get(&url)
            }
            Err(e) => Err(e),
        }
    }

    fn name(&self) -> &str {
        "Apple Maps"
    }

    fn min_zoom(&self) -> u8 {
        MIN_ZOOM
    }

    fn max_zoom(&self) -> u8 {
        MAX_ZOOM
    }
}

/// Async Apple Maps satellite imagery provider.
///
/// Provides access to Apple Maps satellite imagery with non-blocking I/O.
/// This is the preferred provider for high-throughput scenarios.
pub struct AsyncAppleMapsProvider<C: AsyncHttpClient> {
    http_client: C,
    token_manager: AppleTokenManager,
    status: AppleTokenStatus,
    /// Lock to serialize token refresh attempts
    refresh_lock: Arc<AsyncMutex<()>>,
}

impl<C: AsyncHttpClient + Clone> AsyncAppleMapsProvider<C> {
    /// Creates a new async Apple Maps provider.
    ///
    /// This will fetch initial credentials from DuckDuckGo/Apple.
    ///
    /// # Errors
    ///
    /// Returns an error if credential acquisition fails.
    pub async fn new(http_client: C) -> Result<Self, ProviderError> {
        info!("Initializing Apple Maps provider - fetching access token");
        let credentials = fetch_credentials_async(&http_client).await?;
        info!("Apple Maps token acquired successfully");
        Ok(Self {
            http_client,
            token_manager: AppleTokenManager::with_credentials(credentials),
            status: AppleTokenStatus::new_valid(),
            refresh_lock: Arc::new(AsyncMutex::new(())),
        })
    }

    /// Get the shared token status for UI display.
    pub fn token_status(&self) -> AppleTokenStatus {
        self.status.clone()
    }

    /// Builds the tile URL for the given coordinates.
    fn build_url(&self, row: u32, col: u32, zoom: u8) -> String {
        let creds = self.token_manager.get_credentials();
        format!(
            "{}?style=7&size=1&scale=1&z={}&x={}&y={}&v={}&accessKey={}",
            creds.sat_cdn_base, zoom, col, row, creds.version, creds.access_key
        )
    }

    /// Refresh credentials after an authentication failure.
    ///
    /// Uses a lock to ensure only one refresh happens at a time.
    /// The `failed_generation` parameter is the generation when the failure occurred;
    /// if the current generation is different, another request already refreshed the token.
    ///
    /// Includes a timeout on lock acquisition to prevent indefinite blocking
    /// if the refresh process hangs.
    async fn refresh_credentials_if_needed(
        &self,
        failed_generation: u64,
    ) -> Result<(), ProviderError> {
        // Acquire the refresh lock with timeout to prevent deadlock
        let lock_result =
            tokio::time::timeout(REFRESH_LOCK_TIMEOUT, self.refresh_lock.lock()).await;

        let _lock = match lock_result {
            Ok(guard) => guard,
            Err(_) => {
                // Timeout waiting for lock - another refresh is taking too long
                // Check if credentials were refreshed anyway (generation changed)
                let current_generation = self.token_manager.get_generation();
                if current_generation != failed_generation {
                    // Token was refreshed by another request, we can proceed
                    return Ok(());
                }
                // Still stale - return error to trigger retry with existing credentials
                warn!("Timeout waiting for Apple Maps token refresh lock");
                return Err(ProviderError::ProviderSpecific(
                    "Token refresh lock timeout".to_string(),
                ));
            }
        };

        // Check if another request already refreshed the token while we were waiting
        let current_generation = self.token_manager.get_generation();
        if current_generation != failed_generation {
            // Token was already refreshed by another request, skip
            return Ok(());
        }

        warn!("Apple Maps token expired - attempting refresh");
        // Note: We intentionally do NOT clear credentials before fetching.
        // Clearing creates a window where concurrent requests would fail with
        // "credentials not available". Instead, set_credentials() atomically
        // swaps to new credentials.

        match fetch_credentials_async(&self.http_client).await {
            Ok(credentials) => {
                self.token_manager.set_credentials(credentials);
                self.status.record_success();
                info!("Apple Maps token refreshed successfully");
                Ok(())
            }
            Err(e) => {
                let error_msg = format!("Token refresh failed: {}", e);
                error!("{}", error_msg);
                self.status.record_failure(&error_msg);
                Err(e)
            }
        }
    }
}

impl<C: AsyncHttpClient + Clone> AsyncProvider for AsyncAppleMapsProvider<C> {
    async fn download_chunk(&self, row: u32, col: u32, zoom: u8) -> Result<Vec<u8>, ProviderError> {
        if !self.supports_zoom(zoom) {
            return Err(ProviderError::UnsupportedZoom(zoom));
        }

        // Required headers - Apple Maps tokens are bound to the DuckDuckGo origin
        let headers = [("Origin", APPLE_ORIGIN), ("Referer", APPLE_REFERER)];

        // Capture the generation before making the request
        let generation_before = self.token_manager.get_generation();
        let url = self.build_url(row, col, zoom);

        match self.http_client.get_with_headers(&url, &headers).await {
            Ok(data) => Ok(data),
            Err(ProviderError::HttpStatus {
                status: error_code @ (400 | 403 | 410),
                ..
            }) => {
                // Token expired or invalid, refresh and retry
                // Apple Maps may return 400 Bad Request, 403 Forbidden, or 410 Gone
                // for expired/invalid tokens

                // Use generation-based refresh to avoid concurrent refresh stampede
                if let Err(e) = self.refresh_credentials_if_needed(generation_before).await {
                    // Refresh failed - log and return original error
                    error!("Failed to refresh Apple Maps token: {}", e);
                    return Err(ProviderError::ProviderSpecific(format!(
                        "Token refresh failed: {}",
                        e
                    )));
                }

                // Retry with new token (or token refreshed by another request)
                let url = self.build_url(row, col, zoom);
                match self.http_client.get_with_headers(&url, &headers).await {
                    Ok(data) => Ok(data),
                    Err(e) => {
                        // Only log once per tile, not per chunk
                        if row.is_multiple_of(16) && col.is_multiple_of(16) {
                            warn!(
                                row = row,
                                col = col,
                                zoom = zoom,
                                error_code = error_code,
                                "Apple Maps request failed after token refresh"
                            );
                        }
                        Err(e)
                    }
                }
            }
            Err(e) => Err(e),
        }
    }

    fn name(&self) -> &str {
        "Apple Maps"
    }

    fn min_zoom(&self) -> u8 {
        MIN_ZOOM
    }

    fn max_zoom(&self) -> u8 {
        MAX_ZOOM
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zoom_constants() {
        assert_eq!(MIN_ZOOM, 0);
        assert_eq!(MAX_ZOOM, 20);
    }

    #[test]
    fn test_token_status_lifecycle() {
        let status = AppleTokenStatus::new_valid();
        assert!(status.is_valid());
        assert_eq!(status.refresh_success_count(), 0);
        assert_eq!(status.refresh_failure_count(), 0);
        assert!(status.last_error().is_none());

        // Record a success
        status.record_success();
        assert!(status.is_valid());
        assert_eq!(status.refresh_success_count(), 1);

        // Record a failure
        status.record_failure("Test error");
        assert!(!status.is_valid());
        assert_eq!(status.refresh_failure_count(), 1);
        assert_eq!(status.last_error(), Some("Test error".to_string()));

        // Snapshot
        let snapshot = status.snapshot();
        assert!(!snapshot.is_valid);
        assert_eq!(snapshot.refresh_success_count, 1);
        assert_eq!(snapshot.refresh_failure_count, 1);
        assert_eq!(snapshot.last_error, Some("Test error".to_string()));
    }

    // Issue #301: the token-refresh arm matches on the response status, not
    // on digits found in the error text.

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Serves credentials for the token endpoints and `tile_status` for tiles.
    #[derive(Clone)]
    struct RoutingClient {
        tile_status: u16,
        tile_calls: Arc<AtomicUsize>,
        bootstrap_calls: Arc<AtomicUsize>,
    }

    impl RoutingClient {
        fn new(tile_status: u16) -> Self {
            Self {
                tile_status,
                tile_calls: Arc::new(AtomicUsize::new(0)),
                bootstrap_calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl HttpClient for RoutingClient {
        fn get(&self, url: &str) -> Result<Vec<u8>, ProviderError> {
            if url == credentials::DUCKDUCKGO_TOKEN_URL {
                return Ok(br#"DDG.Data.mapsAPIKey = "ddg_token_long_enough";"#.to_vec());
            }
            self.tile_calls.fetch_add(1, Ordering::SeqCst);
            Err(ProviderError::HttpStatus {
                status: self.tile_status,
                url: url.to_string(),
            })
        }

        fn get_with_bearer(&self, _url: &str, _token: &str) -> Result<Vec<u8>, ProviderError> {
            self.bootstrap_calls.fetch_add(1, Ordering::SeqCst);
            Ok(br#"{"tileSources":[{"tileSource":"satellite","domains":["sat-cdn.apple-mapkit.com"],"path":"/tile?style=7&v=9571&accessKey=key123"}]}"#.to_vec())
        }

        fn post_json(&self, _url: &str, _body: &str) -> Result<Vec<u8>, ProviderError> {
            unreachable!("the Apple provider never POSTs")
        }
    }

    #[test]
    fn http_403_refreshes_the_token_and_retries_once() {
        let client = RoutingClient::new(403);
        let provider = AppleMapsProvider::new(client.clone()).unwrap();
        assert_eq!(client.bootstrap_calls.load(Ordering::SeqCst), 1);

        let result = provider.download_chunk(100, 200, 15);

        assert!(result.is_err());
        assert_eq!(
            client.bootstrap_calls.load(Ordering::SeqCst),
            2,
            "a 403 must refresh the credentials"
        );
        assert_eq!(
            client.tile_calls.load(Ordering::SeqCst),
            2,
            "the tile must be retried once with the new token"
        );
    }

    #[test]
    fn http_404_is_returned_without_a_token_refresh() {
        let client = RoutingClient::new(404);
        let provider = AppleMapsProvider::new(client.clone()).unwrap();

        let result = provider.download_chunk(100, 200, 15);

        assert!(
            matches!(result, Err(ProviderError::HttpStatus { status: 404, .. })),
            "got {result:?}"
        );
        assert_eq!(client.bootstrap_calls.load(Ordering::SeqCst), 1);
        assert_eq!(client.tile_calls.load(Ordering::SeqCst), 1);
    }
}
