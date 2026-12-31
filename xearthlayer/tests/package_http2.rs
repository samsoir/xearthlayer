//! Package parts share one HTTP/2 connection per host: four parts downloaded
//! in parallel through one downloader reach the server on one connection.
//! A part's retry goes on a connection of its own.
#![cfg(target_os = "linux")]

#[path = "support/tls_server.rs"]
#[allow(dead_code)]
mod tls_server;

use std::time::Duration;

use sha2::{Digest, Sha256};
use tls_server::ServerOptions;
use xearthlayer::manager::{CancelToken, DownloadState, HttpDownloader, MultiPartDownloader};

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn parallel_parts_share_one_connection() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(tls_server::start(ServerOptions {
        body: b"part-bytes",
        ..Default::default()
    }));
    let timeout = Duration::from_secs(30);
    let client = HttpDownloader::client_builder(timeout)
        .add_root_certificate(server.certificate())
        .build()
        .unwrap();
    let downloader = HttpDownloader::from_client(client, timeout);
    // Warm: the first request negotiates h2; afterwards the pool shares it.
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    downloader
        .download_cancellable(
            &server.url("/p0"),
            &first,
            None,
            Box::new(|_, _| {}),
            &|| false,
        )
        .unwrap();
    let handles: Vec<_> = (1..=4)
        .map(|i| {
            let (downloader, url) = (downloader.clone(), server.url(&format!("/p{i}")));
            let dest = dir.path().join(format!("part{i}"));
            std::thread::spawn(move || {
                downloader
                    .download_cancellable(&url, &dest, None, Box::new(|_, _| {}), &|| false)
                    .unwrap();
                std::fs::read(&dest).unwrap()
            })
        })
        .collect();
    for handle in handles {
        assert_eq!(handle.join().unwrap(), b"part-bytes");
    }
    assert_eq!(
        server.connections_served(),
        1,
        "every part on one HTTP/2 connection"
    );
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_failed_attempt_is_retried_on_a_new_connection() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(tls_server::start(ServerOptions {
        body: b"part-bytes",
        // The first attempt's HEAD is answered 500: a failed attempt on a
        // connection that stays open, which a shared client would reuse.
        fail_first_requests: 1,
        ..Default::default()
    }));
    let timeout = Duration::from_secs(30);
    let certificate = server.certificate();
    let downloader = HttpDownloader::from_builder(timeout, move || {
        HttpDownloader::client_builder(timeout).add_root_certificate(certificate.clone())
    })
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("part.aa");
    let checksum: String = Sha256::digest(b"part-bytes")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut state = DownloadState::new(
        vec![server.url("/part.aa")],
        vec![checksum],
        vec![dest.clone()],
    );

    MultiPartDownloader::from_downloader(downloader, 1)
        .download_all(&mut state, None, &CancelToken::new())
        .unwrap();

    assert_eq!(std::fs::read(&dest).unwrap(), b"part-bytes");
    assert_eq!(
        server.connections_served(),
        2,
        "the retry opened a connection of its own"
    );
}
