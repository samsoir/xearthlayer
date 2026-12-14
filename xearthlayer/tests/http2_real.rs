//! Old client against new on real providers, the GO2 scheme comparison, and
//! package parts over HTTP/1.1 against HTTP/2 (HTTP/2 spec, section 5).
//! Ignored: they download real imagery and packages and report figures; run
//! by hand:
//!
//!   cargo test -p xearthlayer --release --test http2_real -- --ignored --nocapture --test-threads=1
//!
//! Environment, read by these tests only:
//! - `XEL_REAL_PROVIDERS`: `bing,go2,usgs` by default.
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
    AsyncBingMapsProvider, AsyncGo2Provider, AsyncHttpClient, AsyncProvider, AsyncUsgsProvider,
    MultiplexedClient, ReqwestFactory, RouteLimits,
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
}

fn start_sampler(stop: Arc<AtomicBool>) -> std::thread::JoinHandle<usize> {
    std::thread::spawn(move || {
        let mut peak = 0;
        while !stop.load(Ordering::Relaxed) {
            peak = peak.max(sockets::own().total());
            std::thread::sleep(Duration::from_millis(20));
        }
        peak
    })
}

fn p95(mut l: Vec<u128>) -> u128 {
    l.sort();
    l.get(l.len() * 95 / 100).copied().unwrap_or(0)
}

async fn measure<P: AsyncProvider + Send + Sync + 'static>(
    provider: Arc<P>,
    work: Vec<(u32, u32)>,
    concurrency: usize,
) -> Figures {
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = start_sampler(Arc::clone(&stop));
    let queue = Arc::new(Mutex::new(work));
    let (ok, failed, timeouts) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let latencies = Arc::new(Mutex::new(Vec::new()));
    let start = Instant::now();
    let tasks: Vec<_> = (0..concurrency)
        .map(|_| {
            let (provider, queue, ok, failed, timeouts, latencies) = (
                Arc::clone(&provider),
                Arc::clone(&queue),
                Arc::clone(&ok),
                Arc::clone(&failed),
                Arc::clone(&timeouts),
                Arc::clone(&latencies),
            );
            tokio::spawn(async move {
                loop {
                    let Some((row, col)) = queue.lock().unwrap().pop() else {
                        break;
                    };
                    let t = Instant::now();
                    match tokio::time::timeout(CHUNK_TIMEOUT, provider.download_chunk(row, col, 16))
                        .await
                    {
                        Ok(Ok(_)) => {
                            ok.fetch_add(1, Ordering::SeqCst);
                            latencies.lock().unwrap().push(t.elapsed().as_millis());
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
    Figures {
        ok,
        failed: failed.load(Ordering::SeqCst),
        timeouts: timeouts.load(Ordering::SeqCst),
        secs,
        chunks_per_sec: ok as f64 / secs,
        p95_ms: p95(l),
        peak_sockets: sampler.join().unwrap(),
    }
}

fn level(name: &str) -> NetworkLevel {
    match name {
        "low" => NetworkLevel::Low,
        "medium" => NetworkLevel::Medium,
        "max" => NetworkLevel::Max,
        _ => NetworkLevel::High,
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
        "bing" => measure(Arc::new(AsyncBingMapsProvider::new(c)), work, concurrency).await,
        "go2" => measure(Arc::new(AsyncGo2Provider::new(c)), work, concurrency).await,
        "usgs" => measure(Arc::new(AsyncUsgsProvider::new(c)), work, concurrency).await,
        other => panic!("unknown provider {other}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn old_client_against_new_on_real_providers() {
    sockets::raise_fd_limit();
    let providers = std::env::var("XEL_REAL_PROVIDERS").unwrap_or_else(|_| "bing,go2,usgs".into());
    let levels = std::env::var("XEL_REAL_LEVELS").unwrap_or_else(|_| "low,high".into());
    let mut offset = 0;
    let mut misses = Vec::new();
    for provider in providers.split(',') {
        for level_name in levels.split(',') {
            let l = level(level_name);
            // Alternate which client goes first.
            let first_http1 = offset % 2 == 0;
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

/// One GO2 run over `scheme`, fetched directly: URLs as `Go2Provider` builds
/// them. Returns the figures, the protocol recorded and a digest per chunk.
async fn go2_run(
    scheme: &str,
    level: NetworkLevel,
    http1: bool,
    offset: u32,
) -> (Figures, String, HashMap<(u32, u32), [u8; 32]>) {
    let c = Arc::new(client(level, http1));
    let concurrency = 2 * level.scale(1024);
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = start_sampler(Arc::clone(&stop));
    let queue = Arc::new(Mutex::new(chunks("go2", offset)));
    let counter = Arc::new(AtomicUsize::new(0));
    let (ok, failed, timeouts) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let latencies = Arc::new(Mutex::new(Vec::new()));
    let digests = Arc::new(Mutex::new(HashMap::new()));
    let sample_url = Arc::new(Mutex::new(String::new()));
    let start = Instant::now();
    let tasks: Vec<_> = (0..concurrency)
        .map(|_| {
            let (c, queue, counter, ok, failed, timeouts, latencies, digests, sample_url) = (
                Arc::clone(&c),
                Arc::clone(&queue),
                Arc::clone(&counter),
                Arc::clone(&ok),
                Arc::clone(&failed),
                Arc::clone(&timeouts),
                Arc::clone(&latencies),
                Arc::clone(&digests),
                Arc::clone(&sample_url),
            );
            let scheme = scheme.to_string();
            tokio::spawn(async move {
                loop {
                    let Some((row, col)) = queue.lock().unwrap().pop() else {
                        break;
                    };
                    let n = counter.fetch_add(1, Ordering::Relaxed) % 4;
                    let url = format!("{scheme}://mt{n}.google.com/vt/lyrs=s&x={col}&y={row}&z=16");
                    *sample_url.lock().unwrap() = url.clone();
                    let t = Instant::now();
                    match tokio::time::timeout(CHUNK_TIMEOUT, c.get(&url)).await {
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
    let url = sample_url.lock().unwrap().clone();
    let protocol = c
        .protocol(&url)
        .map(|p| p.to_string())
        .unwrap_or_else(|| "none".into());
    let figures = Figures {
        ok,
        failed: failed.load(Ordering::SeqCst),
        timeouts: timeouts.load(Ordering::SeqCst),
        secs,
        chunks_per_sec: ok as f64 / secs,
        p95_ms: p95(l),
        peak_sockets: sampler.join().unwrap(),
    };
    let digests = digests.lock().unwrap().clone();
    (figures, protocol, digests)
}

/// Gives the GO2 scheme decision real-client numbers: `http://` on the
/// HTTP/1.1 baseline against `https://` on the new client, the same chunks.
/// Only byte mismatches are asserted; speed informs the decision.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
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
        mismatches += level_mismatches;
    }
    assert_eq!(mismatches, 0, "http and https bodies differ");
}

#[test]
#[ignore]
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
    let h1 = run(true);
    let h2 = run(false);
    eprintln!(
        "HTTP/1.1: {} bytes in {:.1}s = {:.0} Mbit/s",
        h1.0, h1.1, h1.2
    );
    eprintln!(
        "HTTP/2:   {} bytes in {:.1}s = {:.0} Mbit/s",
        h2.0, h2.1, h2.2
    );
    assert!(h2.2 >= 0.9 * h1.2, "HTTP/2 below 90% of HTTP/1.1");
}
