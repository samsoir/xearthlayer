//! Old client against new on real providers, the GO2 scheme comparison,
//! package parts over HTTP/1.1 against HTTP/2 (HTTP/2 spec, section 5), and
//! Apple's two satellite hosts on the same chunks (#506).
//! Ignored: they download real imagery and packages and report figures; run
//! by hand:
//!
//!   cargo test -p xearthlayer --features external-tests --release --test http2_real -- --nocapture --test-threads=1
//!
//! Environment, read by these tests only:
//! - `XEL_REAL_PROVIDERS`: `bing,usgs` by default; `go2` is reachable
//!   through it too. `go2_over_http_against_https` compares GO2's old
//!   `http` URLs with the `https` ones it uses since 0.5.2.
//! - `XEL_REAL_LEVELS`: `low,high` by default.
//! - `XEL_REAL_PACKAGE_PARTS`: comma-separated part URLs (four, from one
//!   package's metadata file); the package test is skipped without it.
#![cfg(target_os = "linux")]

#[path = "support/sockets.rs"]
#[allow(dead_code)]
mod sockets;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use xearthlayer::config::NetworkLevel;
use xearthlayer::provider::{
    AppleHost, AsyncAppleMapsProvider, AsyncBingMapsProvider, AsyncGo2Provider, AsyncHttpClient,
    AsyncProvider, AsyncUsgsProvider, MultiplexedClient, ReqwestFactory, RouteLimits,
};

/// The executor's chunk timeout.
const CHUNK_TIMEOUT: Duration = Duration::from_secs(10);

/// 8 tiles of 256 chunks at chunk zoom 16 near London, a fresh block per
/// run and per client so neither benefits from the other's CDN warm-up.
fn chunks(provider: &str, run_offset: u32) -> Vec<(u32, u32)> {
    // London, except USGS, which covers only the United States: Los Angeles.
    let (base_x, y0) = if provider == "usgs" {
        (11_232, 26_160)
    } else {
        (32_736, 21_792)
    };
    let x0 = base_x + 128 * run_offset;
    (0..8)
        .flat_map(|t| (0..256).map(move |c| (y0 + (c / 16), x0 + 16 * t + (c % 16))))
        .collect()
}

/// Read through `Debug` only.
#[allow(dead_code)]
#[derive(Debug)]
struct Figures {
    ok: usize,
    failed: usize,
    timeouts: usize,
    secs: f64,
    chunks_per_sec: f64,
    p95_ms: u128,
    peak_sockets: usize,
    /// Established or opening when the run began: 0 unless the previous
    /// client's sockets outlived the wait in [`settle`].
    sockets_at_start: usize,
}

