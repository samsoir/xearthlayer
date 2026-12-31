//! The multiplexed client against a loopback HTTPS server: HTTP/2 hosts
//! carry a level's requests on a few sockets, servers allowing fewer streams
//! make requests wait rather than open sockets, connections the server ends
//! are replaced one at a time, and HTTP/1.1-only servers take the HTTP/1.1
//! route. Linux only: sockets are counted from `/proc`.
#![cfg(target_os = "linux")]

#[path = "support/sockets.rs"]
#[allow(dead_code)]
mod sockets;
#[path = "support/tls_server.rs"]
#[allow(dead_code)]
mod tls_server;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tls_server::{Offers, ServerOptions};
use xearthlayer::config::NetworkLevel;
use xearthlayer::provider::{
    AsyncHttpClient, MultiplexedClient, Protocol, ReqwestFactory, RouteLimits,
};

const LEVEL: NetworkLevel = NetworkLevel::High;
const RUN_FOR: Duration = Duration::from_secs(3);
/// The probe's connection closes once the host is decided: one more socket at most.
const PROBE: usize = 1;

fn in_flight() -> usize {
    2 * LEVEL.scale(1024)
}

fn client_for(server: &tls_server::TlsServer) -> MultiplexedClient {
    MultiplexedClient::with_factory(
        ReqwestFactory::at_network_level(LEVEL).trusting(server.certificate()),
        RouteLimits::for_requests_in_flight(in_flight()),
    )
}

#[derive(Debug, Default)]
struct Load {
    ok: usize,
    failed: usize,
    peak: sockets::Sockets,
}

