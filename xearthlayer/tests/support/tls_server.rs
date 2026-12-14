//! An HTTPS server on the loopback for the HTTP/2 client tests: a
//! certificate made when the test starts, HTTP/2 or HTTP/1.1 offered by
//! ALPN, a stream limit, a delay per answer, and optionally each connection
//! closed (HTTP/2 GOAWAY) after so many requests. Included by path.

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
    pub body: &'static [u8],
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            offers: Offers::Http2AndHttp1,
            max_concurrent_streams: 100,
            response_delay: Duration::from_millis(20),
            close_after_requests: None,
            body: b"ok",
        }
    }
}

pub struct TlsServer {
    pub port: u16,
    certificate_der: Vec<u8>,
    served: Arc<AtomicUsize>,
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
        self.served.load(Ordering::SeqCst)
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
    let served = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&served);
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(serve(acceptor.clone(), tcp, options, Arc::clone(&counted)));
        }
    });
    TlsServer {
        port,
        certificate_der,
        served,
    }
}

async fn serve(
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    options: ServerOptions,
    served: Arc<AtomicUsize>,
) {
    let Ok(tls) = acceptor.accept(tcp).await else {
        return;
    };
    let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
    let io = TokioIo::new(tls);
    let requests = Arc::new(AtomicUsize::new(0));
    let close = Arc::new(Notify::new());
    let service = {
        let close = Arc::clone(&close);
        service_fn(move |_request: Request<hyper::body::Incoming>| {
            let n = requests.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                served.fetch_add(1, Ordering::SeqCst);
            }
            if options.close_after_requests == Some(n) {
                close.notify_one();
            }
            async move {
                tokio::time::sleep(options.response_delay).await;
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(options.body))))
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
        }
    } else {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(io, service)
            .await;
    }
}
