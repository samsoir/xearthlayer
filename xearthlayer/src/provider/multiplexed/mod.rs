//! The imagery client that carries a `network.connections` level's requests
//! in flight on as few sockets as each host allows (#353): HTTP/2 hosts on a
//! few multiplexed connections, each carrying up to
//! [`STREAMS_PER_CONNECTION`] requests, HTTP/1.1 hosts as before under
//! #503's limits. A host's protocol is learned from its first answer each
//! session, so nothing here names a provider. The level keeps meaning
//! requests in flight: it is how much of a shared connection XEL uses.

mod connection;
mod route;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tracing::{debug, info, trace, warn};

pub use connection::{
    Answer, Connection, ConnectionFactory, RequestMethod, RequestSpec, ReqwestConnection,
    ReqwestFactory,
};
pub use route::{
    http2_connections_per_host, ConnectionKind, Outcome, Protocol, RouteChange, RouteLimits,
    STREAMS_PER_CONNECTION,
};

use crate::config::NetworkLevel;
use crate::provider::redact::redact_url;
use crate::provider::{AsyncHttpClient, ProviderError};
use route::HostRoute;

pub struct MultiplexedClient<F: ConnectionFactory = ReqwestFactory> {
    inner: Arc<Inner<F>>,
}

impl<F: ConnectionFactory> Clone for MultiplexedClient<F> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

struct Inner<F: ConnectionFactory> {
    factory: F,
    limits: RouteLimits,
    routes: Mutex<HashMap<String, Arc<HostRoute<F::Conn>>>>,
}

impl MultiplexedClient<ReqwestFactory> {
    /// The client the service builds. `level` sizes the HTTP/1.1 idle pool
    /// and the connect limit (#353, #367); `requests_in_flight`, both lanes'
    /// HTTP permits, sizes the HTTP/2 connections per host.
    pub fn for_imagery(
        level: NetworkLevel,
        requests_in_flight: usize,
    ) -> Result<Self, ProviderError> {
        let factory = ReqwestFactory::at_network_level(level);
        // Surface a TLS set-up failure at start, not on the first tile.
        factory.open(ConnectionKind::Probe)?;
        Ok(Self::with_factory(
            factory,
            RouteLimits::for_requests_in_flight(requests_in_flight),
        ))
    }
}

