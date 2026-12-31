//! Apple Maps satellite imagery provider.
//!
//! Provides access to Apple Maps satellite imagery from the MapKit JS
//! service. DuckDuckGo's map integration supplies the token that opens
//! Apple's bootstrap, which gives the access key.
//!
//! # Hosts
//!
//! Tiles come from `gspe11-ssl.ls.apple.com` (Apple's CDN, HTTP/2) first.
//! `sat-cdn.apple-mapkit.com` (the MapKit JS host the bootstrap names,
//! HTTP/1.1) is the fallback, used once gspe11 refuses a fresh key that
//! sat-cdn accepts. gspe11 is also left after three connection failures in a
//! row (DNS, a refused connection) while sat-cdn answers. gspe11 is tried
//! again after 1, 2, 4 ... 64 minutes.
//! One key serves both hosts. sat-cdn URLs look like:
//!
//! `https://sat-cdn.apple-mapkit.com/tile?style=7&size=1&scale=1&z={zoom}&x={col}&y={row}&v={version}&accessKey={token}`
//!
//! - `style=7` - Satellite imagery
//! - `size=1` and `scale=1` - Standard tile size
//! - `v` - Tile version number
//! - `accessKey` - Dynamic access key
//!
//! # Key Acquisition
//!
//! The key is obtained in three steps:
//! 1. Fetch a bearer token from DuckDuckGo's local.js endpoint
//! 2. Use that to authenticate with Apple's MapKit bootstrap API
//! 3. Extract the access key, version, host and `expiresInSeconds` from the
//!    satellite tile source
//!
//! The key is refreshed at four fifths of its lifetime, ahead of expiry, and
//! again on a 400/403/410 response.
//!
//! # Coordinate System
//!
//! Uses standard Web Mercator XYZ tile coordinates:
//! - X: Column (0 to 2^zoom - 1, west to east)
//! - Y: Row (0 to 2^zoom - 1, north to south)
//! - Z: Zoom level (0 to 20)

mod credentials;
mod selection;
mod tile_client;

pub use selection::AppleHost;

use crate::provider::{
    AsyncHttpClient, AsyncProvider, HostProtocols, HttpClient, Protocol, ProtocolReader,
    ProtocolSource, Provider, ProviderError,
};
use credentials::{
    fetch_credentials_async, fetch_credentials_sync, Ahead, AppleCredentials, AppleTokenManager,
};
use selection::{Route, Selection, RETEST_LADDER, UNREACHABLE_BEFORE_FALLBACK};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::{Duration, Instant};
use tile_client::{AppleTileClient, TileAnswer, GSPE11_TILE_URL};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, error, info, warn};

/// After a failed refresh ahead of expiry, tried again this often until the
/// key expires (#506).
const REFRESH_RETRY: Duration = Duration::from_secs(30);

/// Timeout for acquiring the refresh lock.
/// Prevents indefinite blocking if token refresh hangs.
const REFRESH_LOCK_TIMEOUT: Duration = Duration::from_secs(15);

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

    /// Builds the tile URL for the given coordinates (sat-cdn: the sync
    /// provider stays on the MapKit JS host).
    fn build_url(&self, row: u32, col: u32, zoom: u8) -> String {
        let creds = self.token_manager.get_credentials();
        AppleTileClient::new(creds.sat_cdn_base.clone()).url(&creds, row, col, zoom)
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

/// Async Apple Maps satellite imagery provider (#506): the shell.
///
/// Its interface is the one it always had. Inside, a tile client per host:
/// gspe11 (Apple's own CDN, HTTP/2) first, sat-cdn (the MapKit JS host,
/// HTTP/1.1) once gspe11 refuses a key sat-cdn accepts or cannot be reached
/// three times in a row while sat-cdn answers, gspe11 re-tested after 1, 2,
/// 4 ... 64 minutes. One key serves both; it is refreshed at
/// four fifths of its lifetime and whenever a host refuses it.
pub struct AsyncAppleMapsProvider<C: AsyncHttpClient + HostProtocols + 'static> {
    shared: Arc<Shared<C>>,
}

/// The shell's reading of the time. Production reads the runtime's clock
/// ([`real_clock`]); a test sets its own.
type NowFn = Arc<dyn Fn() -> tokio::time::Instant + Send + Sync>;

/// The runtime's clock: what the shell read before the clock was injected.
fn real_clock() -> NowFn {
    Arc::new(tokio::time::Instant::now)
}

struct Shared<C> {
    http_client: C,
    tokens: AppleTokenManager,
    status: AppleTokenStatus,
    /// Serializes token refreshes.
    refresh_lock: AsyncMutex<()>,
    gspe11: AppleTileClient,
    sat_cdn: AppleTileClient,
    selection: Selection,
    clock: NowFn,
}

