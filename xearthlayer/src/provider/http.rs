//! HTTP client abstraction for testability

use super::connect_limit::ConnectLimitLayer;
use super::redact::{redact_error, redact_url};
use super::types::ProviderError;
use std::future::Future;
use std::time::Duration;
use tracing::{debug, trace, warn};

// =============================================================================
// HTTP Client Configuration Constants
// =============================================================================

/// Default HTTP request timeout in seconds.
pub const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 30;

/// Maximum idle connections to keep per host in the connection pool.
///
/// Higher values improve throughput by reusing connections, but consume
/// more memory and file descriptors. Matched to the HTTP semaphore
/// capacity (1024) for optimal connection reuse — idle connections
/// are recycled rather than churned on each request batch.
pub const DEFAULT_POOL_MAX_IDLE_PER_HOST: usize = 1024;

/// How long to keep idle connections alive in seconds.
pub const DEFAULT_POOL_IDLE_TIMEOUT_SECS: u64 = 90;

/// TCP keepalive interval in seconds.
pub const DEFAULT_TCP_KEEPALIVE_SECS: u64 = 30;

/// Imagery connections being opened at once, TCP and TLS, at `max` (#353).
///
/// Scaled by `network.connections` like every other connection limit. It also
/// bounds the connects hyper's pool finishes in the background, which no HTTP
/// permit covers (see `connect_limit`).
pub const DEFAULT_MAX_CONNECTING: usize = 1024;

/// Longest an imagery connection may take to open, in seconds, the wait for
/// a connect permit included (#353). A healthy connect takes well under a
/// second; a router that is dropping new connections should not be sent more.
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 5;

/// How long an HTTP/2 imagery connection may go without receiving anything,
/// while it carries requests, before it is sent a PING, in seconds.
///
/// The executor drops a chunk attempt after its own request timeout
/// (`executor.request_timeout_secs`, 10 s), before reqwest's, so a request on
/// a connection that has gone silent ends unreported and the slot's
/// retirement rule never sees it: the connection would be kept until the
/// kernel gave up on it (about 15 minutes), taking the next requests with
/// it. A PING that goes unanswered makes hyper close the connection; its
/// requests then fail and are reported, and the slot reconnects. Pings go
/// out only while requests are in flight (never `while_idle`), so an idle
/// connection costs the server nothing.
pub const DEFAULT_HTTP2_KEEPALIVE_INTERVAL_SECS: u64 = 10;

/// How long an HTTP/2 imagery connection's PING may go unanswered before
/// hyper closes the connection, in seconds. See
/// [`DEFAULT_HTTP2_KEEPALIVE_INTERVAL_SECS`].
pub const DEFAULT_HTTP2_KEEPALIVE_TIMEOUT_SECS: u64 = 10;

// A connect must give up before the chunk download waiting on it does, or the
// download is cancelled first and its retry opens yet another connect.
const _: () = assert!(DEFAULT_CONNECT_TIMEOUT_SECS < crate::config::DEFAULT_REQUEST_TIMEOUT_SECS);

/// The error for a non-success response, `None` for a success.
///
/// One statement of the mapping every HTTP client here applies: the status
/// as a number (a 404 is a permanent "no imagery here", a 5xx is retried,
/// see `executor/adapters/provider.rs`) and the URL as requested, credentials
/// included; `ProviderError`'s `Display` and `Debug` redact it.
pub(crate) fn status_error(status: reqwest::StatusCode, url: &str) -> Option<ProviderError> {
    if status.is_success() {
        None
    } else {
        Some(ProviderError::HttpStatus {
            status: status.as_u16(),
            url: url.to_string(),
        })
    }
}

/// A request's reqwest error as a `ProviderError`, the same for every
/// provider client: a connect failure is `Connect`, anything else
/// `HttpError`. `context` says what failed ("Request failed",
/// "POST request failed", "Failed to read response"). The error's URL is
/// redacted first ([`redact_error`]): its text names the URL.
pub(crate) fn request_error(context: &str, e: reqwest::Error) -> ProviderError {
    let e = redact_error(e);
    classify(context, &e, e.is_connect())
}

