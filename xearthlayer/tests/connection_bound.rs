//! The imagery client's sockets stay bounded when the network slows down (#353).
//!
//! A home router that struggles answers new connections late. This test builds
//! the same conditions on the loopback: a server with a short accept queue that
//! accepts slowly, so the kernel drops SYNs once the queue is full and clients
//! wait in SYN-SENT for the retransmit, and that closes every connection after a
//! few requests, so the client keeps opening new ones. Two lanes of workers drive
//! the client built as the service builds it, each lane as many at once as its
//! HTTP permits allow, and the client's sockets are counted from
//! `/proc/net/tcp`, the view a router has of them.
//!
//! Linux only: the counts are read from `/proc`.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use xearthlayer::config::NetworkLevel;
use xearthlayer::provider::{
    max_connecting, pool_max_idle_per_host, AsyncHttpClient, AsyncReqwestClient,
};

/// The executor's HTTP permits per lane at `max`, scaled by the level.
const LANE_HTTP_PERMITS_AT_MAX: usize = 1024;
/// Demand and prefetch share one client.
const LANES: usize = 2;
const LEVEL: NetworkLevel = NetworkLevel::Low;

/// Connections waiting to be accepted before the kernel drops SYNs.
const ACCEPT_BACKLOG: u32 = 8;
/// One accept per interval: a server, or a router, that keeps up slowly.
const ACCEPT_INTERVAL: Duration = Duration::from_millis(4);
/// Requests served on a connection before the server closes it.
const REQUESTS_PER_CONNECTION: usize = 3;
/// Time to answer a request.
const RESPONSE_DELAY: Duration = Duration::from_millis(20);
const RUN_FOR: Duration = Duration::from_secs(6);
/// Each request is given up after this, as the executor gives up a chunk
/// download (its timeout shortened so the test ends soon after `RUN_FOR`).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// `/proc/net/tcp` is read a page at a time, not as one snapshot: while a
/// thousand lines are read, a socket closed early in the read and its
/// replacement opened late in it can both be counted. Measured overshoot is at
/// most about 1% of the limit; without the fix the client went to 4 times it.
const SNAPSHOT_SLACK_PERCENT: usize = 5;

const SYN_SENT: &str = "02";
const ESTABLISHED: &str = "01";

#[derive(Debug, Default, Clone, Copy)]
struct Sockets {
    syn_sent: usize,
    established: usize,
}

impl Sockets {
    fn total(self) -> usize {
        self.syn_sent + self.established
    }
}

/// The client's sockets to `port`: those whose remote end is the server.
///
/// The kernel writes these tables a page at a time and resumes each page where
/// its hash chain left off, so a socket inserted while it is read can appear
/// twice. Sockets are keyed by their local address, which is unique per client
/// socket, so each is counted once, in the last state seen.
fn client_sockets(port: u16) -> Sockets {
    let mut states = HashMap::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(table) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (Some(local), Some(remote), Some(state)) =
                (fields.get(1), fields.get(2), fields.get(3))
            else {
                continue;
            };
            let remote_port = remote
                .rsplit(':')
                .next()
                .and_then(|hex| u16::from_str_radix(hex, 16).ok());
            if remote_port == Some(port) {
                states.insert(local.to_string(), state.to_string());
            }
        }
    }
    let mut sockets = Sockets::default();
    for state in states.values() {
        match state.as_str() {
            SYN_SENT => sockets.syn_sent += 1,
            ESTABLISHED => sockets.established += 1,
            _ => {}
        }
    }
    sockets
}

async fn serve(mut stream: TcpStream) {
    let mut buffer = vec![0u8; 4096];
    let mut pending = Vec::new();
    for served in 1..=REQUESTS_PER_CONNECTION {
        while !pending.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(n) => pending.extend_from_slice(&buffer[..n]),
            }
        }
        let end = pending.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        pending.drain(..end);
        tokio::time::sleep(RESPONSE_DELAY).await;
        let last = served == REQUESTS_PER_CONNECTION;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: {}\r\n\r\nok",
            if last { "close" } else { "keep-alive" }
        );
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// The client and the server together hold a few thousand sockets, more than
/// a default soft limit of 1024 descriptors; `run` raises it the same way.
fn raise_fd_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit and setrlimit only read and write `limit`.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// Starts the slow server and returns its port.
async fn slow_server() -> u16 {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    let listener = socket.listen(ACCEPT_BACKLOG).unwrap();
    tokio::spawn(async move {
        loop {
            if let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream));
            }
            tokio::time::sleep(ACCEPT_INTERVAL).await;
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sockets_stay_bounded_when_connections_open_slowly() {
    raise_fd_limit();
    let port = slow_server().await;
    let url = format!("http://127.0.0.1:{port}/tile");
    let client = AsyncReqwestClient::at_network_level(LEVEL).unwrap();

    let permits = LEVEL.scale(LANE_HTTP_PERMITS_AT_MAX);
    let in_flight = LANES * permits;
    let idle = pool_max_idle_per_host(LEVEL);
    let connecting = max_connecting(LEVEL);

    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut peak = Sockets::default();
            let mut peak_syn_sent = 0;
            while !stop.load(Ordering::Relaxed) {
                let now = client_sockets(port);
                if now.total() > peak.total() {
                    peak = now;
                }
                peak_syn_sent = peak_syn_sent.max(now.syn_sent);
                std::thread::sleep(Duration::from_millis(5));
            }
            (peak, peak_syn_sent)
        })
    };

    let deadline = Instant::now() + RUN_FOR;
    let workers: Vec<_> = (0..in_flight)
        .map(|_| {
            let client = client.clone();
            let url = url.clone();
            tokio::spawn(async move {
                let mut ok = 0usize;
                while Instant::now() < deadline {
                    let request = tokio::time::timeout(REQUEST_TIMEOUT, client.get(&url));
                    if matches!(request.await, Ok(Ok(_))) {
                        ok += 1;
                    }
                }
                ok
            })
        })
        .collect();
    let mut ok = 0;
    for worker in workers {
        ok += worker.await.unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let (peak, peak_syn_sent) = sampler.join().unwrap();

    eprintln!(
        "requests ok={ok} in_flight={in_flight} idle={idle} connecting={connecting} \
         peak={peak:?} peak_total={} peak_syn_sent={peak_syn_sent}",
        peak.total()
    );
    assert!(ok > 0, "the server answered nothing");
    let slack = |limit: usize| limit + limit * SNAPSHOT_SLACK_PERCENT / 100;
    assert!(
        peak_syn_sent <= slack(connecting),
        "{peak_syn_sent} sockets were waiting for an answer at once, more than the \
         {connecting} connects allowed"
    );
    // Each socket is a request's, an idle one in the pool, or a connect.
    let bound = in_flight + idle + connecting;
    assert!(
        peak.total() <= slack(bound),
        "the client had {} sockets open ({peak:?}), more than {in_flight} requests in \
         flight, {idle} idle and {connecting} opening",
        peak.total()
    );
}