impl<C: AsyncHttpClient + HostProtocols + 'static> AsyncAppleMapsProvider<C> {
    /// Creates a new async Apple Maps provider.
    ///
    /// This will fetch initial credentials from DuckDuckGo/Apple.
    ///
    /// # Errors
    ///
    /// Returns an error if credential acquisition fails.
    pub async fn new(http_client: C) -> Result<Self, ProviderError> {
        Self::start(http_client, Selection::new()).await
    }

    /// A provider on one host for good, for measurements.
    #[doc(hidden)]
    pub async fn pinned(http_client: C, host: AppleHost) -> Result<Self, ProviderError> {
        Self::start(http_client, Selection::pinned(host)).await
    }

    async fn start(http_client: C, selection: Selection) -> Result<Self, ProviderError> {
        info!("Initializing Apple Maps provider - fetching access token");
        let credentials = fetch_credentials_async(&http_client).await?;
        info!("Apple Maps token acquired successfully");
        let provider = Self::from_parts(http_client, credentials, selection, real_clock());
        tokio::spawn(refresh_ahead(Arc::downgrade(&provider.shared)));
        Ok(provider)
    }

    /// The shell over credentials already fetched. Spawns nothing: `start`
    /// adds the refresher.
    fn from_parts(
        http_client: C,
        credentials: AppleCredentials,
        selection: Selection,
        clock: NowFn,
    ) -> Self {
        let sat_cdn = AppleTileClient::new(credentials.sat_cdn_base.clone());
        let tokens = AppleTokenManager::with_credentials_at(credentials, clock());
        Self {
            shared: Arc::new(Shared {
                http_client,
                tokens,
                status: AppleTokenStatus::new_valid(),
                refresh_lock: AsyncMutex::new(()),
                gspe11: AppleTileClient::new(GSPE11_TILE_URL),
                sat_cdn,
                selection,
                clock,
            }),
        }
    }

    /// Get the shared token status for UI display.
    pub fn token_status(&self) -> AppleTokenStatus {
        self.shared.status.clone()
    }

    /// The protocol of the host in use, for the dashboard's Provider line.
    pub fn protocol_reader(&self) -> ProtocolReader {
        ProtocolReader::new(Arc::new(ActiveHostProtocol {
            shared: Arc::downgrade(&self.shared),
        }))
    }
}

impl<C: AsyncHttpClient + HostProtocols + 'static> Shared<C> {
    fn client(&self, host: AppleHost) -> &AppleTileClient {
        match host {
            AppleHost::Gspe11 => &self.gspe11,
            AppleHost::SatCdn => &self.sat_cdn,
        }
    }

    /// Refresh credentials, once across requests: `failed_generation` is
    /// the generation the caller's key had; if it has moved on, another
    /// request (or the refresh ahead of expiry) already refreshed.
    ///
    /// `ahead` is a refresh before expiry: the key still works, so a failure
    /// is a warning (it is tried again), not an error.
    async fn refresh_credentials_if_needed(
        &self,
        failed_generation: u64,
        ahead: bool,
    ) -> Result<(), ProviderError> {
        let lock_result =
            tokio::time::timeout(REFRESH_LOCK_TIMEOUT, self.refresh_lock.lock()).await;
        let _lock = match lock_result {
            Ok(guard) => guard,
            Err(_) => {
                if self.tokens.get_generation() != failed_generation {
                    return Ok(());
                }
                warn!("Timeout waiting for Apple Maps token refresh lock");
                return Err(ProviderError::ProviderSpecific(
                    "Token refresh lock timeout".to_string(),
                ));
            }
        };
        if self.tokens.get_generation() != failed_generation {
            return Ok(());
        }
        info!("Refreshing Apple Maps access key");
        match fetch_credentials_async(&self.http_client).await {
            Ok(credentials) => {
                self.tokens.set_credentials_at(credentials, (self.clock)());
                self.status.record_success();
                info!("Apple Maps token refreshed successfully");
                Ok(())
            }
            Err(e) => {
                let error_msg = format!("Token refresh failed: {}", e);
                if ahead {
                    warn!("{}; the key still works, trying again", error_msg);
                } else {
                    error!("{}", error_msg);
                }
                self.status.record_failure(&error_msg);
                Err(e)
            }
        }
    }

    /// One tile from `host`; refused, the key is refreshed and the tile
    /// asked for once more.
    async fn fetch_refreshing(
        &self,
        host: AppleHost,
        row: u32,
        col: u32,
        zoom: u8,
    ) -> Result<TileAnswer, ProviderError> {
        let client = self.client(host);
        let generation = self.tokens.get_generation();
        let answer = client
            .fetch(
                &self.http_client,
                &self.tokens.get_credentials(),
                row,
                col,
                zoom,
            )
            .await;
        let TileAnswer::Refused(_) = answer else {
            return Ok(answer);
        };
        if let Err(e) = self.refresh_credentials_if_needed(generation, false).await {
            error!("Failed to refresh Apple Maps token: {}", e);
            return Err(ProviderError::ProviderSpecific(format!(
                "Token refresh failed: {}",
                e
            )));
        }
        Ok(client
            .fetch(
                &self.http_client,
                &self.tokens.get_credentials(),
                row,
                col,
                zoom,
            )
            .await)
    }

    async fn tile_from_gspe11(
        &self,
        row: u32,
        col: u32,
        zoom: u8,
    ) -> Result<Vec<u8>, ProviderError> {
        let answer = self
            .fetch_refreshing(AppleHost::Gspe11, row, col, zoom)
            .await?;
        if !matches!(answer, TileAnswer::Unreachable(_)) {
            // The host answered: a tile, a refusal or another failure.
            self.selection.gspe11_answered();
        }
        match answer {
            TileAnswer::Tile(body) => Ok(body),
            TileAnswer::Failed(e) => Err(e),
            TileAnswer::Unreachable(e) if self.selection.is_pinned() => Err(e),
            TileAnswer::Unreachable(e) => {
                // gspe11 or the network? sat-cdn decides; both failing is the
                // network, and counts nothing.
                let body = self
                    .tile_from_sat_cdn(row, col, zoom)
                    .await
                    .map_err(|_| e)?;
                if self.selection.gspe11_unreachable((self.clock)()) {
                    warn!(
                        retest_in_secs = RETEST_LADDER[0].as_secs(),
                        "Apple Maps: gspe11 unreachable {} times in a row while sat-cdn answers; using sat-cdn and re-testing gspe11",
                        UNREACHABLE_BEFORE_FALLBACK
                    );
                }
                Ok(body)
            }
            TileAnswer::Refused(e) if self.selection.is_pinned() => {
                Err(refused_after_refresh(e, row, col, zoom))
            }
            TileAnswer::Refused(_) => {
                // A fresh key refused: the host or the key? sat-cdn decides.
                let creds = self.tokens.get_credentials();
                match self
                    .sat_cdn
                    .fetch(&self.http_client, &creds, row, col, zoom)
                    .await
                {
                    TileAnswer::Tile(body) => {
                        if self.selection.fall_back((self.clock)()) {
                            warn!(
                                retest_in_secs = RETEST_LADDER[0].as_secs(),
                                "Apple Maps: gspe11 refuses the access key sat-cdn accepts; using sat-cdn and re-testing gspe11"
                            );
                        }
                        Ok(body)
                    }
                    TileAnswer::Refused(e) => Err(refused_after_refresh(e, row, col, zoom)),
                    TileAnswer::Failed(e) | TileAnswer::Unreachable(e) => Err(e),
                }
            }
        }
    }

    async fn tile_from_sat_cdn(
        &self,
        row: u32,
        col: u32,
        zoom: u8,
    ) -> Result<Vec<u8>, ProviderError> {
        match self
            .fetch_refreshing(AppleHost::SatCdn, row, col, zoom)
            .await?
        {
            TileAnswer::Tile(body) => Ok(body),
            TileAnswer::Refused(e) => Err(refused_after_refresh(e, row, col, zoom)),
            TileAnswer::Failed(e) | TileAnswer::Unreachable(e) => Err(e),
        }
    }

    /// The due re-test of gspe11; its tile comes from sat-cdn unless gspe11 answers.
    async fn retest(&self, row: u32, col: u32, zoom: u8) -> Result<Vec<u8>, ProviderError> {
        let creds = self.tokens.get_credentials();
        let pending = PendingRetest::arm(&self.selection, &self.clock);
        let answer = self
            .gspe11
            .fetch(&self.http_client, &creds, row, col, zoom)
            .await;
        pending.disarm();
        let now = (self.clock)();
        match retest_verdict(answer) {
            RetestVerdict::Succeeded(body) => {
                self.selection.retest_succeeded();
                info!("Apple Maps: gspe11 accepts the access key again; back on gspe11");
                Ok(body)
            }
            RetestVerdict::Refused(unreachable) => {
                let next = self.selection.retest_refused(now);
                match unreachable {
                    Some(e) => debug!(
                        error = %e,
                        next_retest_secs = next.as_secs(),
                        "Apple Maps: gspe11 re-test could not connect; staying on sat-cdn"
                    ),
                    None => debug!(
                        next_retest_secs = next.as_secs(),
                        "Apple Maps: gspe11 still refuses the access key; staying on sat-cdn"
                    ),
                }
                self.tile_from_sat_cdn(row, col, zoom).await
            }
            RetestVerdict::Inconclusive(e) => {
                let next = self.selection.retest_inconclusive(now);
                debug!(
                    error = %e,
                    next_retest_secs = next.as_secs(),
                    "Apple Maps: gspe11 re-test inconclusive"
                );
                self.tile_from_sat_cdn(row, col, zoom).await
            }
        }
    }
}