/// A failure to reach the host (`is_connect`) is `Connect`, anything else
/// `HttpError`, each with `context` and the error's text.
pub(crate) fn classify(
    context: &str,
    error: impl std::fmt::Display,
    is_connect: bool,
) -> ProviderError {
    if is_connect {
        ProviderError::Connect(format!("{context}: {error}"))
    } else {
        ProviderError::HttpError(format!("{context}: {error}"))
    }
}

/// Trait for synchronous HTTP client operations.
///
/// This abstraction allows for dependency injection and easier testing
/// by enabling mock HTTP clients in tests.
///
/// **Note**: This is the legacy synchronous trait. For new code, prefer
/// [`AsyncHttpClient`] which uses non-blocking I/O.
pub trait HttpClient: Send + Sync {
    /// Performs an HTTP GET request.
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to request
    ///
    /// # Returns
    ///
    /// The response body as bytes or an error.
    fn get(&self, url: &str) -> Result<Vec<u8>, ProviderError>;

    /// Performs an HTTP GET request with Bearer token authentication.
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to request
    /// * `bearer_token` - The bearer token for Authorization header
    ///
    /// # Returns
    ///
    /// The response body as bytes or an error.
    fn get_with_bearer(&self, url: &str, bearer_token: &str) -> Result<Vec<u8>, ProviderError>;

    /// Performs an HTTP POST request with JSON body.
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to request
    /// * `json_body` - JSON body as a string
    ///
    /// # Returns
    ///
    /// The response body as bytes or an error.
    fn post_json(&self, url: &str, json_body: &str) -> Result<Vec<u8>, ProviderError>;
}

/// Trait for asynchronous HTTP client operations.
///
/// This is the preferred HTTP client trait for new code. It uses non-blocking
/// I/O via async/await, avoiding thread pool exhaustion under high load.
pub trait AsyncHttpClient: Send + Sync {
    /// Performs an async HTTP GET request.
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to request
    ///
    /// # Returns
    ///
    /// The response body as bytes or an error.
    fn get(&self, url: &str) -> impl Future<Output = Result<Vec<u8>, ProviderError>> + Send;

    /// Performs an async HTTP GET request with custom headers.
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to request
    /// * `headers` - Slice of (header_name, header_value) tuples
    ///
    /// # Returns
    ///
    /// The response body as bytes or an error.
    fn get_with_headers(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> impl Future<Output = Result<Vec<u8>, ProviderError>> + Send;

    /// Performs an async HTTP GET request with Bearer token authentication.
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to request
    /// * `bearer_token` - The bearer token for Authorization header
    ///
    /// # Returns
    ///
    /// The response body as bytes or an error.
    fn get_with_bearer(
        &self,
        url: &str,
        bearer_token: &str,
    ) -> impl Future<Output = Result<Vec<u8>, ProviderError>> + Send;

    /// Performs an async HTTP POST request with JSON body.
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to request
    /// * `json_body` - JSON body as a string
    ///
    /// # Returns
    ///
    /// The response body as bytes or an error.
    fn post_json(
        &self,
        url: &str,
        json_body: &str,
    ) -> impl Future<Output = Result<Vec<u8>, ProviderError>> + Send;
}

/// The settings every imagery reqwest client shares, HTTP/1.1 or HTTP/2:
/// timeouts, the user agent, #353's connect limit (one `ConnectLimitLayer`
/// passed to every client shares its permits), TCP keepalive, HTTP/2 PING
/// keepalive, which closes a connection gone silent, and adaptive HTTP/2
/// flow control, which grows the window to the link's bandwidth times its
/// delay so one connection is not capped on a long path, and gzip, which
/// Apple's gspe11 sends its JPEGs in whatever the request offered (#506).
pub(crate) fn imagery_builder(
    timeout_secs: u64,
    connect_limit: ConnectLimitLayer,
) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .user_agent(DEFAULT_USER_AGENT)
        // Bound sockets, not only requests (#353): every connect, the ones
        // the pool finishes in the background included, holds a permit,
        // and gives up after the connect timeout, its wait included.
        .connector_layer(connect_limit)
        .connect_timeout(IMAGERY.connect_timeout)
        .pool_idle_timeout(IMAGERY.pool_idle_timeout)
        .tcp_keepalive(IMAGERY.tcp_keepalive)
        .tcp_nodelay(IMAGERY.tcp_nodelay)
        // A connection gone silent is closed, so its requests are reported
        // and its slot reconnects (see the constants). Not while idle.
        .http2_keep_alive_interval(IMAGERY.http2_keepalive_interval)
        .http2_keep_alive_timeout(IMAGERY.http2_keepalive_timeout)
        .http2_keep_alive_while_idle(IMAGERY.http2_keepalive_while_idle)
        .http2_adaptive_window(IMAGERY.http2_adaptive_window)
        // Decode `Content-Encoding: gzip`; chunk checks then see the image.
        .gzip(IMAGERY.gzip)
}

