//! What the multiplexed client sends, what comes back, and the reqwest
//! clients behind each kind of connection.

use std::future::Future;
use std::sync::Arc;

use tracing::warn;

use super::route::{ConnectionKind, Protocol};
use crate::config::NetworkLevel;
use crate::provider::connect_limit::ConnectLimitLayer;
use crate::provider::http::{
    imagery_builder, max_connecting, pool_max_idle_per_host, DEFAULT_HTTP_TIMEOUT_SECS,
};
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
    /// an [`Answer`]; `Err` is a transport failure or a timeout.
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
            warn!(
                url = %request.url,
                error = %e,
                is_connect = e.is_connect(),
                is_timeout = e.is_timeout(),
                is_request = e.is_request(),
                "HTTP request failed"
            );
            ProviderError::HttpError(format!("Request failed: {e}"))
        })?;
        let protocol = if response.version() == reqwest::Version::HTTP_2 {
            Protocol::Http2
        } else {
            Protocol::Http1
        };
        let status = response.status().as_u16();
        let body = response.bytes().await.map_err(|e| {
            warn!(
                url = %request.url,
                error = %e,
                is_timeout = e.is_timeout(),
                "Failed to read response body"
            );
            ProviderError::HttpError(format!("Failed to read response: {e}"))
        })?;
        Ok(Answer {
            protocol,
            status,
            body,
        })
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
        let builder = imagery_builder(DEFAULT_HTTP_TIMEOUT_SECS, self.connect_limit.clone());
        let builder = match kind {
            ConnectionKind::Probe if self.http1_only => {
                builder.http1_only().pool_max_idle_per_host(1)
            }
            // One request, then dropped with the probe.
            ConnectionKind::Probe => builder.pool_max_idle_per_host(1),
            ConnectionKind::Http1 => builder
                .http1_only()
                .pool_max_idle_per_host(self.idle_per_host),
            // ALPN offers h2 only and hyper's pool then allows one connecting
            // task per host: one client, one socket.
            ConnectionKind::Http2 => builder.http2_prior_knowledge(),
        };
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