impl<F: ConnectionFactory> MultiplexedClient<F> {
    pub fn with_factory(factory: F, limits: RouteLimits) -> Self {
        Self {
            inner: Arc::new(Inner {
                factory,
                limits,
                routes: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn limits(&self) -> RouteLimits {
        self.inner.limits
    }

    /// The protocol `url`'s host was found to speak this session, `None`
    /// until its first answer (or while it is being probed again).
    pub fn protocol(&self, url: &str) -> Option<Protocol> {
        let key = host_key(url).ok()?;
        let routes = self.inner.routes.lock().unwrap();
        routes.get(&key).and_then(|route| route.protocol())
    }

    /// A read-only view of the protocol this client's hosts speak, for
    /// display: it shares the client's routes and cannot send requests.
    pub fn protocol_reader(&self) -> ProtocolReader {
        ProtocolReader {
            source: Arc::clone(&self.inner) as Arc<dyn ProtocolSource>,
        }
    }

    fn route(&self, key: &str) -> Arc<HostRoute<F::Conn>> {
        let mut routes = self.inner.routes.lock().unwrap();
        Arc::clone(
            routes
                .entry(key.to_string())
                .or_insert_with(|| HostRoute::new(self.inner.limits)),
        )
    }

    async fn execute(&self, request: RequestSpec) -> Result<Answer, ProviderError> {
        let key = host_key(&request.url)?;
        let route = self.route(&key);
        let lease = route.lease(|kind| self.inner.factory.open(kind)).await?;
        let result = lease.connection().send(&request).await;
        if let Some(change) = route.report(lease, outcome_of(&result)) {
            log_change(&key, change, self.inner.limits);
        }
        result
    }
}

/// What a request tells its route: any response, whatever its status, says
/// the connection works; only a transport error or timeout counts against it.
fn outcome_of(result: &Result<Answer, ProviderError>) -> Outcome {
    match result {
        Ok(answer) => Outcome::Answered(answer.protocol),
        Err(_) => Outcome::Failed,
    }
}

/// Which protocol the imagery hosts are on, as the dashboard shows it: read
/// from a [`MultiplexedClient`] through
/// [`protocol_reader`](MultiplexedClient::protocol_reader).
#[derive(Clone)]
pub struct ProtocolReader {
    source: Arc<dyn ProtocolSource>,
}

impl ProtocolReader {
    /// A reader over any source, such as a provider that chooses between
    /// hosts itself (Apple, #506).
    pub fn new(source: Arc<dyn ProtocolSource>) -> Self {
        Self { source }
    }

    /// HTTP/2 only while every host that has answered is on HTTP/2; HTTP/1.1
    /// once any host is (a provider with several hosts, GO2's four, shows a
    /// fallback on one of them); `None` until a host has answered. A source
    /// of a provider's own may answer differently (Apple: its active host).
    pub fn current(&self) -> Option<Protocol> {
        self.source.current()
    }
}

impl std::fmt::Debug for ProtocolReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProtocolReader")
            .field("current", &self.current())
            .finish()
    }
}

/// What a [`ProtocolReader`] reads, so it need not carry the factory type.
pub trait ProtocolSource: Send + Sync {
    fn current(&self) -> Option<Protocol>;
}

impl<F: ConnectionFactory> ProtocolSource for Inner<F> {
    fn current(&self) -> Option<Protocol> {
        let routes = self.routes.lock().unwrap();
        summarize(routes.values().map(|route| route.protocol()))
    }
}

/// The protocol a client found each host to speak, asked by URL: a
/// provider that chooses its host reports the one it uses.
pub trait HostProtocols: Send + Sync {
    fn protocol(&self, url: &str) -> Option<Protocol>;
}

impl<F: ConnectionFactory> HostProtocols for MultiplexedClient<F> {
    fn protocol(&self, url: &str) -> Option<Protocol> {
        MultiplexedClient::protocol(self, url)
    }
}

/// The rule behind [`ProtocolReader::current`]: hosts still probing do not
/// count.
fn summarize(hosts: impl IntoIterator<Item = Option<Protocol>>) -> Option<Protocol> {
    let mut summary = None;
    for protocol in hosts.into_iter().flatten() {
        if protocol == Protocol::Http1 {
            return Some(Protocol::Http1);
        }
        summary = Some(Protocol::Http2);
    }
    summary
}

/// Scheme, host and port: a route per origin, as hyper pools per origin.
fn host_key(url: &str) -> Result<String, ProviderError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| ProviderError::HttpError(format!("Invalid URL {}: {e}", redact_url(url))))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| ProviderError::HttpError(format!("No host in URL {}", redact_url(url))))?;
    let port = parsed.port_or_known_default().unwrap_or(0);
    Ok(format!("{}://{}:{}", parsed.scheme(), host, port))
}

fn log_change(host: &str, change: RouteChange, limits: RouteLimits) {
    match change {
        RouteChange::Decided(Protocol::Http2) => info!(
            host,
            protocol = %Protocol::Http2,
            max_connections = limits.max_connections,
            "Imagery host protocol"
        ),
        RouteChange::Decided(Protocol::Http1) => {
            info!(host, protocol = %Protocol::Http1, "Imagery host protocol")
        }
        RouteChange::Retired => {
            debug!(
                host,
                "Imagery HTTP/2 connection retired after repeated failures"
            )
        }
        RouteChange::Reprobing => {
            warn!(
                host,
                "Imagery host failing over HTTP/2: checking its protocol again"
            )
        }
        RouteChange::Pinned => {
            warn!(
                host,
                "Imagery host failed over HTTP/2 twice: using HTTP/1.1 until restart"
            )
        }
    }
}

impl<F: ConnectionFactory> AsyncHttpClient for MultiplexedClient<F> {
    async fn get(&self, url: &str) -> Result<Vec<u8>, ProviderError> {
        trace!(url = %redact_url(url), "HTTP GET request starting");
        // A transport failure was logged at WARN, with its kind, by the
        // connection that saw it.
        let answer = self.execute(RequestSpec::get(url)).await.inspect_err(|e| {
            debug!(url = %redact_url(url), error = %e, "HTTP GET failed");
        })?;
        debug!(
            url = %redact_url(url),
            status = answer.status,
            protocol = %answer.protocol,
            "HTTP response received"
        );
        if !(200..300).contains(&answer.status) {
            warn!(url = %redact_url(url), status = answer.status, "HTTP error status");
        }
        answer.into_body(url)
    }