/// What a re-test of gspe11 concluded, with what the caller serves or
/// logs.
#[derive(Debug)]
enum RetestVerdict {
    /// A tile, served: back on gspe11.
    Succeeded(Vec<u8>),
    /// Refused (`None`), or not reachable (its error), no better than
    /// refusing: the next rung.
    Refused(Option<ProviderError>),
    /// Failed some other way: the same rung again.
    Inconclusive(ProviderError),
}

/// The verdict of a re-test answer.
fn retest_verdict(answer: TileAnswer) -> RetestVerdict {
    match answer {
        TileAnswer::Tile(body) => RetestVerdict::Succeeded(body),
        TileAnswer::Refused(_) => RetestVerdict::Refused(None),
        TileAnswer::Unreachable(e) => RetestVerdict::Refused(Some(e)),
        TileAnswer::Failed(e) => RetestVerdict::Inconclusive(e),
    }
}

/// A re-test out on gspe11. Dropped before its answer (the executor's
/// attempt timeout or a cancelled job drops the request), it counts as
/// inconclusive: the same rung again. Otherwise the claimed re-test is never
/// rescheduled and the shell stays on sat-cdn for the session.
struct PendingRetest<'a> {
    selection: Option<&'a Selection>,
    clock: &'a NowFn,
}

impl<'a> PendingRetest<'a> {
    fn arm(selection: &'a Selection, clock: &'a NowFn) -> Self {
        Self {
            selection: Some(selection),
            clock,
        }
    }

    /// The answer arrived; the caller records its verdict.
    fn disarm(mut self) {
        self.selection = None;
    }
}

impl Drop for PendingRetest<'_> {
    fn drop(&mut self) {
        if let Some(selection) = self.selection {
            let next = selection.retest_inconclusive((self.clock)());
            debug!(
                next_retest_secs = next.as_secs(),
                "Apple Maps: gspe11 re-test dropped before an answer"
            );
        }
    }
}

/// A refusal after a refreshed key, logged once per tile as before #506.
fn refused_after_refresh(e: ProviderError, row: u32, col: u32, zoom: u8) -> ProviderError {
    if row.is_multiple_of(16) && col.is_multiple_of(16) {
        warn!(row, col, zoom, error = %e, "Apple Maps request failed after token refresh");
    }
    e
}

/// What the refresher does next, by when the key is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshStep {
    /// The key has no lifetime: nothing to refresh ahead.
    Stop,
    /// Look again after this long.
    Wait(Duration),
    /// Refresh now.
    RefreshNow,
}

impl RefreshStep {
    /// After a refresh that failed.
    const AFTER_FAILURE: Duration = REFRESH_RETRY;
}