/// Waits until this process holds no established or opening socket, at
/// most 30 s, and returns how many are left. A dropped reqwest client's pool,
/// with every idle socket in it, lives on while a background connect it
/// started is still running: after the HTTP/1.1 client, 770 sockets stayed
/// established for 3.7 s and the next client was charged with them.
async fn settle() -> usize {
    let start = Instant::now();
    loop {
        let n = sockets::own().count().total();
        if n == 0 || start.elapsed() >= Duration::from_secs(30) {
            return n;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn start_sampler(stop: Arc<AtomicBool>) -> std::thread::JoinHandle<usize> {
    std::thread::spawn(move || {
        let mut agreement = sockets::Agreement::default();
        let mut peak = 0;
        while !stop.load(Ordering::Relaxed) {
            peak = peak.max(agreement.next(sockets::own()).total());
            std::thread::sleep(Duration::from_millis(20));
        }
        peak
    })
}

fn p95(mut l: Vec<u128>) -> u128 {
    l.sort();
    l.get(l.len() * 95 / 100).copied().unwrap_or(0)
}

/// SHA-256 of every body that came back, by chunk (row, col).
type Digests = HashMap<(u32, u32), [u8; 32]>;

/// The one measuring loop: `concurrency` workers pop chunks off `work` and
/// run `op` on each under the executor's chunk timeout. `op` returns the
/// body or an error text.
async fn measure<F, Fut>(op: F, work: Vec<(u32, u32)>, concurrency: usize) -> (Figures, Digests)
where
    F: Fn(u32, u32) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Vec<u8>, String>> + Send + 'static,
{
    let op = Arc::new(op);
    let sockets_at_start = settle().await;
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = start_sampler(Arc::clone(&stop));
    let queue = Arc::new(Mutex::new(work));
    let (ok, failed, timeouts) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let latencies = Arc::new(Mutex::new(Vec::new()));
    let digests = Arc::new(Mutex::new(Digests::new()));
    let start = Instant::now();
    let tasks: Vec<_> = (0..concurrency)
        .map(|_| {
            let (op, queue, ok, failed, timeouts, latencies, digests) = (
                Arc::clone(&op),
                Arc::clone(&queue),
                Arc::clone(&ok),
                Arc::clone(&failed),
                Arc::clone(&timeouts),
                Arc::clone(&latencies),
                Arc::clone(&digests),
            );
            tokio::spawn(async move {
                loop {
                    let Some((row, col)) = queue.lock().unwrap().pop() else {
                        break;
                    };
                    let t = Instant::now();
                    match tokio::time::timeout(CHUNK_TIMEOUT, op(row, col)).await {
                        Ok(Ok(body)) => {
                            ok.fetch_add(1, Ordering::SeqCst);
                            latencies.lock().unwrap().push(t.elapsed().as_millis());
                            let d: [u8; 32] = Sha256::digest(&body).into();
                            digests.lock().unwrap().insert((row, col), d);
                        }
                        Ok(Err(_)) => {
                            failed.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(_) => {
                            failed.fetch_add(1, Ordering::SeqCst);
                            timeouts.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    let secs = start.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let l = latencies.lock().unwrap().clone();
    let ok = ok.load(Ordering::SeqCst);
    let figures = Figures {
        ok,
        failed: failed.load(Ordering::SeqCst),
        timeouts: timeouts.load(Ordering::SeqCst),
        secs,
        chunks_per_sec: ok as f64 / secs,
        p95_ms: p95(l),
        peak_sockets: sampler.join().unwrap(),
        sockets_at_start,
    };
    let digests = digests.lock().unwrap().clone();
    (figures, digests)
}

/// `measure` over a provider's `download_chunk`.
async fn measure_provider<P: AsyncProvider + Send + Sync + 'static>(
    provider: P,
    work: Vec<(u32, u32)>,
    concurrency: usize,
) -> Figures {
    let provider = Arc::new(provider);
    measure(
        move |row, col| {
            let provider = Arc::clone(&provider);
            async move {
                provider
                    .download_chunk(row, col, 16)
                    .await
                    .map_err(|e| e.to_string())
            }
        },
        work,
        concurrency,
    )
    .await
    .0
}

fn level(name: &str) -> NetworkLevel {
    match name {
        "low" => NetworkLevel::Low,
        "medium" => NetworkLevel::Medium,
        "high" => NetworkLevel::High,
        "max" => NetworkLevel::Max,
        other => panic!("unknown level {other}"),
    }
}

fn client(level: NetworkLevel, http1: bool) -> MultiplexedClient {
    let in_flight = 2 * level.scale(1024);
    let factory = ReqwestFactory::at_network_level(level);
    let factory = if http1 { factory.http1_only() } else { factory };
    MultiplexedClient::with_factory(factory, RouteLimits::for_requests_in_flight(in_flight))
}

async fn run_provider(name: &str, level: NetworkLevel, http1: bool, offset: u32) -> Figures {
    let c = client(level, http1);
    let concurrency = 2 * level.scale(1024);
    let work = chunks(name, offset);
    match name {
        "bing" => measure_provider(AsyncBingMapsProvider::new(c), work, concurrency).await,
        "go2" => measure_provider(AsyncGo2Provider::new(c), work, concurrency).await,
        "usgs" => measure_provider(AsyncUsgsProvider::new(c), work, concurrency).await,
        other => panic!("unknown provider {other}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs the internet: make test-external"
)]
async fn old_client_against_new_on_real_providers() {
    sockets::raise_fd_limit();
    let providers = std::env::var("XEL_REAL_PROVIDERS").unwrap_or_else(|_| "bing,usgs".into());
    let levels = std::env::var("XEL_REAL_LEVELS").unwrap_or_else(|_| "low,high".into());
    let mut offset = 0;
    let mut pair = 0;
    let mut misses = Vec::new();
    for provider in providers.split(',') {
        for level_name in levels.split(',') {
            let l = level(level_name);
            // Alternate which client goes first.
            let first_http1 = pair % 2 == 0;
            pair += 1;
            let a = run_provider(provider, l, first_http1, offset).await;
            offset += 1;
            let b = run_provider(provider, l, !first_http1, offset).await;
            offset += 1;
            let (old, new) = if first_http1 { (a, b) } else { (b, a) };
            let cap = xearthlayer::provider::http2_connections_per_host(2 * l.scale(1024));
            eprintln!(
                "{provider} {level_name}: old {old:?}\n{provider} {level_name}: new {new:?} cap/host {cap}"
            );
            if new.chunks_per_sec < 0.9 * old.chunks_per_sec {
                misses.push(format!("{provider} {level_name} throughput"));
            }
            if new.failed > old.failed {
                misses.push(format!("{provider} {level_name} failures"));
            }
        }
    }
    assert!(misses.is_empty(), "missed: {misses:?}");
}

/// Bing at `high`: does a smaller `streams_per_connection` (more
/// connections) beat 100? Five configurations, three repeats in rotated
/// order, a fresh chunk block per run. `XEL_SWEEP_OFFSET` is the block base.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs the internet: make test-external"
)]
async fn bing_streams_per_connection_sweep() {
    sockets::raise_fd_limit();
    let l = NetworkLevel::High;
    let concurrency = 2 * l.scale(1024);
    // None is the HTTP/1.1 baseline.
    let configs: Vec<(String, Option<usize>)> = std::iter::once(("http1".to_string(), None))
        .chain([100, 50, 25, 10].map(|s| (format!("h2 s={s}"), Some(s))))
        .collect();
    let base: u32 = std::env::var("XEL_SWEEP_OFFSET")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    let mut offset = base;
    let mut runs: Vec<Vec<Figures>> = configs.iter().map(|_| Vec::new()).collect();
    for r in 0..3 {
        for i in 0..configs.len() {
            let idx = (r + i) % configs.len();
            let (name, streams) = &configs[idx];
            let factory = ReqwestFactory::at_network_level(l);
            let c = match streams {
                None => MultiplexedClient::with_factory(
                    factory.http1_only(),
                    RouteLimits::for_requests_in_flight(concurrency),
                ),
                Some(s) => MultiplexedClient::with_factory(
                    factory,
                    RouteLimits {
                        streams_per_connection: *s,
                        max_connections: concurrency.div_ceil(*s),
                    },
                ),
            };
            let f = measure_provider(
                AsyncBingMapsProvider::new(c),
                chunks("bing", offset),
                concurrency,
            )
            .await;
            offset += 1;
            eprintln!("repeat {r} {name}: {f:?}");
            assert!(f.ok > 0, "{name} fetched no chunks");
            runs[idx].push(f);
        }
    }
    fn median<T: PartialOrd + Copy>(mut v: Vec<T>) -> T {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    }
    eprintln!(
        "{:<10} {:>12} {:>10} {:>13} {:>7}",
        "config", "chunks/s", "p95 ms", "peak sockets", "failed"
    );
    for ((name, _), fs) in configs.iter().zip(&runs) {
        eprintln!(
            "{:<10} {:>12.1} {:>10} {:>13} {:>7}",
            name,
            median(fs.iter().map(|f| f.chunks_per_sec).collect()),
            median(fs.iter().map(|f| f.p95_ms).collect()),
            median(fs.iter().map(|f| f.peak_sockets).collect()),
            fs.iter().map(|f| f.failed).sum::<usize>(),
        );
    }
}

/// A remote address from `/proc/net/tcp` hex, readable for IPv4.
fn remote_name(hex: &str) -> String {
    let (addr, port) = hex.split_once(':').unwrap_or((hex, "0"));
    let port = u16::from_str_radix(port, 16).unwrap_or(0);
    if addr.len() == 8 {
        let n = u32::from_str_radix(addr, 16).unwrap_or(0).to_le_bytes();
        format!("{}.{}.{}.{}:{port}", n[0], n[1], n[2], n[3])
    } else {
        format!("[{addr}]:{port}")
    }
}

/// What the diagnostic sampler saw: the peak, grouped by remote address,
/// and every distinct connection (local address) seen during the run.
#[derive(Default)]
struct SocketView {
    peak: usize,
    peak_by_remote: HashMap<String, usize>,
    distinct: std::collections::HashSet<(String, String)>,
}

fn start_diag_sampler(stop: Arc<AtomicBool>) -> std::thread::JoinHandle<SocketView> {
    std::thread::spawn(move || {
        let mut view = SocketView::default();
        while !stop.load(Ordering::Relaxed) {
            let now = sockets::own_connections();
            if now.len() > view.peak {
                view.peak = now.len();
                view.peak_by_remote.clear();
                for (_, remote) in &now {
                    *view.peak_by_remote.entry(remote_name(remote)).or_default() += 1;
                }
            }
            view.distinct.extend(now);
            std::thread::sleep(Duration::from_millis(20));
        }
        view
    })
}

/// One provider run with the socket view and the host's protocol after it.
async fn diag_run(name: &str, level: NetworkLevel, http1: bool, offset: u32) {
    let c = client(level, http1);
    let probe_url = match name {
        "usgs" => "https://basemap.nationalmap.gov/x",
        "bing" => "https://ecn.t0.tiles.virtualearth.net/x",
        other => panic!("unknown diagnostic provider {other}"),
    };
    let before = sockets::own_connections().len();
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = start_diag_sampler(Arc::clone(&stop));
    let concurrency = 2 * level.scale(1024);
    let work = chunks(name, offset);
    let figures = match name {
        "usgs" => measure_provider(AsyncUsgsProvider::new(c.clone()), work, concurrency).await,
        _ => measure_provider(AsyncBingMapsProvider::new(c.clone()), work, concurrency).await,
    };
    stop.store(true, Ordering::Relaxed);
    let view = sampler.join().unwrap();
    let label = if http1 { "old" } else { "new" };
    eprintln!(
        "{name} {label}: {figures:?}\n  sockets before {before}, peak {}, distinct {}, protocol {:?}",
        view.peak,
        view.distinct.len(),
        c.protocol(probe_url)
    );
    let mut by_remote: Vec<_> = view.peak_by_remote.into_iter().collect();
    by_remote.sort_by_key(|r| std::cmp::Reverse(r.1));
    for (remote, n) in by_remote.iter().take(8) {
        eprintln!("  at peak: {n:>5} to {remote}");
    }
}

/// Diagnostics for the new client's socket count through a provider: one
/// provider (`XEL_DIAG_PROVIDER`, bing or usgs) at one level
/// (`XEL_DIAG_LEVEL`), the new client alone unless `XEL_DIAG_OLD_FIRST=1`,
/// which runs the old client first in the same runtime. Tracing follows
/// `RUST_LOG` (route changes are `xearthlayer::provider` info, hyper-util
/// logs each connect at debug).
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs the internet: make test-external"
)]
async fn diagnose_new_client_sockets() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("xearthlayer::provider=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
    sockets::raise_fd_limit();
    let provider = std::env::var("XEL_DIAG_PROVIDER").unwrap_or_else(|_| "bing".into());
    let l = level(&std::env::var("XEL_DIAG_LEVEL").unwrap_or_else(|_| "high".into()));
    let old_first = std::env::var("XEL_DIAG_OLD_FIRST").is_ok_and(|v| v == "1");
    let offset = std::env::var("XEL_DIAG_OFFSET")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    if old_first {
        diag_run(&provider, l, true, offset).await;
        if std::env::var("XEL_DIAG_DECAY").is_ok_and(|v| v == "1") {
            // How long the dropped old client's sockets stay established.
            let start = Instant::now();
            let mut last = usize::MAX;
            while start.elapsed() < Duration::from_secs(30) {
                let n = sockets::own_connections().len();
                if n != last && (last == usize::MAX || n * 10 < last * 9 || n == 0) {
                    eprintln!("  decay: {n} at {} ms", start.elapsed().as_millis());
                    last = n;
                }
                if n == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    diag_run(&provider, l, false, offset + 1).await;
}

/// One GO2 run over `scheme`, fetched directly: URLs in `Go2Provider`'s
/// pattern with the scheme given. Returns the figures, the protocol recorded and a digest per chunk.
async fn go2_run(
    scheme: &'static str,
    level: NetworkLevel,
    http1: bool,
    offset: u32,
) -> (Figures, String, Digests) {
    let c = Arc::new(client(level, http1));
    let concurrency = 2 * level.scale(1024);
    let counter = Arc::new(AtomicUsize::new(0));
    let op = {
        let c = Arc::clone(&c);
        move |row: u32, col: u32| {
            let (c, n) = (Arc::clone(&c), counter.fetch_add(1, Ordering::Relaxed) % 4);
            async move {
                let url = format!("{scheme}://mt{n}.google.com/vt/lyrs=s&x={col}&y={row}&z=16");
                c.get(&url).await.map_err(|e| e.to_string())
            }
        }
    };
    let (figures, digests) = measure(op, chunks("go2", offset), concurrency).await;
    let protocol = c
        .protocol(&format!("{scheme}://mt0.google.com/x"))
        .map(|p| p.to_string())
        .unwrap_or_else(|| "none".into());
    (figures, protocol, digests)
}

/// Gives the GO2 scheme decision real-client numbers: `http://` on the
/// HTTP/1.1 baseline against `https://` on the new client, the same chunks.
/// Speed informs the decision and is not asserted; byte mismatches are, and
/// so is that the comparison had data (at least 95% of the chunks fetched by
/// both schemes).
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs the internet: make test-external"
)]
async fn go2_over_http_against_https() {
    sockets::raise_fd_limit();
    let levels = std::env::var("XEL_REAL_LEVELS").unwrap_or_else(|_| "low,high".into());
    let mut mismatches = 0;
    for (i, level_name) in levels.split(',').enumerate() {
        let l = level(level_name);
        // The same chunk set for both schemes: one offset per level, but
        // the two runs are a minute apart at most, so the CDN state is alike.
        let http_first = i % 2 == 0;
        let set = 100 + i as u32;
        let (a, b);
        if http_first {
            a = go2_run("http", l, true, set).await;
            b = go2_run("https", l, false, set).await;
        } else {
            b = go2_run("https", l, false, set).await;
            a = go2_run("http", l, true, set).await;
        }
        let (http, https) = (a, b);
        eprintln!(
            "go2 {level_name}: {} ran first",
            if http_first { "http" } else { "https" }
        );
        eprintln!(
            "go2 {level_name}: http  {:?} protocol {}\ngo2 {level_name}: https {:?} protocol {}",
            http.0, http.1, https.0, https.1
        );
        let mut level_mismatches = 0;
        let mut compared = 0;
        for (key, digest) in &http.2 {
            if let Some(other) = https.2.get(key) {
                compared += 1;
                if other != digest {
                    level_mismatches += 1;
                }
            }
        }
        eprintln!(
            "go2 {level_name}: compared {compared} chunks, {level_mismatches} byte mismatches"
        );
        let total = chunks("go2", set).len();
        assert!(
            compared > 0,
            "go2 {level_name}: no chunk came back on both schemes"
        );
        assert!(
            compared * 100 >= total * 95,
            "go2 {level_name}: only {compared} of {total} chunks compared"
        );
        mismatches += level_mismatches;
    }
    assert_eq!(mismatches, 0, "http and https bodies differ");
}

#[test]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs the internet: make test-external"
)]
fn package_parts_over_http1_against_http2() {
    let Ok(parts) = std::env::var("XEL_REAL_PACKAGE_PARTS") else {
        eprintln!("XEL_REAL_PACKAGE_PARTS not set: skipped");
        return;
    };
    let urls: Vec<String> = parts.split(',').map(str::to_string).collect();
    let timeout = Duration::from_secs(300);
    let run = |http1: bool| {
        let builder = xearthlayer::manager::HttpDownloader::client_builder(timeout);
        let builder = if http1 { builder.http1_only() } else { builder };
        let downloader =
            xearthlayer::manager::HttpDownloader::from_client(builder.build().unwrap(), timeout);
        let dir = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let handles: Vec<_> = urls
            .iter()
            .enumerate()
            .map(|(i, url)| {
                let (downloader, url, dest) = (
                    downloader.clone(),
                    url.clone(),
                    dir.path().join(format!("p{i}")),
                );
                std::thread::spawn(move || {
                    downloader
                        .download_cancellable(&url, &dest, None, Box::new(|_, _| {}), &|| false)
                        .unwrap()
                })
            })
            .collect();
        let bytes: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        let secs = start.elapsed().as_secs_f64();
        (bytes, secs, bytes as f64 * 8.0 / secs / 1e6)
    };
    // h1, h2, h2, h1: neither protocol always meets the warmer CDN.
    let runs = [run(true), run(false), run(false), run(true)];
    let mean = |a: (u64, f64, f64), b: (u64, f64, f64)| (a.0 + b.0, a.1 + b.1, (a.2 + b.2) / 2.0);
    let (h1, h2) = (mean(runs[0], runs[3]), mean(runs[1], runs[2]));
    for (name, r) in [
        ("HTTP/1.1", runs[0]),
        ("HTTP/2", runs[1]),
        ("HTTP/2", runs[2]),
        ("HTTP/1.1", runs[3]),
    ] {
        eprintln!("{name}: {} bytes in {:.1}s = {:.0} Mbit/s", r.0, r.1, r.2);
    }
    eprintln!("HTTP/1.1 mean: {:.0} Mbit/s", h1.2);
    eprintln!("HTTP/2 mean:   {:.0} Mbit/s", h2.2);
    assert!(h2.2 >= 0.9 * h1.2, "HTTP/2 below 90% of HTTP/1.1");
}

/// Apple's two satellite hosts on the same chunks (#506): sat-cdn (MapKit
/// JS, HTTP/1.1) against gspe11 (Apple's CDN, HTTP/2), each through a
/// provider pinned to it. One tile's 256 chunks, about 7 MB per host.
/// Bytes must match after decoding; speed and protocol are reported.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(feature = "external-tests"),
    ignore = "external test, needs the internet: make test-external"
)]
async fn apple_gspe11_against_sat_cdn() {
    sockets::raise_fd_limit();
    let level = NetworkLevel::High;
    let work: Vec<(u32, u32)> = chunks("apple", 0).into_iter().take(256).collect();
    let concurrency = 2 * level.scale(1024);
    let mut digests = Vec::new();
    for host in [AppleHost::SatCdn, AppleHost::Gspe11] {
        let provider = Arc::new(
            AsyncAppleMapsProvider::pinned(client(level, false), host)
                .await
                .expect("an Apple access key"),
        );
        let op = {
            let provider = Arc::clone(&provider);
            move |row: u32, col: u32| {
                let provider = Arc::clone(&provider);
                async move {
                    provider
                        .download_chunk(row, col, 16)
                        .await
                        .map_err(|e| e.to_string())
                }
            }
        };
        let (figures, host_digests) = measure(op, work.clone(), concurrency).await;
        let protocol = provider
            .protocol_reader()
            .current()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "none".into());
        println!("apple {host:?}: {figures:?} protocol {protocol}");
        digests.push(host_digests);
        settle().await;
    }
    let (sat_cdn, gspe11) = (&digests[0], &digests[1]);
    let compared = sat_cdn.keys().filter(|k| gspe11.contains_key(*k)).count();
    let mismatches = sat_cdn
        .iter()
        .filter(|(k, v)| gspe11.get(*k).is_some_and(|g| g != *v))
        .count();
    println!("apple: compared {compared} chunks, {mismatches} byte mismatches");
    assert_eq!(mismatches, 0);
    assert!(
        compared * 100 >= work.len() * 95,
        "too few chunks came back from both hosts: {compared}"
    );
}