/// `workers` loops of GETs until `RUN_FOR` ends, each request tried up to
/// `1 + retries` times as the executor would, sockets sampled every 5 ms.
async fn load(
    client: &MultiplexedClient,
    url: &str,
    port: u16,
    workers: usize,
    retries: usize,
) -> Load {
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut agreement = sockets::Agreement::default();
            let mut peak = sockets::Sockets::default();
            while !stop.load(Ordering::Relaxed) {
                let now = agreement.next(sockets::to_port(port));
                if now.total() > peak.total() {
                    peak = now;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            peak
        })
    };
    let ok = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let deadline = Instant::now() + RUN_FOR;
    let tasks: Vec<_> = (0..workers)
        .map(|_| {
            let (client, url) = (client.clone(), url.to_string());
            let (ok, failed) = (Arc::clone(&ok), Arc::clone(&failed));
            tokio::spawn(async move {
                while Instant::now() < deadline {
                    let mut succeeded = false;
                    for _ in 0..=retries {
                        if client.get(&url).await.is_ok() {
                            succeeded = true;
                            break;
                        }
                    }
                    if succeeded {
                        ok.fetch_add(1, Ordering::SeqCst);
                    } else {
                        failed.fetch_add(1, Ordering::SeqCst);
                    }
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    Load {
        ok: ok.load(Ordering::SeqCst),
        failed: failed.load(Ordering::SeqCst),
        peak: sampler.join().unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn an_http2_host_carries_high_on_at_most_sixteen_sockets() {
    sockets::raise_fd_limit();
    let server = tls_server::start(ServerOptions {
        response_delay: Duration::from_millis(50),
        ..Default::default()
    })
    .await;
    let client = client_for(&server);
    let cap = client.limits().max_connections;
    assert_eq!(cap, 16);
    let result = load(&client, &server.url("/tile"), server.port, in_flight(), 0).await;
    eprintln!(
        "{result:?} served_connections={} max_live={} max_streams={}",
        server.connections_served(),
        server.max_live_connections(),
        server.max_streams_seen()
    );
    assert_eq!(client.protocol(&server.url("/")), Some(Protocol::Http2));
    assert_eq!(result.failed, 0);
    assert!(result.ok > in_flight());
    assert!(
        server.connections_served() > 1 + PROBE,
        "the work grew more than one connection"
    );
    assert!(server.connections_served() <= cap + PROBE);
    assert!(
        server.max_live_connections() <= cap + PROBE,
        "{} live connections, cap {cap}",
        server.max_live_connections()
    );
    assert!(server.max_streams_seen() <= 100);
    assert!(
        result.peak.total() <= cap + PROBE,
        "{} sockets, cap {cap}",
        result.peak.total()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_server_allowing_fewer_streams_makes_requests_wait_not_open_sockets() {
    sockets::raise_fd_limit();
    let server = tls_server::start(ServerOptions {
        max_concurrent_streams: 32,
        ..Default::default()
    })
    .await;
    let client = client_for(&server);
    let result = load(&client, &server.url("/tile"), server.port, in_flight(), 0).await;
    let cap = client.limits().max_connections;
    eprintln!(
        "{result:?} served_connections={} max_live={} max_streams={}",
        server.connections_served(),
        server.max_live_connections(),
        server.max_streams_seen()
    );
    assert_eq!(client.protocol(&server.url("/")), Some(Protocol::Http2));
    assert_eq!(result.failed, 0);
    assert!(server.connections_served() > 1 + PROBE);
    assert!(result.peak.total() <= cap + PROBE);
    assert!(
        server.max_live_connections() <= cap + PROBE,
        "{} live connections, cap {cap}",
        server.max_live_connections()
    );
    assert!(server.max_streams_seen() <= 32);
    assert_eq!(
        server.max_streams_seen(),
        32,
        "the load filled a connection"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn connections_the_server_ends_are_replaced_one_per_slot() {
    sockets::raise_fd_limit();
    let server = tls_server::start(ServerOptions {
        close_after_requests: Some(200),
        ..Default::default()
    })
    .await;
    let client = client_for(&server);
    let cap = client.limits().max_connections;
    let result = load(&client, &server.url("/tile"), server.port, in_flight(), 5).await;
    eprintln!(
        "{result:?} served_connections={} max_live={}",
        server.connections_served(),
        server.max_live_connections()
    );
    assert_eq!(
        result.failed, 0,
        "every request succeeds within the executor's retries"
    );
    assert!(
        server.connections_served() > cap,
        "connections were ended and replaced"
    );
    // The bound a connection drain allows: a connection the server ended
    // drains its accepted requests on the old socket while its replacement
    // connects, so a slot holds at most two sockets at once. HTTP/1.1 at this
    // level would hold over a thousand.
    assert!(
        result.peak.total() <= 2 * cap + PROBE,
        "{} sockets, cap {cap}",
        result.peak.total()
    );
    assert!(
        server.max_live_connections() <= 2 * cap + PROBE,
        "{} live connections, cap {cap}",
        server.max_live_connections()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn an_http1_only_server_takes_the_http1_route() {
    let server = tls_server::start(ServerOptions {
        offers: Offers::Http1Only,
        ..Default::default()
    })
    .await;
    let client = client_for(&server);
    let result = load(&client, &server.url("/tile"), server.port, 64, 0).await;
    assert_eq!(result.failed, 0);
    assert_eq!(client.protocol(&server.url("/")), Some(Protocol::Http1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn the_http1_baseline_stays_on_http1_against_an_http2_server() {
    let server = tls_server::start(ServerOptions::default()).await;
    let client = MultiplexedClient::with_factory(
        ReqwestFactory::at_network_level(LEVEL)
            .trusting(server.certificate())
            .http1_only(),
        RouteLimits::for_requests_in_flight(in_flight()),
    );
    client.get(&server.url("/tile")).await.unwrap();
    assert_eq!(client.protocol(&server.url("/")), Some(Protocol::Http1));
}

/// The executor's limit on one chunk attempt (`tasks/download_chunks.rs`),
/// shorter than reqwest's own timeout: a request it drops is never reported.
const EXECUTOR_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn a_connection_gone_silent_is_closed_and_replaced() {
    // Probe on its own connection, then three answers on the HTTP/2 slot's
    // connection before it goes silent.
    let server = tls_server::start(ServerOptions {
        stall_after_requests: Some(3),
        response_delay: Duration::from_millis(1),
        ..Default::default()
    })
    .await;
    let client = client_for(&server);
    let url = server.url("/tile");
    let begun = Instant::now();
    let mut answered_before = 0;
    let mut silent_from = None;
    let mut recovered_at = None;
    // Requests one after another, each dropped after the executor's attempt
    // timeout as the executor drops them.
    while begun.elapsed() < Duration::from_secs(35) {
        let attempt = Instant::now();
        let answered = matches!(
            tokio::time::timeout(EXECUTOR_ATTEMPT_TIMEOUT, client.get(&url)).await,
            Ok(Ok(_))
        );
        match (answered, silent_from) {
            (true, None) => answered_before += 1,
            (false, None) => silent_from = Some(attempt - begun),
            (true, Some(_)) => {
                recovered_at = Some(begun.elapsed());
                break;
            }
            (false, Some(_)) => {}
        }
    }
    let after = tokio::time::timeout(EXECUTOR_ATTEMPT_TIMEOUT, client.get(&url)).await;
    eprintln!(
        "answered_before={answered_before} silent_from={silent_from:?} \
         recovered_at={recovered_at:?} served_connections={} max_live={}",
        server.connections_served(),
        server.max_live_connections()
    );
    assert_eq!(
        answered_before, 4,
        "the probe and three answers on the slot"
    );
    let silent_from = silent_from.expect("the slot's connection went silent");
    let recovered_at = recovered_at.expect("requests succeeded again");
    assert!(
        recovered_at - silent_from <= Duration::from_secs(25),
        "recovered {:?} after the connection went silent",
        recovered_at - silent_from
    );
    assert!(
        matches!(after, Ok(Ok(_))),
        "a request after recovery succeeds: {after:?}"
    );
    assert_eq!(
        server.connections_served(),
        3,
        "the probe's, the silent one and its replacement"
    );
    assert_eq!(client.protocol(&url), Some(Protocol::Http2));
}