/// The refresher's next step for a key that is due `ahead`.
fn refresh_step(ahead: Ahead) -> RefreshStep {
    match ahead {
        Ahead::Never => RefreshStep::Stop,
        Ahead::Expired => RefreshStep::Wait(REFRESH_RETRY),
        Ahead::RefreshIn(wait) if !wait.is_zero() => RefreshStep::Wait(wait),
        Ahead::RefreshIn(_) => RefreshStep::RefreshNow,
    }
}

/// Refreshes the key at four fifths of its lifetime, so the requests in
/// flight never meet an expired key together. A failed refresh is tried
/// again every 30 s until the key expires; after that the next refusal
/// refreshes it. Ends when the provider is dropped.
async fn refresh_ahead<C: AsyncHttpClient + HostProtocols + 'static>(shared: Weak<Shared<C>>) {
    loop {
        let (ahead, generation) = {
            let Some(s) = shared.upgrade() else { return };
            (s.tokens.ahead((s.clock)()), s.tokens.get_generation())
        };
        match refresh_step(ahead) {
            RefreshStep::Stop => {
                debug!("Apple Maps access key has no lifetime: refreshed only when refused");
                return;
            }
            RefreshStep::Wait(wait) => tokio::time::sleep(wait).await,
            RefreshStep::RefreshNow => {
                let refreshed = match shared.upgrade() {
                    Some(s) => s
                        .refresh_credentials_if_needed(generation, true)
                        .await
                        .is_ok(),
                    None => return,
                };
                if !refreshed {
                    tokio::time::sleep(RefreshStep::AFTER_FAILURE).await;
                }
            }
        }
    }
}

/// The protocol of the host the shell is using (#506).
struct ActiveHostProtocol<C> {
    shared: Weak<Shared<C>>,
}

impl<C: AsyncHttpClient + HostProtocols + 'static> ProtocolSource for ActiveHostProtocol<C> {
    fn current(&self) -> Option<Protocol> {
        let shared = self.shared.upgrade()?;
        let client = shared.client(shared.selection.active());
        shared.http_client.protocol(client.base_url())
    }
}