/// What every imagery client is built with besides its timeout, user agent
/// and connect limit ([`imagery_builder`]): the one statement of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImagerySettings {
    pub connect_timeout: Duration,
    pub pool_idle_timeout: Duration,
    pub tcp_keepalive: Duration,
    pub tcp_nodelay: bool,
    pub http2_keepalive_interval: Duration,
    pub http2_keepalive_timeout: Duration,
    /// Never: pings go out only while requests are in flight.
    pub http2_keepalive_while_idle: bool,
    pub http2_adaptive_window: bool,
    pub gzip: bool,
}

/// The imagery clients' settings.
pub(crate) const IMAGERY: ImagerySettings = ImagerySettings {
    connect_timeout: Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
    pool_idle_timeout: Duration::from_secs(DEFAULT_POOL_IDLE_TIMEOUT_SECS),
    tcp_keepalive: Duration::from_secs(DEFAULT_TCP_KEEPALIVE_SECS),
    tcp_nodelay: true,
    http2_keepalive_interval: Duration::from_secs(DEFAULT_HTTP2_KEEPALIVE_INTERVAL_SECS),
    http2_keepalive_timeout: Duration::from_secs(DEFAULT_HTTP2_KEEPALIVE_TIMEOUT_SECS),
    http2_keepalive_while_idle: false,
    http2_adaptive_window: true,
    gzip: true,
};

/// Real HTTP client implementation using reqwest.
#[derive(Clone)]
pub struct ReqwestClient {
    client: reqwest::blocking::Client,
}

/// Default User-Agent string for HTTP requests.
/// Required by some tile servers (e.g., Google) that reject requests without a User-Agent.
const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:128.0) Gecko/20100101 Firefox/128.0";

impl ReqwestClient {
    /// Creates a new ReqwestClient with default configuration.
    pub fn new() -> Result<Self, ProviderError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(DEFAULT_HTTP_TIMEOUT_SECS))
            .user_agent(DEFAULT_USER_AGENT)
            .build()
            .map_err(|e| {
                ProviderError::HttpError(format!("Failed to create HTTP client: {}", e))
            })?;

        Ok(Self { client })
    }

    /// Creates a new ReqwestClient with custom timeout.
    pub fn with_timeout(timeout_secs: u64) -> Result<Self, ProviderError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .user_agent(DEFAULT_USER_AGENT)
            .build()
            .map_err(|e| {
                ProviderError::HttpError(format!("Failed to create HTTP client: {}", e))
            })?;

        Ok(Self { client })
    }
}

impl Default for ReqwestClient {
    fn default() -> Self {
        Self::new().expect("Failed to create default HTTP client")
    }
}

