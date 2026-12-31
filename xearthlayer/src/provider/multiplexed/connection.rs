//! What the multiplexed client sends, what comes back, and the reqwest
//! clients behind each kind of connection.

use std::future::Future;
use std::sync::Arc;

use tracing::{debug, warn};

use super::route::{ConnectionKind, Protocol};
use crate::config::NetworkLevel;
use crate::provider::connect_limit::ConnectLimitLayer;
use crate::provider::http::{
    imagery_builder, max_connecting, pool_max_idle_per_host, request_error,
    DEFAULT_HTTP_TIMEOUT_SECS,
};
use crate::provider::redact::{redact_error, redact_url};
use crate::provider::ProviderError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestMethod {
    Get,
    Post,
}

/// One request, independent of the connection that will carry it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestSpec {
    pub method: RequestMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

impl RequestSpec {
    pub fn get(url: &str) -> Self {
        Self {
            method: RequestMethod::Get,
            url: url.to_string(),
            headers: Vec::new(),
            body: None,
        }
    }

    pub fn post_json(url: &str, json: &str) -> Self {
        Self {
            method: RequestMethod::Post,
            url: url.to_string(),
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: Some(json.to_string()),
        }
    }

    pub fn with_headers(mut self, headers: &[(&str, &str)]) -> Self {
        self.headers
            .extend(headers.iter().map(|(n, v)| (n.to_string(), v.to_string())));
        self
    }
}

/// A response, whatever its status, with its whole body.
#[derive(Clone, Debug)]
pub struct Answer {
    pub protocol: Protocol,
    pub status: u16,
    pub body: bytes::Bytes,
}

impl Answer {
    /// The body of a success, or the status as an error naming `url`.
    pub fn into_body(self, url: &str) -> Result<Vec<u8>, ProviderError> {
        if (200..300).contains(&self.status) {
            Ok(self.body.to_vec())
        } else {
            Err(ProviderError::HttpStatus {
                status: self.status,
                url: url.to_string(),
            })
        }
    }
}

/// One connection, or one shared client for an HTTP/1.1 host.
pub trait Connection: Send + Sync + 'static {
    /// Sends `request` and reads the whole body, so a request holds its
    /// place until its body is read or the future is dropped. Any status is
    /// an [`Answer`], an error status whose body cannot be read too (with an
    /// empty body); `Err` is a transport failure or a timeout.
    fn send(
        &self,
        request: &RequestSpec,
    ) -> impl Future<Output = Result<Answer, ProviderError>> + Send;
}

/// Opens the connections a route asks for.
pub trait ConnectionFactory: Send + Sync + 'static {
    type Conn: Connection;

    /// Opens a connection of `kind`. Called under the route's lock, so it
    /// must not block for long or call back into the route.
    fn open(&self, kind: ConnectionKind) -> Result<Arc<Self::Conn>, ProviderError>;
}

/// A reqwest client: one socket for an HTTP/2 slot, a pool for HTTP/1.1.
pub struct ReqwestConnection {
    client: reqwest::Client,
}

impl Connection for ReqwestConnection {
    async fn send(&self, request: &RequestSpec) -> Result<Answer, ProviderError> {
        let mut builder = match request.method {
            RequestMethod::Get => self.client.get(&request.url),
            RequestMethod::Post => self.client.post(&request.url),
        };
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = &request.body {
            builder = builder.body(body.clone());
        }
        // The kind of failure is logged here, before it is flattened into a
        // `ProviderError`: it tells #353's connect-limit waits (timeouts
        // while connecting) from connect failures and request failures.
        let response = builder.send().await.map_err(|e| {
            let e = redact_error(e);
            warn!(
                url = %redact_url(&request.url),
                error = %e,
                is_connect = e.is_connect(),
                is_timeout = e.is_timeout(),
                is_request = e.is_request(),
                "HTTP request failed"
            );
            request_error("Request failed", e)
        })?;
        let protocol = protocol_of(response.version());
        let status = response.status().as_u16();
        let body = match settle_body(status, response.bytes().await) {
            BodyOutcome::Body(body) => body,
            BodyOutcome::Unread(e) => {
                debug!(
                    url = %redact_url(&request.url),
                    status,
                    error = %redact_error(e),
                    "Error status body not read"
                );
                bytes::Bytes::new()
            }
            BodyOutcome::Failed(e) => {
                let e = redact_error(e);
                warn!(
                    url = %redact_url(&request.url),
                    error = %e,
                    is_timeout = e.is_timeout(),
                    "Failed to read response body"
                );
                return Err(request_error("Failed to read response", e));
            }
        };
        Ok(Answer {
            protocol,
            status,
            body,
        })
    }
}

/// The protocol a response came back on: HTTP/2, or HTTP/1.1 for anything
/// else.
pub(crate) fn protocol_of(version: reqwest::Version) -> Protocol {
    if version == reqwest::Version::HTTP_2 {
        Protocol::Http2
    } else {
        Protocol::Http1
    }
}