impl<C: AsyncHttpClient + HostProtocols + 'static> AsyncProvider for AsyncAppleMapsProvider<C> {
    async fn download_chunk(&self, row: u32, col: u32, zoom: u8) -> Result<Vec<u8>, ProviderError> {
        if !self.supports_zoom(zoom) {
            return Err(ProviderError::UnsupportedZoom(zoom));
        }
        let shared = &self.shared;
        match shared.selection.route((shared.clock)()) {
            Route::Gspe11 => shared.tile_from_gspe11(row, col, zoom).await,
            Route::SatCdn => shared.tile_from_sat_cdn(row, col, zoom).await,
            Route::Retest => shared.retest(row, col, zoom).await,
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
    fn the_refresher_waits_refreshes_or_stops_by_the_keys_lifetime() {
        assert_eq!(refresh_step(Ahead::Never), RefreshStep::Stop);
        assert_eq!(
            refresh_step(Ahead::Expired),
            RefreshStep::Wait(REFRESH_RETRY)
        );
        assert_eq!(
            refresh_step(Ahead::RefreshIn(Duration::from_secs(5))),
            RefreshStep::Wait(Duration::from_secs(5))
        );
        assert_eq!(
            refresh_step(Ahead::RefreshIn(Duration::ZERO)),
            RefreshStep::RefreshNow
        );
        assert_eq!(RefreshStep::AFTER_FAILURE, REFRESH_RETRY);
    }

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

    // #506: the async shell against a fake that answers each host apart.

    use crate::provider::{HostProtocols, Protocol};
    use std::sync::Mutex;
    use std::time::Duration;

    const FAKE_SAT_CDN: &str = "https://sat-cdn.example/tile";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Answer {
        Accept,
        Refuse,
        /// Refuses the first key (`key1`) only, as an expired key.
        RefuseFirstKey,
        Missing,
        /// The request never resolves (a stalled connection).
        Stall,
        /// A transport failure after connecting: no response at all.
        Reset,
        /// The host cannot be reached: DNS or a refused connection.
        Unreachable,
    }

    struct FakeState {
        gspe11: Mutex<Answer>,
        sat_cdn: Mutex<Answer>,
        gspe11_calls: AtomicUsize,
        sat_cdn_calls: AtomicUsize,
        bootstraps: AtomicUsize,
        expires_in: Option<u64>,
    }

    /// DuckDuckGo, the bootstrap (key `key{n}` for the n-th) and both hosts.
    #[derive(Clone)]
    struct FakeApple(Arc<FakeState>);

    impl FakeApple {
        fn new(gspe11: Answer, sat_cdn: Answer, expires_in: Option<u64>) -> Self {
            Self(Arc::new(FakeState {
                gspe11: Mutex::new(gspe11),
                sat_cdn: Mutex::new(sat_cdn),
                gspe11_calls: AtomicUsize::new(0),
                sat_cdn_calls: AtomicUsize::new(0),
                bootstraps: AtomicUsize::new(0),
                expires_in,
            }))
        }
        fn set_gspe11(&self, answer: Answer) {
            *self.0.gspe11.lock().unwrap() = answer;
        }
        /// (gspe11, sat-cdn) tile requests so far.
        fn calls(&self) -> (usize, usize) {
            (
                self.0.gspe11_calls.load(Ordering::SeqCst),
                self.0.sat_cdn_calls.load(Ordering::SeqCst),
            )
        }
        fn bootstraps(&self) -> usize {
            self.0.bootstraps.load(Ordering::SeqCst)
        }
    }

    impl AsyncHttpClient for FakeApple {
        async fn get(&self, url: &str) -> Result<Vec<u8>, ProviderError> {
            assert_eq!(url, credentials::DUCKDUCKGO_TOKEN_URL);
            Ok(format!("eyJ{}", "a".repeat(60)).into_bytes())
        }
        async fn get_with_headers(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
        ) -> Result<Vec<u8>, ProviderError> {
            let (answer, calls) = if url.starts_with(tile_client::GSPE11_TILE_URL) {
                (*self.0.gspe11.lock().unwrap(), &self.0.gspe11_calls)
            } else if url.starts_with(FAKE_SAT_CDN) {
                (*self.0.sat_cdn.lock().unwrap(), &self.0.sat_cdn_calls)
            } else {
                panic!("unexpected URL {url}")
            };
            calls.fetch_add(1, Ordering::SeqCst);
            let key = url.split("accessKey=").nth(1).unwrap_or("");
            let status = match answer {
                Answer::Stall => return std::future::pending().await,
                Answer::Reset => {
                    return Err(ProviderError::HttpError("connection reset".to_string()))
                }
                Answer::Unreachable => {
                    return Err(ProviderError::Connect(format!("connect refused: {url}")))
                }
                Answer::Accept => 200,
                Answer::Refuse => 403,
                Answer::RefuseFirstKey if key == "key1" => 403,
                Answer::RefuseFirstKey => 200,
                Answer::Missing => 404,
            };
            match status {
                200 => Ok(b"jpeg".to_vec()),
                status => Err(ProviderError::HttpStatus {
                    status,
                    url: url.to_string(),
                }),
            }
        }
        async fn get_with_bearer(
            &self,
            _url: &str,
            _token: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            let n = self.0.bootstraps.fetch_add(1, Ordering::SeqCst) + 1;
            let expiry = match self.0.expires_in {
                Some(secs) => format!(",\"expiresInSeconds\":{secs}"),
                None => String::new(),
            };
            Ok(format!(
                "{{\"tileSources\":[{{\"tileSource\":\"satellite\",\"domains\":[\"sat-cdn.example\"],\"path\":\"/tile?style=7&v=10491&accessKey=key{n}\"}}]{expiry}}}"
            )
            .into_bytes())
        }
        async fn post_json(&self, _url: &str, _body: &str) -> Result<Vec<u8>, ProviderError> {
            unreachable!("the Apple provider never POSTs")
        }
    }

    impl HostProtocols for FakeApple {
        /// A host is known once asked: gspe11 HTTP/2, sat-cdn HTTP/1.1.
        fn protocol(&self, url: &str) -> Option<Protocol> {
            let (gspe11, sat_cdn) = self.calls();
            if url.starts_with(tile_client::GSPE11_TILE_URL) && gspe11 > 0 {
                Some(Protocol::Http2)
            } else if url.starts_with(FAKE_SAT_CDN) && sat_cdn > 0 {
                Some(Protocol::Http1)
            } else {
                None
            }
        }
    }

    /// The shell's time, set by the test: a base instant and what has been
    /// advanced since.
    #[derive(Clone)]
    struct TestClock {
        base: tokio::time::Instant,
        advanced: Arc<Mutex<Duration>>,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                base: tokio::time::Instant::now(),
                advanced: Arc::new(Mutex::new(Duration::ZERO)),
            }
        }
        fn advance(&self, by: Duration) {
            *self.advanced.lock().unwrap() += by;
        }
        fn reader(&self) -> NowFn {
            let clock = self.clone();
            Arc::new(move || clock.base + *clock.advanced.lock().unwrap())
        }
    }

    /// The shell on `selection`, built without a refresher.
    async fn shell_on(
        fake: &FakeApple,
        selection: Selection,
        clock: &TestClock,
    ) -> AsyncAppleMapsProvider<FakeApple> {
        let credentials = fetch_credentials_async(fake).await.unwrap();
        AsyncAppleMapsProvider::from_parts(fake.clone(), credentials, selection, clock.reader())
    }

    async fn shell_at(fake: &FakeApple, clock: &TestClock) -> AsyncAppleMapsProvider<FakeApple> {
        shell_on(fake, Selection::new(), clock).await
    }

    async fn shell(fake: &FakeApple) -> AsyncAppleMapsProvider<FakeApple> {
        shell_at(fake, &TestClock::new()).await
    }

    async fn pinned(fake: &FakeApple, host: AppleHost) -> AsyncAppleMapsProvider<FakeApple> {
        shell_on(fake, Selection::pinned(host), &TestClock::new()).await
    }

    #[tokio::test]
    async fn tiles_come_from_gspe11_first() {
        let fake = FakeApple::new(Answer::Accept, Answer::Accept, None);
        let provider = shell(&fake).await;
        assert_eq!(
            provider.protocol_reader().current(),
            None,
            "before any tile"
        );
        assert_eq!(provider.download_chunk(1, 2, 16).await.unwrap(), b"jpeg");
        assert_eq!(fake.calls(), (1, 0));
        assert_eq!(provider.protocol_reader().current(), Some(Protocol::Http2));
    }

    #[tokio::test]
    async fn an_expired_key_is_refreshed_and_stays_on_gspe11() {
        let fake = FakeApple::new(Answer::RefuseFirstKey, Answer::Accept, None);
        let provider = shell(&fake).await;
        assert!(provider.download_chunk(1, 2, 16).await.is_ok());
        assert_eq!(fake.bootstraps(), 2, "refreshed once");
        assert_eq!(
            fake.calls(),
            (2, 0),
            "retried on gspe11, sat-cdn never asked"
        );
        provider.download_chunk(1, 3, 16).await.unwrap();
        assert_eq!(fake.calls(), (3, 0));
    }

    #[tokio::test]
    async fn a_host_refusal_falls_back_to_sat_cdn_and_keeps_the_tile() {
        let fake = FakeApple::new(Answer::Refuse, Answer::Accept, None);
        let provider = shell(&fake).await;
        assert_eq!(provider.download_chunk(1, 2, 16).await.unwrap(), b"jpeg");
        assert_eq!(
            fake.calls(),
            (2, 1),
            "gspe11 twice (fresh key), then sat-cdn"
        );
        assert_eq!(provider.protocol_reader().current(), Some(Protocol::Http1));
        provider.download_chunk(1, 3, 16).await.unwrap();
        assert_eq!(fake.calls(), (2, 2), "straight to sat-cdn");
    }

    #[tokio::test]
    async fn both_hosts_refusing_is_an_error_and_no_switch() {
        let fake = FakeApple::new(Answer::Refuse, Answer::Refuse, None);
        let provider = shell(&fake).await;
        let result = provider.download_chunk(1, 2, 16).await;
        assert!(
            matches!(result, Err(ProviderError::HttpStatus { status: 403, .. })),
            "{result:?}"
        );
        assert_eq!(fake.calls(), (2, 1));
        let _ = provider.download_chunk(1, 3, 16).await;
        assert_eq!(
            fake.calls(),
            (4, 2),
            "still on gspe11: refused, refreshed, refused again, then sat-cdn"
        );
        assert_eq!(
            fake.bootstraps(),
            3,
            "each request refreshes its own key once"
        );
    }

    #[tokio::test]
    async fn a_missing_tile_is_returned_without_refresh_or_fallback() {
        let fake = FakeApple::new(Answer::Missing, Answer::Accept, None);
        let provider = shell(&fake).await;
        let result = provider.download_chunk(1, 2, 16).await;
        assert!(
            matches!(result, Err(ProviderError::HttpStatus { status: 404, .. })),
            "{result:?}"
        );
        assert_eq!(fake.bootstraps(), 1);
        assert_eq!(fake.calls(), (1, 0));
    }

    #[tokio::test]
    async fn a_retest_that_gets_a_tile_moves_back_to_gspe11() {
        let fake = FakeApple::new(Answer::Refuse, Answer::Accept, None);
        let clock = TestClock::new();
        let provider = shell_at(&fake, &clock).await;
        provider.download_chunk(1, 2, 16).await.unwrap();
        fake.set_gspe11(Answer::Accept);
        provider.download_chunk(1, 3, 16).await.unwrap();
        assert_eq!(fake.calls(), (2, 2), "no re-test before a minute");
        clock.advance(Duration::from_secs(61));
        provider.download_chunk(1, 4, 16).await.unwrap();
        assert_eq!(fake.calls(), (3, 2), "the re-test went to gspe11");
        assert_eq!(provider.protocol_reader().current(), Some(Protocol::Http2));
        provider.download_chunk(1, 5, 16).await.unwrap();
        assert_eq!(fake.calls(), (4, 2), "back on gspe11");
    }

    #[tokio::test]
    async fn a_refused_retest_serves_the_tile_from_sat_cdn_and_waits_longer() {
        let fake = FakeApple::new(Answer::Refuse, Answer::Accept, None);
        let clock = TestClock::new();
        let provider = shell_at(&fake, &clock).await;
        provider.download_chunk(1, 2, 16).await.unwrap();
        assert_eq!(fake.calls(), (2, 1));
        clock.advance(Duration::from_secs(61));
        assert_eq!(provider.download_chunk(1, 3, 16).await.unwrap(), b"jpeg");
        assert_eq!(fake.calls(), (3, 2), "re-test refused, tile from sat-cdn");
        clock.advance(Duration::from_secs(61));
        provider.download_chunk(1, 4, 16).await.unwrap();
        assert_eq!(fake.calls(), (3, 3), "next re-test is 2 minutes out");
        clock.advance(Duration::from_secs(60));
        provider.download_chunk(1, 5, 16).await.unwrap();
        assert_eq!(fake.calls(), (4, 4), "re-tested at 2 minutes");
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn the_key_is_refreshed_ahead_of_expiry() {
        let fake = FakeApple::new(Answer::Accept, Answer::Accept, Some(1800));
        let _provider = AsyncAppleMapsProvider::new(fake.clone()).await.unwrap();
        assert_eq!(fake.bootstraps(), 1);
        tokio::time::sleep(Duration::from_secs(23 * 60)).await;
        assert_eq!(fake.bootstraps(), 1, "not before 24 minutes");
        tokio::time::sleep(Duration::from_secs(2 * 60)).await;
        assert_eq!(fake.bootstraps(), 2, "refreshed at 24 minutes");
        tokio::time::sleep(Duration::from_secs(24 * 60)).await;
        assert_eq!(fake.bootstraps(), 3, "and 24 minutes after that");
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn without_a_lifetime_the_key_is_refreshed_only_when_refused() {
        let fake = FakeApple::new(Answer::Accept, Answer::Accept, None);
        let _provider = AsyncAppleMapsProvider::new(fake.clone()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2 * 60 * 60)).await;
        assert_eq!(fake.bootstraps(), 1);
    }

    #[tokio::test]
    async fn a_provider_pinned_to_a_host_never_asks_the_other() {
        let fake = FakeApple::new(Answer::Refuse, Answer::Accept, None);
        let sat_cdn = pinned(&fake, AppleHost::SatCdn).await;
        sat_cdn.download_chunk(1, 2, 16).await.unwrap();
        assert_eq!(fake.calls(), (0, 1));
        let gspe11 = pinned(&fake, AppleHost::Gspe11).await;
        assert!(gspe11.download_chunk(1, 2, 16).await.is_err());
        assert_eq!(
            fake.calls(),
            (2, 1),
            "refused twice on gspe11, sat-cdn not asked"
        );
    }

    #[tokio::test]
    async fn a_dropped_retest_is_rescheduled_on_the_same_rung() {
        let fake = FakeApple::new(Answer::Refuse, Answer::Accept, None);
        let clock = TestClock::new();
        let provider = shell_at(&fake, &clock).await;
        provider.download_chunk(1, 2, 16).await.unwrap();
        assert_eq!(fake.calls(), (2, 1), "fell back to sat-cdn");
        fake.set_gspe11(Answer::Stall);
        clock.advance(Duration::from_secs(61));
        let mut stalled = Box::pin(provider.download_chunk(1, 3, 16));
        assert!(
            futures::poll!(&mut stalled).is_pending(),
            "the re-test is out on a stalled gspe11"
        );
        drop(stalled);
        assert_eq!(fake.calls(), (3, 1), "the re-test went to gspe11");
        provider.download_chunk(1, 4, 16).await.unwrap();
        assert_eq!(fake.calls(), (3, 2), "no new re-test before the rung");
        fake.set_gspe11(Answer::Accept);
        clock.advance(Duration::from_secs(61));
        provider.download_chunk(1, 5, 16).await.unwrap();
        assert_eq!(
            fake.calls(),
            (4, 2),
            "re-tested again a minute after the drop"
        );
        assert_eq!(provider.protocol_reader().current(), Some(Protocol::Http2));
    }

    #[tokio::test]
    async fn a_refresh_starts_the_next_keys_lifetime_on_the_shells_clock() {
        let fake = FakeApple::new(Answer::Accept, Answer::Accept, Some(1800));
        let clock = TestClock::new();
        let provider = shell_at(&fake, &clock).await;
        let shared = &provider.shared;
        clock.advance(Duration::from_secs(24 * 60 * 60));
        let generation = shared.tokens.get_generation();
        shared
            .refresh_credentials_if_needed(generation, true)
            .await
            .unwrap();
        assert_eq!(shared.tokens.get_credentials().access_key, "key2");
        assert_eq!(
            shared.tokens.ahead((shared.clock)()),
            Ahead::RefreshIn(Duration::from_secs(1440)),
            "counted from the shell's clock at the refresh"
        );
    }

    #[test]
    fn a_dropped_pending_retest_waits_the_same_rung_from_the_drop() {
        let clock = TestClock::new();
        let read = clock.reader();
        let selection = Selection::new();
        let t0 = read();
        assert!(selection.fall_back(t0));
        clock.advance(Duration::from_secs(60));
        assert_eq!(selection.route(read()), Route::Retest);
        drop(PendingRetest::arm(&selection, &read));
        let dropped_at = read();
        clock.advance(Duration::from_secs(59));
        assert_eq!(selection.route(read()), Route::SatCdn);
        clock.advance(Duration::from_secs(1));
        assert_eq!(
            selection.route(read()),
            Route::Retest,
            "a minute after {dropped_at:?}"
        );
    }

    #[test]
    fn an_answered_pending_retest_does_not_reschedule() {
        let clock = TestClock::new();
        let read = clock.reader();
        let selection = Selection::new();
        assert!(selection.fall_back(read()));
        clock.advance(Duration::from_secs(60));
        assert_eq!(selection.route(read()), Route::Retest);
        PendingRetest::arm(&selection, &read).disarm();
        clock.advance(Duration::from_secs(3600));
        assert_eq!(
            selection.route(read()),
            Route::SatCdn,
            "the caller records the verdict, not the guard"
        );
    }

    #[test]
    fn a_retest_answer_is_a_success_a_refusal_or_inconclusive() {
        let connect = || ProviderError::Connect("refused".to_string());
        let status = |status| ProviderError::HttpStatus {
            status,
            url: "https://h/tile".to_string(),
        };
        assert!(matches!(
            retest_verdict(TileAnswer::Tile(b"jpeg".to_vec())),
            RetestVerdict::Succeeded(body) if body == b"jpeg"
        ));
        assert!(matches!(
            retest_verdict(TileAnswer::Refused(status(403))),
            RetestVerdict::Refused(None)
        ));
        assert!(
            matches!(
                retest_verdict(TileAnswer::Unreachable(connect())),
                RetestVerdict::Refused(Some(ProviderError::Connect(_)))
            ),
            "a host that cannot be reached is no better than one that refuses"
        );
        assert!(matches!(
            retest_verdict(TileAnswer::Failed(ProviderError::HttpError(
                "connection reset".to_string()
            ))),
            RetestVerdict::Inconclusive(ProviderError::HttpError(_))
        ));
    }

    #[test]
    fn the_real_clock_reads_the_time() {
        let clock = real_clock();
        let before = tokio::time::Instant::now();
        let read = clock();
        let after = tokio::time::Instant::now();
        assert!(
            before <= read && read <= after,
            "read when asked, not when the clock was made"
        );
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn start_builds_with_the_real_clock() {
        // `new` is `start`: it spawns the refresher, so this one is a system
        // test; it shows production is wired to the real clock.
        let fake = FakeApple::new(Answer::Accept, Answer::Accept, None);
        let before = tokio::time::Instant::now();
        let provider = AsyncAppleMapsProvider::new(fake).await.unwrap();
        let read = (provider.shared.clock)();
        let after = tokio::time::Instant::now();
        assert!(
            before <= read && read <= after,
            "a test clock would not follow the real time"
        );
    }

    #[tokio::test]
    async fn a_retest_that_fails_in_transport_keeps_its_rung() {
        let fake = FakeApple::new(Answer::Refuse, Answer::Accept, None);
        let clock = TestClock::new();
        let provider = shell_at(&fake, &clock).await;
        provider.download_chunk(1, 2, 16).await.unwrap();
        let bootstraps = fake.bootstraps();
        fake.set_gspe11(Answer::Reset);
        clock.advance(Duration::from_secs(61));
        assert_eq!(provider.download_chunk(1, 3, 16).await.unwrap(), b"jpeg");
        assert_eq!(fake.calls(), (3, 2), "re-test failed, tile from sat-cdn");
        assert_eq!(
            fake.bootstraps(),
            bootstraps,
            "a transport failure refreshes nothing"
        );
        provider.download_chunk(1, 4, 16).await.unwrap();
        assert_eq!(fake.calls(), (3, 3), "no new re-test before the rung");
        clock.advance(Duration::from_secs(61));
        provider.download_chunk(1, 5, 16).await.unwrap();
        assert_eq!(
            fake.calls(),
            (4, 4),
            "re-tested again after 1 minute, not 2"
        );
    }

    // gspe11 unreachable (a DNS blocklist, a firewall): sat-cdn serves.

    #[tokio::test]
    async fn an_unreachable_gspe11_serves_the_tile_from_sat_cdn() {
        let fake = FakeApple::new(Answer::Unreachable, Answer::Accept, None);
        let provider = shell(&fake).await;
        assert_eq!(provider.download_chunk(1, 2, 16).await.unwrap(), b"jpeg");
        assert_eq!(fake.calls(), (1, 1), "gspe11 once, then sat-cdn");
        assert_eq!(fake.bootstraps(), 1, "a connect failure refreshes nothing");
        provider.download_chunk(1, 3, 16).await.unwrap();
        assert_eq!(fake.calls(), (2, 2), "no switch: gspe11 asked again");
    }

    #[tokio::test]
    async fn three_unreachable_in_a_row_switch_to_sat_cdn() {
        let fake = FakeApple::new(Answer::Unreachable, Answer::Accept, None);
        let provider = shell(&fake).await;
        for col in 0..2 {
            provider.download_chunk(1, col, 16).await.unwrap();
        }
        assert_eq!(provider.protocol_reader().current(), Some(Protocol::Http2));
        provider.download_chunk(1, 2, 16).await.unwrap();
        assert_eq!(fake.calls(), (3, 3));
        assert_eq!(provider.protocol_reader().current(), Some(Protocol::Http1));
        provider.download_chunk(1, 3, 16).await.unwrap();
        assert_eq!(fake.calls(), (3, 4), "straight to sat-cdn");
    }

    #[tokio::test]
    async fn a_gspe11_answer_between_resets_the_unreachable_streak() {
        let fake = FakeApple::new(Answer::Unreachable, Answer::Accept, None);
        let provider = shell(&fake).await;
        provider.download_chunk(1, 1, 16).await.unwrap();
        provider.download_chunk(1, 2, 16).await.unwrap();
        fake.set_gspe11(Answer::Accept);
        provider.download_chunk(1, 3, 16).await.unwrap();
        fake.set_gspe11(Answer::Unreachable);
        provider.download_chunk(1, 4, 16).await.unwrap();
        provider.download_chunk(1, 5, 16).await.unwrap();
        assert_eq!(fake.calls(), (5, 4));
        assert_eq!(
            provider.protocol_reader().current(),
            Some(Protocol::Http2),
            "still on gspe11"
        );
    }

    #[tokio::test]
    async fn both_hosts_unreachable_is_the_gspe11_error_and_no_switch() {
        let fake = FakeApple::new(Answer::Unreachable, Answer::Unreachable, None);
        let provider = shell(&fake).await;
        for col in 0..3 {
            let result = provider.download_chunk(1, col, 16).await;
            match result {
                Err(ProviderError::Connect(msg)) => {
                    assert!(msg.contains("gspe11"), "the gspe11 error: {msg}")
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(fake.calls(), (3, 3));
        let _ = provider.download_chunk(1, 3, 16).await;
        assert_eq!(fake.calls(), (4, 4), "still asks gspe11 first");
    }

    #[tokio::test]
    async fn a_pinned_gspe11_unreachable_never_asks_sat_cdn() {
        let fake = FakeApple::new(Answer::Unreachable, Answer::Accept, None);
        let provider = pinned(&fake, AppleHost::Gspe11).await;
        for col in 0..4 {
            let result = provider.download_chunk(1, col, 16).await;
            assert!(
                matches!(result, Err(ProviderError::Connect(_))),
                "{result:?}"
            );
        }
        assert_eq!(fake.calls(), (4, 0));
    }

    #[tokio::test]
    async fn an_unreachable_retest_counts_as_a_refusal() {
        let fake = FakeApple::new(Answer::Refuse, Answer::Accept, None);
        let clock = TestClock::new();
        let provider = shell_at(&fake, &clock).await;
        provider.download_chunk(1, 2, 16).await.unwrap();
        assert_eq!(fake.calls(), (2, 1), "fell back to sat-cdn");
        fake.set_gspe11(Answer::Unreachable);
        clock.advance(Duration::from_secs(61));
        assert_eq!(provider.download_chunk(1, 3, 16).await.unwrap(), b"jpeg");
        assert_eq!(
            fake.calls(),
            (3, 2),
            "re-test unreachable, tile from sat-cdn"
        );
        clock.advance(Duration::from_secs(61));
        provider.download_chunk(1, 4, 16).await.unwrap();
        assert_eq!(fake.calls(), (3, 3), "next re-test is 2 minutes out");
        clock.advance(Duration::from_secs(60));
        provider.download_chunk(1, 5, 16).await.unwrap();
        assert_eq!(fake.calls(), (4, 4), "re-tested at 2 minutes");
    }
}