impl HttpClient for ReqwestClient {
    fn get(&self, url: &str) -> Result<Vec<u8>, ProviderError> {
        let response = self
            .client
            .get(url)
            .send()
            .map_err(|e| request_error("Request failed", e))?;

        // Check HTTP status
        if let Some(error) = status_error(response.status(), url) {
            return Err(error);
        }

        // Read response body
        response
            .bytes()
            .map(|b| b.to_vec())
            .map_err(|e| request_error("Failed to read response", e))
    }

    fn get_with_bearer(&self, url: &str, bearer_token: &str) -> Result<Vec<u8>, ProviderError> {
        let response = self
            .client
            .get(url)
            .header("Authorization", format!("Bearer {}", bearer_token))
            .send()
            .map_err(|e| request_error("Request failed", e))?;

        // Check HTTP status
        if let Some(error) = status_error(response.status(), url) {
            return Err(error);
        }

        // Read response body
        response
            .bytes()
            .map(|b| b.to_vec())
            .map_err(|e| request_error("Failed to read response", e))
    }

    fn post_json(&self, url: &str, json_body: &str) -> Result<Vec<u8>, ProviderError> {
        let response = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .body(json_body.to_string())
            .send()
            .map_err(|e| request_error("POST request failed", e))?;

        // Check HTTP status
        if let Some(error) = status_error(response.status(), &format!("POST {}", url)) {
            return Err(error);
        }

        // Read response body
        response
            .bytes()
            .map(|b| b.to_vec())
            .map_err(|e| request_error("Failed to read response", e))
    }
}

/// Async HTTP client implementation using reqwest.
///
/// This client uses non-blocking I/O and is the preferred choice for
/// high-throughput scenarios. Unlike the blocking `ReqwestClient`, this
/// does not consume threads from Tokio's blocking pool.
#[derive(Clone)]
pub struct AsyncReqwestClient {
    client: reqwest::Client,
}

impl AsyncReqwestClient {
    /// Creates a new AsyncReqwestClient with default configuration.
    ///
    /// Optimized for high-throughput satellite imagery download:
    /// - Large connection pool with high idle limits
    /// - TCP keepalive to maintain warm connections
    /// - TCP nodelay for reduced latency
    pub fn new() -> Result<Self, ProviderError> {
        Self::at_network_level(crate::config::NetworkLevel::Max)
    }

    /// Creates a client whose idle pool is `network.connections` of the
    /// default (#367): fewer connections kept open per imagery host.
    pub fn at_network_level(level: crate::config::NetworkLevel) -> Result<Self, ProviderError> {
        Self::build(
            DEFAULT_HTTP_TIMEOUT_SECS,
            pool_max_idle_per_host(level),
            max_connecting(level),
        )
    }

    /// Creates a new AsyncReqwestClient with custom timeout.
    pub fn with_timeout(timeout_secs: u64) -> Result<Self, ProviderError> {
        Self::build(
            timeout_secs,
            DEFAULT_POOL_MAX_IDLE_PER_HOST,
            DEFAULT_MAX_CONNECTING,
        )
    }

    fn build(
        timeout_secs: u64,
        pool_max_idle: usize,
        max_connecting: usize,
    ) -> Result<Self, ProviderError> {
        // HTTP/1.1 only, as before reqwest could speak HTTP/2: with the
        // feature on, ALPN would otherwise put every request to an h2 host on
        // one connection of 100 streams. The multiplexed client is the HTTP/2
        // path; this one is the HTTP/1.1 baseline.
        let client = imagery_builder(timeout_secs, ConnectLimitLayer::new(max_connecting))
            .http1_only()
            .pool_max_idle_per_host(pool_max_idle)
            .build()
            .map_err(|e| {
                ProviderError::HttpError(format!("Failed to create async HTTP client: {}", e))
            })?;

        Ok(Self { client })
    }
}

