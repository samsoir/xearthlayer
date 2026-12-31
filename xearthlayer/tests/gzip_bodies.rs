//! Imagery clients decode a gzip body by its `Content-Encoding` (Apple's
//! gspe11 sends its JPEGs that way, #506); package downloads keep the bytes
//! as published, so a part's SHA-256 is checked on what the server holds.
#![cfg(target_os = "linux")]

#[path = "support/tls_server.rs"]
#[allow(dead_code)]
mod tls_server;

use std::time::Duration;

use tls_server::ServerOptions;
use xearthlayer::config::NetworkLevel;
use xearthlayer::manager::HttpDownloader;
use xearthlayer::provider::{AsyncHttpClient, MultiplexedClient, ReqwestFactory, RouteLimits};

const BODY: &[u8] = b"\xFF\xD8\xFF\xE0 a JPEG, for the test";

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
async fn an_imagery_client_decodes_a_gzip_body() {
    let server = tls_server::start(ServerOptions {
        body: BODY,
        gzip: true,
        ..Default::default()
    })
    .await;
    let client = MultiplexedClient::with_factory(
        ReqwestFactory::at_network_level(NetworkLevel::High).trusting(server.certificate()),
        RouteLimits::for_requests_in_flight(16),
    );
    let body = client.get(&server.url("/tile")).await.unwrap();
    assert_eq!(body, BODY);
}

#[test]
#[cfg_attr(
    not(feature = "system-tests"),
    ignore = "system test: make system-tests"
)]
fn a_package_download_keeps_the_gzip_bytes() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let server = runtime.block_on(tls_server::start(ServerOptions {
        body: BODY,
        gzip: true,
        ..Default::default()
    }));
    let timeout = Duration::from_secs(30);
    let client = HttpDownloader::client_builder(timeout)
        .add_root_certificate(server.certificate())
        .build()
        .unwrap();
    let downloader = HttpDownloader::from_client(client, timeout);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("part");
    downloader
        .download_cancellable(
            &server.url("/part"),
            &dest,
            None,
            Box::new(|_, _| {}),
            &|| false,
        )
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), tls_server::gzip(BODY));
}