/// What a response's body read comes to.
pub(crate) enum BodyOutcome<E> {
    /// The whole body.
    Body(bytes::Bytes),
    /// An error status whose body could not be read: still an answer, with
    /// an empty body.
    Unread(E),
    /// A success whose body could not be read: a transport failure.
    Failed(E),
}

/// The status is the answer (#301: a 404 is permanent, never retried); an
/// error status's body is not read by anyone, so losing it does not make the
/// request a transport failure. A success's body is the tile: losing it does.
pub(crate) fn settle_body<E>(status: u16, read: Result<bytes::Bytes, E>) -> BodyOutcome<E> {
    match read {
        Ok(body) => BodyOutcome::Body(body),
        Err(e) if !(200..300).contains(&status) => BodyOutcome::Unread(e),
        Err(e) => BodyOutcome::Failed(e),
    }
}

/// The HTTP versions a connection's client offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Versions {
    /// HTTP/2 or HTTP/1.1, by ALPN.
    Both,
    Http1Only,
    /// HTTP/2 by prior knowledge: hyper's pool then allows one connecting
    /// task per host, so one client is one socket.
    Http2Only,
}

/// How the client behind one kind of connection is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionSettings {
    pub versions: Versions,
    /// Idle connections kept per host, `None` for reqwest's default.
    pub idle_per_host: Option<usize>,
}

impl ConnectionSettings {
    /// The settings for `kind`. `http1_only` makes probes offer HTTP/1.1
    /// only (the measurements' baseline); `idle_per_host` is the level's
    /// HTTP/1.1 idle pool.
    pub(crate) fn for_kind(
        kind: ConnectionKind,
        http1_only: bool,
        idle_per_host: usize,
    ) -> ConnectionSettings {
        let (versions, idle_per_host) = match kind {
            ConnectionKind::Probe if http1_only => (Versions::Http1Only, Some(1)),
            // One request, then dropped with the probe.
            ConnectionKind::Probe => (Versions::Both, Some(1)),
            ConnectionKind::Http1 => (Versions::Http1Only, Some(idle_per_host)),
            ConnectionKind::Http2 => (Versions::Http2Only, None),
        };
        ConnectionSettings {
            versions,
            idle_per_host,
        }
    }

    fn apply(self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        let builder = match self.versions {
            Versions::Both => builder,
            Versions::Http1Only => builder.http1_only(),
            Versions::Http2Only => builder.http2_prior_knowledge(),
        };
        match self.idle_per_host {
            Some(idle) => builder.pool_max_idle_per_host(idle),
            None => builder,
        }
    }
}

/// Builds the imagery client's reqwest clients for a `network.connections`
/// level. Every client shares one `ConnectLimitLayer`, so #353's connect
/// bound covers them all.
pub struct ReqwestFactory {
    idle_per_host: usize,
    connect_limit: ConnectLimitLayer,
    http1_only: bool,
    extra_root: Option<reqwest::Certificate>,
}

impl ReqwestFactory {
    pub fn at_network_level(level: NetworkLevel) -> Self {
        Self {
            idle_per_host: pool_max_idle_per_host(level),
            connect_limit: ConnectLimitLayer::new(max_connecting(level)),
            http1_only: false,
            extra_root: None,
        }
    }

    /// Trusts `certificate` as well as the built-in roots. For the loopback
    /// tests' self-signed server only: the application never calls it.
    #[doc(hidden)]
    pub fn trusting(mut self, certificate: reqwest::Certificate) -> Self {
        self.extra_root = Some(certificate);
        self
    }

    /// Probes offer HTTP/1.1 only, so every host takes the HTTP/1.1 route:
    /// the client as it was before HTTP/2, the measurements' baseline. The
    /// application never calls it.
    #[doc(hidden)]
    pub fn http1_only(mut self) -> Self {
        self.http1_only = true;
        self
    }
}

impl ConnectionFactory for ReqwestFactory {
    type Conn = ReqwestConnection;

    fn open(&self, kind: ConnectionKind) -> Result<Arc<ReqwestConnection>, ProviderError> {
        let builder =
            ConnectionSettings::for_kind(kind, self.http1_only, self.idle_per_host).apply(
                imagery_builder(DEFAULT_HTTP_TIMEOUT_SECS, self.connect_limit.clone()),
            );
        let builder = match &self.extra_root {
            Some(certificate) => builder.add_root_certificate(certificate.clone()),
            None => builder,
        };
        let client = builder.build().map_err(|e| {
            ProviderError::HttpError(format!("Failed to create imagery HTTP client: {e}"))
        })?;
        Ok(Arc::new(ReqwestConnection { client }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// Answers one request with `head` and a body shorter than its
    /// `Content-Length`, then closes: the body read fails after the header.
    fn truncating_server(head: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/tile", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).map(|n| n > 2).unwrap_or(false) {
                line.clear();
            }
            let mut stream = stream;
            let response = format!("{head}\r\nContent-Length: 100\r\n\r\nshort");
            stream.write_all(response.as_bytes()).unwrap();
        });
        url
    }