/// Idle connections kept per imagery host at a `network.connections` level.
pub fn pool_max_idle_per_host(level: crate::config::NetworkLevel) -> usize {
    level.scale(DEFAULT_POOL_MAX_IDLE_PER_HOST)
}

/// Imagery connections opening at once at a `network.connections` level (#353).
pub fn max_connecting(level: crate::config::NetworkLevel) -> usize {
    level.scale(DEFAULT_MAX_CONNECTING)
}

impl Default for AsyncReqwestClient {
    fn default() -> Self {
        Self::new().expect("Failed to create default async HTTP client")
    }
}

impl AsyncHttpClient for AsyncReqwestClient {
    async fn get(&self, url: &str) -> Result<Vec<u8>, ProviderError> {
        trace!(url = %redact_url(url), "HTTP GET request starting");

        let response = match self.client.get(url).send().await {
            Ok(resp) => {
                debug!(
                    url = %redact_url(url),
                    status = resp.status().as_u16(),
                    "HTTP response received"
                );
                resp
            }
            Err(e) => {
                let e = redact_error(e);
                warn!(
                    url = %redact_url(url),
                    error = %e,
                    is_connect = e.is_connect(),
                    is_timeout = e.is_timeout(),
                    is_request = e.is_request(),
                    "HTTP request failed"
                );
                return Err(request_error("Request failed", e));
            }
        };

        // Check HTTP status
        if let Some(error) = status_error(response.status(), url) {
            warn!(
                url = %redact_url(url),
                status = response.status().as_u16(),
                "HTTP error status"
            );
            return Err(error);
        }

        // Read response body
        match response.bytes().await {
            Ok(bytes) => {
                trace!(url = %redact_url(url), bytes = bytes.len(), "HTTP response body read");
                Ok(bytes.to_vec())
            }
            Err(e) => {
                let e = redact_error(e);
                warn!(url = %redact_url(url), error = %e, "Failed to read response body");
                Err(request_error("Failed to read response", e))
            }
        }
    }

    async fn get_with_headers(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, ProviderError> {
        let mut request = self.client.get(url);

        for (name, value) in headers {
            request = request.header(*name, *value);
        }

        let response = request
            .send()
            .await
            .map_err(|e| request_error("Request failed", e))?;

        // Check HTTP status
        if let Some(error) = status_error(response.status(), url) {
            return Err(error);
        }

        // Read response body
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| request_error("Failed to read response", e))
    }