    async fn get_with_headers(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, ProviderError> {
        self.execute(RequestSpec::get(url).with_headers(headers))
            .await?
            .into_body(url)
    }

    async fn get_with_bearer(
        &self,
        url: &str,
        bearer_token: &str,
    ) -> Result<Vec<u8>, ProviderError> {
        let authorization = format!("Bearer {bearer_token}");
        self.execute(RequestSpec::get(url).with_headers(&[("Authorization", &authorization)]))
            .await?
            .into_body(url)
    }

    async fn post_json(&self, url: &str, json_body: &str) -> Result<Vec<u8>, ProviderError> {
        self.execute(RequestSpec::post_json(url, json_body))
            .await?
            .into_body(&format!("POST {url}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Answers every request with `status` on `protocol`, and counts sends.
    struct FakeConnection {
        protocol: Protocol,
        status: u16,
        sent: Arc<Mutex<Vec<RequestSpec>>>,
    }

    impl Connection for FakeConnection {
        async fn send(&self, request: &RequestSpec) -> Result<Answer, ProviderError> {
            self.sent.lock().unwrap().push(request.clone());
            Ok(Answer {
                protocol: self.protocol,
                status: self.status,
                body: bytes::Bytes::from_static(b"tile"),
            })
        }
    }

    struct FakeFactory {
        protocol: Protocol,
        status: u16,
        opened: AtomicUsize,
        sent: Arc<Mutex<Vec<RequestSpec>>>,
    }

    impl FakeFactory {
        fn new(protocol: Protocol, status: u16) -> Self {
            Self {
                protocol,
                status,
                opened: AtomicUsize::new(0),
                sent: Arc::default(),
            }
        }
    }

    impl ConnectionFactory for FakeFactory {
        type Conn = FakeConnection;
        fn open(&self, _kind: ConnectionKind) -> Result<Arc<FakeConnection>, ProviderError> {
            self.opened.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(FakeConnection {
                protocol: self.protocol,
                status: self.status,
                sent: Arc::clone(&self.sent),
            }))
        }
    }

    fn client(protocol: Protocol, status: u16) -> MultiplexedClient<FakeFactory> {
        MultiplexedClient::with_factory(
            FakeFactory::new(protocol, status),
            RouteLimits::for_requests_in_flight(1536),
        )
    }

    #[test]
    fn a_transport_error_is_a_failure_and_any_status_an_answer() {
        let answer = |protocol, status| {
            Ok(Answer {
                protocol,
                status,
                body: bytes::Bytes::new(),
            })
        };
        assert_eq!(
            outcome_of(&answer(Protocol::Http2, 404)),
            Outcome::Answered(Protocol::Http2)
        );
        assert_eq!(
            outcome_of(&answer(Protocol::Http1, 503)),
            Outcome::Answered(Protocol::Http1)
        );
        assert_eq!(
            outcome_of(&answer(Protocol::Http2, 200)),
            Outcome::Answered(Protocol::Http2)
        );
        assert_eq!(
            outcome_of(&Err(ProviderError::HttpError("reset".into()))),
            Outcome::Failed
        );
        assert_eq!(
            outcome_of(&Err(ProviderError::Connect("refused".into()))),
            Outcome::Failed
        );
    }

    #[tokio::test]
    async fn a_success_returns_the_body_and_decides_the_protocol() {
        let client = client(Protocol::Http2, 200);
        let body = client.get("https://tiles.example/a/1").await.unwrap();
        assert_eq!(body, b"tile");
        assert_eq!(
            client.protocol("https://tiles.example/anything"),
            Some(Protocol::Http2)
        );
    }

    #[tokio::test]
    async fn a_404_is_an_http_status_and_still_decides_the_protocol() {
        let client = client(Protocol::Http1, 404);
        let err = client
            .get("https://tiles.example/missing")
            .await
            .unwrap_err();
        assert!(matches!(err, ProviderError::HttpStatus { status: 404, .. }));
        assert_eq!(
            client.protocol("https://tiles.example/"),
            Some(Protocol::Http1)
        );
    }

    #[tokio::test]
    async fn hosts_are_routed_apart() {
        let client = client(Protocol::Http2, 200);
        client.get("https://mt0.example/x").await.unwrap();
        assert_eq!(client.protocol("https://mt1.example/x"), None);
        assert_eq!(
            client.protocol("http://mt0.example/x"),
            None,
            "the scheme is part of the host key"
        );
    }

    #[tokio::test]
    async fn headers_bearer_and_post_reach_the_connection() {
        let factory = FakeFactory::new(Protocol::Http2, 200);
        let sent = Arc::clone(&factory.sent);
        let client =
            MultiplexedClient::with_factory(factory, RouteLimits::for_requests_in_flight(16));
        client
            .get_with_headers("https://h.example/a", &[("Origin", "o")])
            .await
            .unwrap();
        client
            .get_with_bearer("https://h.example/b", "t0k")
            .await
            .unwrap();
        client.post_json("https://h.example/c", "{}").await.unwrap();
        let sent = sent.lock().unwrap();
        assert!(sent[0].headers.contains(&("Origin".into(), "o".into())));
        assert!(sent[1]
            .headers
            .contains(&("Authorization".into(), "Bearer t0k".into())));
        assert_eq!(sent[2].method, RequestMethod::Post);
        assert_eq!(sent[2].body.as_deref(), Some("{}"));
    }

    #[test]
    fn the_summary_is_http2_only_while_every_decided_host_is() {
        use Protocol::{Http1, Http2};
        assert_eq!(summarize([]), None, "no host yet");
        assert_eq!(summarize([None, None]), None, "every host still probing");
        assert_eq!(summarize([Some(Http2), None]), Some(Http2));
        assert_eq!(summarize([Some(Http2), Some(Http2)]), Some(Http2));
        assert_eq!(summarize([Some(Http1)]), Some(Http1));
        assert_eq!(
            summarize([Some(Http2), Some(Http1), Some(Http2)]),
            Some(Http1),
            "one host back on HTTP/1.1 is enough to drop HTTP/2"
        );
    }

    #[tokio::test]
    async fn the_reader_follows_the_client_it_came_from() {
        let client = client(Protocol::Http2, 200);
        let reader = client.protocol_reader();
        assert_eq!(reader.current(), None, "nothing has answered yet");
        client.get("https://mt0.example/a").await.unwrap();
        client.get("https://mt1.example/a").await.unwrap();
        assert_eq!(reader.current(), Some(Protocol::Http2));
        assert_eq!(reader.clone().current(), Some(Protocol::Http2));
    }

    #[tokio::test]
    async fn the_reader_reports_http1_hosts() {
        let client = client(Protocol::Http1, 200);
        let reader = client.protocol_reader();
        client.get("https://tiles.example/a").await.unwrap();
        assert_eq!(reader.current(), Some(Protocol::Http1));
    }

    #[test]
    fn a_reader_can_wrap_any_source() {
        struct Fixed(Option<Protocol>);
        impl ProtocolSource for Fixed {
            fn current(&self) -> Option<Protocol> {
                self.0
            }
        }
        let reader = ProtocolReader::new(Arc::new(Fixed(Some(Protocol::Http2))));
        assert_eq!(reader.current(), Some(Protocol::Http2));
        assert_eq!(ProtocolReader::new(Arc::new(Fixed(None))).current(), None);
    }

    #[tokio::test]
    async fn host_protocols_answers_per_host() {
        let client = client(Protocol::Http2, 200);
        client.get("https://mt0.example/a").await.unwrap();
        let hosts: &dyn HostProtocols = &client;
        assert_eq!(
            hosts.protocol("https://mt0.example/b"),
            Some(Protocol::Http2)
        );
        assert_eq!(hosts.protocol("https://mt1.example/b"), None);
    }

    #[tokio::test]
    async fn a_failed_post_names_the_method_in_its_url() {
        let client = client(Protocol::Http2, 500);
        let err = client
            .post_json("https://h.example/c", "{}")
            .await
            .unwrap_err();
        match err {
            ProviderError::HttpStatus { status, url } => {
                assert_eq!(status, 500);
                assert_eq!(url, "POST https://h.example/c");
            }
            other => panic!("expected HttpStatus, got {other:?}"),
        }
    }
}
