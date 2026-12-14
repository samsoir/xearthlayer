//! An HTTPS server on the loopback for the HTTP/2 client tests: a
//! certificate made when the test starts, HTTP/2 or HTTP/1.1 offered by
//! ALPN, a stream limit, a delay per answer, optionally each connection
//! closed (HTTP/2 GOAWAY) after so many requests, optionally each HTTP/2
//! connection gone silent after so many, and optionally the server's first
//! requests answered 500. Included by path.

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_rustls::TlsAcceptor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offers {
    Http2AndHttp1,
    Http1Only,
}

#[derive(Clone, Copy, Debug)]
pub struct ServerOptions {
    pub offers: Offers,
    pub max_concurrent_streams: u32,
    pub response_delay: Duration,
    pub close_after_requests: Option<usize>,
    /// HTTP/2 only: once a connection has answered this many requests, the
    /// next one makes it go silent. The socket stays open but nothing on it
    /// is read or written again, PINGs included, as a connection behind a
    /// dead path looks to the client.
    pub stall_after_requests: Option<usize>,
    /// The server's first requests, counted across connections, answered
    /// 500 with an empty body.
    pub fail_first_requests: usize,
    /// The body sent gzip-compressed with `Content-Encoding: gzip`, as
    /// Apple's gspe11 sends its JPEGs whatever the request offered (#506).
    pub gzip: bool,
    pub body: &'static [u8],
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            offers: Offers::Http2AndHttp1,
            max_concurrent_streams: 100,
            response_delay: Duration::from_millis(20),
            close_after_requests: None,
            stall_after_requests: None,
            fail_first_requests: 0,
            gzip: false,
            body: b"ok",
        }
    }
}

/// Counts the server keeps exactly, not by sampling.
#[derive(Default)]
struct Stats {
    requests: AtomicUsize,
    served: AtomicUsize,
    live: AtomicUsize,
    max_live: AtomicUsize,
    max_streams: AtomicUsize,
}

/// One live TCP connection, from accept to the end of its serve task.
struct LiveConnection(Arc<Stats>);

impl LiveConnection {
    fn new(stats: &Arc<Stats>) -> Self {
        let now = stats.live.fetch_add(1, Ordering::SeqCst) + 1;
        stats.max_live.fetch_max(now, Ordering::SeqCst);
        Self(Arc::clone(stats))
    }
}

impl Drop for LiveConnection {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One request in flight on a connection, from the service call to the end
/// of its answer.
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn new(stats: &Stats, on_connection: &Arc<AtomicUsize>) -> Self {
        let now = on_connection.fetch_add(1, Ordering::SeqCst) + 1;
        stats.max_streams.fetch_max(now, Ordering::SeqCst);
        Self(Arc::clone(on_connection))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct TlsServer {
    pub port: u16,
    certificate_der: Vec<u8>,
    stats: Arc<Stats>,
}

impl TlsServer {
    pub fn url(&self, path: &str) -> String {
        format!("https://localhost:{}{}", self.port, path)
    }

    pub fn certificate(&self) -> reqwest::Certificate {
        reqwest::Certificate::from_der(&self.certificate_der).unwrap()
    }

    /// Connections that carried at least one request.
    pub fn connections_served(&self) -> usize {
        self.stats.served.load(Ordering::SeqCst)
    }

    /// The most TCP connections open at once, counted from accept to the end
    /// of each connection's task.
    pub fn max_live_connections(&self) -> usize {
        self.stats.max_live.load(Ordering::SeqCst)
    }

    /// The most requests in flight at once on any one connection.
    pub fn max_streams_seen(&self) -> usize {
        self.stats.max_streams.load(Ordering::SeqCst)
    }
}

pub async fn start(options: ServerOptions) -> TlsServer {
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let certificate_der = cert.der().to_vec();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(key_pair.serialize_der().into());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .unwrap();
    config.alpn_protocols = match options.offers {
        Offers::Http2AndHttp1 => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
        Offers::Http1Only => vec![b"http/1.1".to_vec()],
    };
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let stats = Arc::new(Stats::default());
    let counted = Arc::clone(&stats);
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                continue;
            };
            let live = LiveConnection::new(&counted);
            tokio::spawn(serve(
                acceptor.clone(),
                tcp,
                options,
                Arc::clone(&counted),
                live,
            ));
        }
    });
    TlsServer {
        port,
        certificate_der,
        stats,
    }
}

async fn serve(
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    options: ServerOptions,
    stats: Arc<Stats>,
    _live: LiveConnection,
) {
    let Ok(tls) = acceptor.accept(tcp).await else {
        return;
    };
    let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
    let io = TokioIo::new(tls);
    let requests = Arc::new(AtomicUsize::new(0));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let close = Arc::new(Notify::new());
    let stall = Arc::new(Notify::new());
    let service = {
        let close = Arc::clone(&close);
        let stall = Arc::clone(&stall);
        service_fn(move |_request: Request<hyper::body::Incoming>| {
            let n = requests.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                stats.served.fetch_add(1, Ordering::SeqCst);
            }
            if options.close_after_requests == Some(n) {
                close.notify_one();
            }
            if options.stall_after_requests.map(|after| after + 1) == Some(n) {
                stall.notify_one();
            }
            let fail = stats.requests.fetch_add(1, Ordering::SeqCst) < options.fail_first_requests;
            let guard = InFlight::new(&stats, &in_flight);
            async move {
                let _guard = guard;
                tokio::time::sleep(options.response_delay).await;
                let response = if fail {
                    let mut response = Response::new(Full::new(Bytes::new()));
                    *response.status_mut() = hyper::StatusCode::INTERNAL_SERVER_ERROR;
                    response
                } else if options.gzip {
                    let mut response = Response::new(Full::new(Bytes::from(gzip(options.body))));
                    response.headers_mut().insert(
                        hyper::header::CONTENT_ENCODING,
                        hyper::header::HeaderValue::from_static("gzip"),
                    );
                    response
                } else {
                    Response::new(Full::new(Bytes::from_static(options.body)))
                };
                Ok::<_, Infallible>(response)
            }
        })
    };
    if h2 {
        let connection = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .max_concurrent_streams(options.max_concurrent_streams)
            .serve_connection(io, service);
        tokio::pin!(connection);
        tokio::select! {
            _ = connection.as_mut() => {}
            _ = close.notified() => {
                connection.as_mut().graceful_shutdown();
                let _ = connection.await;
            }
            // Hold the connection, and with it the socket, without polling it
            // again: no answer, no PING acknowledgement, no FIN.
            _ = stall.notified() => {
                std::future::pending::<()>().await;
            }
        }
    } else {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(io, service)
            .await;
    }
}

/// `body` gzip-compressed. Deterministic: flate2 writes no timestamp.
pub fn gzip(body: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(body).unwrap();
    encoder.finish().unwrap()
}