    async fn get_with_bearer(
        &self,
        url: &str,
        bearer_token: &str,
    ) -> Result<Vec<u8>, ProviderError> {
        let response = self
            .client
            .get(url)
            .header("Authorization", format!("Bearer {}", bearer_token))
            .send()
            .await
            .map_err(|e| request_error("Request failed", e))?;

        // Check HTTP status
        if let Some(error) = status_error(response.status(), url) {
            return Err(error);
        }

        // Read response body
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| request_error("Failed to read response", e))
    }

    async fn post_json(&self, url: &str, json_body: &str) -> Result<Vec<u8>, ProviderError> {
        let response = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .body(json_body.to_string())
            .send()
            .await
            .map_err(|e| request_error("POST request failed", e))?;

        // Check HTTP status
        if let Some(error) = status_error(response.status(), &format!("POST {}", url)) {
            return Err(error);
        }

        // Read response body
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| request_error("Failed to read response", e))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn a_failed_status_becomes_http_status_with_the_url_as_requested() {
        let url = "https://tiles.example/1/2/3?key=SECRET";

        for code in [404u16, 503, 403, 301] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            let error = status_error(status, url).expect("a non-success status is an error");
            match &error {
                ProviderError::HttpStatus { status, url: kept } => {
                    assert_eq!(*status, code);
                    assert_eq!(kept, url, "the URL is kept as requested");
                }
                other => panic!("expected HttpStatus, got {other:?}"),
            }
            assert!(
                !format!("{error} {error:?}").contains("SECRET"),
                "neither Display nor Debug shows the credential"
            );
        }
    }

    #[test]
    fn a_success_status_is_not_an_error() {
        for code in [200u16, 204, 206] {
            let status = reqwest::StatusCode::from_u16(code).unwrap();
            assert_eq!(status_error(status, "https://tiles.example/t"), None);
        }
    }

    /// A URL on a loopback port nothing listens on: a refused connection.
    pub fn refused_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        format!("http://127.0.0.1:{port}/x")
    }

    #[test]
    fn a_connect_failure_is_connect_and_anything_else_http_error() {
        assert!(matches!(
            classify("Request failed", "refused", true),
            ProviderError::Connect(m) if m == "Request failed: refused"
        ));
        assert!(matches!(
            classify("Failed to read response", "reset", false),
            ProviderError::HttpError(m) if m == "Failed to read response: reset"
        ));
    }

    /// reqwest refuses an `ftp` URL before it connects, and its error names
    /// the URL: an error with a credential in it, and no socket.
    const UNSENDABLE: &str = "ftp://127.0.0.1/x?z=1&key=secret&accessKey=secret";

    /// Neither the error's `Display` nor its `Debug` shows "secret".
    fn assert_no_secret(error: &impl std::fmt::Debug, text: String) {
        let debug = format!("{error:?}");
        assert!(!text.contains("secret"), "{text}");
        assert!(!debug.contains("secret"), "{debug}");
    }

    #[tokio::test]
    async fn request_error_redacts_before_it_classifies() {
        let e = reqwest::Client::new()
            .get(UNSENDABLE)
            .send()
            .await
            .unwrap_err();
        assert!(e.to_string().contains("secret"), "precondition: {e}");
        let error = request_error("Request failed", e);
        assert_no_secret(&error, error.to_string());
        assert!(matches!(error, ProviderError::HttpError(_)), "{error:?}");
    }

    #[test]
    fn the_sync_client_never_shows_a_credential_in_its_errors() {
        let error = ReqwestClient::new().unwrap().get(UNSENDABLE).unwrap_err();
        assert_no_secret(&error, error.to_string());
    }

    #[tokio::test]
    async fn the_async_client_never_shows_a_credential_in_its_errors() {
        let client = AsyncReqwestClient::new().unwrap();
        let error = client.get(UNSENDABLE).await.unwrap_err();
        assert_no_secret(&error, error.to_string());
        let error = client.get_with_headers(UNSENDABLE, &[]).await.unwrap_err();
        assert_no_secret(&error, error.to_string());
    }

    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    fn the_sync_client_reports_a_refused_connection_as_connect() {
        let result = ReqwestClient::new().unwrap().get(&refused_url());
        assert!(
            matches!(result, Err(ProviderError::Connect(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn the_async_client_reports_a_refused_connection_as_connect() {
        let client = AsyncReqwestClient::new().unwrap();
        let result = client.get(&refused_url()).await;
        assert!(
            matches!(result, Err(ProviderError::Connect(_))),
            "{result:?}"
        );
    }

    #[test]
    fn the_idle_pool_follows_the_network_level() {
        use crate::config::NetworkLevel;
        assert_eq!(
            pool_max_idle_per_host(NetworkLevel::Max),
            DEFAULT_POOL_MAX_IDLE_PER_HOST
        );
        assert_eq!(pool_max_idle_per_host(NetworkLevel::High), 768);
        assert_eq!(pool_max_idle_per_host(NetworkLevel::Medium), 512);
        assert_eq!(pool_max_idle_per_host(NetworkLevel::Low), 256);
        for level in NetworkLevel::ALL {
            assert!(AsyncReqwestClient::at_network_level(level).is_ok());
        }
    }

    #[test]
    fn connects_opening_at_once_follow_the_network_level() {
        use crate::config::NetworkLevel;
        assert_eq!(max_connecting(NetworkLevel::Max), DEFAULT_MAX_CONNECTING);
        let limits = NetworkLevel::ALL.map(max_connecting);
        assert!(
            limits.windows(2).all(|pair| pair[0] > pair[1]),
            "each lower level opens fewer at once: {limits:?}"
        );
        assert!(NetworkLevel::ALL
            .iter()
            .all(|&level| max_connecting(level) <= pool_max_idle_per_host(level)));
    }

    #[test]
    fn imagery_connections_ping_only_while_carrying_requests_and_decode_gzip() {
        assert_eq!(IMAGERY.http2_keepalive_interval, Duration::from_secs(10));
        assert_eq!(IMAGERY.http2_keepalive_timeout, Duration::from_secs(10));
        assert!(
            !IMAGERY.http2_keepalive_while_idle,
            "an idle connection is never pinged"
        );
        assert!(IMAGERY.http2_adaptive_window);
        assert!(IMAGERY.gzip, "chunk checks see the image, not gzip");
        assert_eq!(IMAGERY.connect_timeout, Duration::from_secs(5));
        assert_eq!(IMAGERY.pool_idle_timeout, Duration::from_secs(90));
        assert_eq!(IMAGERY.tcp_keepalive, Duration::from_secs(30));
        assert!(IMAGERY.tcp_nodelay);
    }

    #[test]
    fn the_imagery_builder_builds_with_http2_compiled_in() {
        // `http2_prior_knowledge` and `http2_adaptive_window` only exist with
        // reqwest's `http2` feature; building proves the feature is on.
        let client = imagery_builder(5, ConnectLimitLayer::new(4))
            .http2_prior_knowledge()
            .build();
        assert!(client.is_ok());
    }

    /// Mock HTTP client for testing (synchronous)
    #[derive(Clone)]
    pub struct MockHttpClient {
        pub response: Result<Vec<u8>, ProviderError>,
    }

    impl HttpClient for MockHttpClient {
        fn get(&self, _url: &str) -> Result<Vec<u8>, ProviderError> {
            self.response.clone()
        }

        fn get_with_bearer(
            &self,
            _url: &str,
            _bearer_token: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            self.response.clone()
        }

        fn post_json(&self, _url: &str, _json_body: &str) -> Result<Vec<u8>, ProviderError> {
            self.response.clone()
        }
    }

    /// Mock async HTTP client for testing
    #[derive(Clone)]
    pub struct MockAsyncHttpClient {
        pub response: Result<Vec<u8>, ProviderError>,
    }

    impl AsyncHttpClient for MockAsyncHttpClient {
        async fn get(&self, _url: &str) -> Result<Vec<u8>, ProviderError> {
            self.response.clone()
        }

        async fn get_with_headers(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
        ) -> Result<Vec<u8>, ProviderError> {
            self.response.clone()
        }

        async fn get_with_bearer(
            &self,
            _url: &str,
            _bearer_token: &str,
        ) -> Result<Vec<u8>, ProviderError> {
            self.response.clone()
        }

        async fn post_json(&self, _url: &str, _json_body: &str) -> Result<Vec<u8>, ProviderError> {
            self.response.clone()
        }
    }

    #[test]
    fn test_mock_client_success() {
        let mock = MockHttpClient {
            response: Ok(vec![1, 2, 3, 4]),
        };

        let result = mock.get("http://example.com");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn test_mock_client_error() {
        let mock = MockHttpClient {
            response: Err(ProviderError::HttpError("Test error".to_string())),
        };

        let result = mock.get("http://example.com");
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_mock_async_client_success() {
        let mock = MockAsyncHttpClient {
            response: Ok(vec![1, 2, 3, 4]),
        };

        let result = mock.get("http://example.com").await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn test_mock_async_client_error() {
        let mock = MockAsyncHttpClient {
            response: Err(ProviderError::HttpError("Test error".to_string())),
        };

        let result = mock.get("http://example.com").await;
        assert!(result.is_err());
    }
}