    #[test]
    fn a_response_on_http2_is_http2_and_anything_else_http1() {
        use reqwest::Version;
        assert_eq!(protocol_of(Version::HTTP_2), Protocol::Http2);
        assert_eq!(protocol_of(Version::HTTP_11), Protocol::Http1);
        assert_eq!(protocol_of(Version::HTTP_10), Protocol::Http1);
        assert_eq!(protocol_of(Version::HTTP_3), Protocol::Http1);
    }

    #[test]
    fn each_connection_kind_gets_its_settings() {
        use ConnectionKind::{Http1, Http2, Probe};
        assert_eq!(
            ConnectionSettings::for_kind(Probe, false, 768),
            ConnectionSettings {
                versions: Versions::Both,
                idle_per_host: Some(1),
            },
            "a probe offers both, and keeps one idle connection"
        );
        assert_eq!(
            ConnectionSettings::for_kind(Probe, true, 768),
            ConnectionSettings {
                versions: Versions::Http1Only,
                idle_per_host: Some(1),
            },
            "the HTTP/1.1 baseline's probe offers HTTP/1.1 only"
        );
        for http1_only in [false, true] {
            assert_eq!(
                ConnectionSettings::for_kind(Http1, http1_only, 768),
                ConnectionSettings {
                    versions: Versions::Http1Only,
                    idle_per_host: Some(768),
                },
                "an HTTP/1.1 host's shared client keeps the level's idle pool"
            );
            assert_eq!(
                ConnectionSettings::for_kind(Http2, http1_only, 768),
                ConnectionSettings {
                    versions: Versions::Http2Only,
                    idle_per_host: None,
                },
                "an HTTP/2 slot is prior knowledge: one socket"
            );
        }
    }

    #[test]
    fn a_failed_body_is_an_empty_answer_for_an_error_status_and_a_failure_for_a_success() {
        let body = || bytes::Bytes::from_static(b"x");
        assert!(matches!(
            settle_body(404, Err::<bytes::Bytes, _>("eof")),
            BodyOutcome::Unread("eof")
        ));
        assert!(matches!(
            settle_body(300, Err::<bytes::Bytes, _>("eof")),
            BodyOutcome::Unread("eof")
        ));
        assert!(matches!(
            settle_body(299, Err::<bytes::Bytes, _>("eof")),
            BodyOutcome::Failed("eof")
        ));
        assert!(matches!(
            settle_body(200, Err::<bytes::Bytes, _>("eof")),
            BodyOutcome::Failed("eof")
        ));
        assert!(matches!(
            settle_body(206, Err::<bytes::Bytes, _>("eof")),
            BodyOutcome::Failed("eof")
        ));
        assert!(matches!(
            settle_body::<&str>(200, Ok(body())),
            BodyOutcome::Body(b) if b == body()
        ));
        assert!(matches!(
            settle_body::<&str>(404, Ok(body())),
            BodyOutcome::Body(b) if b == body()
        ));
    }

    async fn send_to(url: &str) -> Result<Answer, ProviderError> {
        let connection = ReqwestFactory::at_network_level(NetworkLevel::High)
            .open(ConnectionKind::Http1)
            .unwrap();
        connection.send(&RequestSpec::get(url)).await
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_404_whose_body_fails_is_still_an_answer() {
        let url = truncating_server("HTTP/1.1 404 Not Found");
        let answer = send_to(&url).await.expect("the status is an answer");
        assert_eq!(answer.status, 404);
        assert!(answer.body.is_empty());
        assert!(matches!(
            answer.into_body(&url),
            Err(ProviderError::HttpStatus { status: 404, .. })
        ));
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn a_success_whose_body_fails_is_a_transport_error() {
        let url = truncating_server("HTTP/1.1 200 OK");
        let result = send_to(&url).await;
        assert!(
            matches!(result, Err(ProviderError::HttpError(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make system-tests"
    )]
    async fn the_imagery_client_reports_a_refused_connection_as_connect() {
        use crate::provider::AsyncHttpClient;
        let client =
            crate::provider::multiplexed::MultiplexedClient::for_imagery(NetworkLevel::High, 64)
                .unwrap();
        let result = client
            .get(&crate::provider::http::tests::refused_url())
            .await;
        assert!(
            matches!(result, Err(ProviderError::Connect(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn the_imagery_client_never_shows_a_credential_in_its_errors() {
        use crate::provider::AsyncHttpClient;
        let client =
            crate::provider::multiplexed::MultiplexedClient::for_imagery(NetworkLevel::High, 64)
                .unwrap();
        // reqwest refuses an `ftp` URL before it connects, naming the URL.
        let url = "ftp://127.0.0.1/x?z=1&accessKey=secret";
        let raw = reqwest::Client::new().get(url).send().await.unwrap_err();
        assert!(raw.to_string().contains("secret"), "precondition: {raw}");
        let error = client.get(url).await.unwrap_err();
        let text = format!("{error} {error:?}");
        assert!(!text.contains("secret"), "{text}");
        let error = client.get_with_headers(url, &[]).await.unwrap_err();
        let text = format!("{error} {error:?}");
        assert!(!text.contains("secret"), "{text}");
    }
}
