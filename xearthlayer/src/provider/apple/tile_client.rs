//! One Apple tile host (#506): its tile URL, the headers sent, and what an
//! answer means. The shell decides which host to ask.

use super::credentials::AppleCredentials;
use crate::provider::{AsyncHttpClient, ProviderError};

/// Apple's own satellite host, the native Maps apps' (Apple's CDN, HTTP/2).
pub(super) const GSPE11_TILE_URL: &str = "https://gspe11-ssl.ls.apple.com/tile";

/// Origin and Referer on every tile request, both hosts: the key is issued
/// to DuckDuckGo's MapKit integration.
pub(super) const APPLE_ORIGIN: &str = "https://duckduckgo.com";
pub(super) const APPLE_REFERER: &str = "https://duckduckgo.com/";

/// What one tile request came back with.
#[derive(Debug)]
pub(super) enum TileAnswer {
    Tile(Vec<u8>),
    /// 400, 403 or 410: the key, or the host, said no.
    Refused(ProviderError),
    /// The host could not be reached (`ProviderError::Connect`): DNS, a
    /// refused or failed connection.
    Unreachable(ProviderError),
    /// Anything else: other transport failures (timeouts, resets) and
    /// other statuses.
    Failed(ProviderError),
}

/// One tile host; both hosts differ only in their base URL.
#[derive(Clone, Debug)]
pub(super) struct AppleTileClient {
    base_url: String,
}

impl AppleTileClient {
    pub(super) fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
        }
    }

    pub(super) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(super) fn url(&self, creds: &AppleCredentials, row: u32, col: u32, zoom: u8) -> String {
        format!(
            "{}?style=7&size=1&scale=1&z={}&x={}&y={}&v={}&accessKey={}",
            self.base_url, zoom, col, row, creds.version, creds.access_key
        )
    }

    pub(super) async fn fetch<C: AsyncHttpClient>(
        &self,
        http: &C,
        creds: &AppleCredentials,
        row: u32,
        col: u32,
        zoom: u8,
    ) -> TileAnswer {
        let headers = [("Origin", APPLE_ORIGIN), ("Referer", APPLE_REFERER)];
        match http
            .get_with_headers(&self.url(creds, row, col, zoom), &headers)
            .await
        {
            Ok(body) => TileAnswer::Tile(body),
            Err(
                e @ ProviderError::HttpStatus {
                    status: 400 | 403 | 410,
                    ..
                },
            ) => TileAnswer::Refused(e),
            Err(e @ ProviderError::Connect(_)) => TileAnswer::Unreachable(e),
            Err(e) => TileAnswer::Failed(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn creds() -> AppleCredentials {
        AppleCredentials {
            access_key: "k%2F1".to_string(),
            version: "10491".to_string(),
            sat_cdn_base: "https://sat-cdn.apple-mapkit.com/tile".to_string(),
            expires_in: Some(Duration::from_secs(1800)),
        }
    }

    /// Answers every request with `status` (200 a body, 0 a connect failure)
    /// and records URL and headers.
    #[derive(Clone)]
    struct Scripted {
        status: u16,
        seen: Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>,
    }

    impl Scripted {
        fn new(status: u16) -> Self {
            Self {
                status,
                seen: Arc::default(),
            }
        }
    }

    impl AsyncHttpClient for Scripted {
        async fn get(&self, _url: &str) -> Result<Vec<u8>, ProviderError> {
            unreachable!("tiles go through get_with_headers")
        }
        async fn get_with_headers(
            &self,
            url: &str,
            headers: &[(&str, &str)],
        ) -> Result<Vec<u8>, ProviderError> {
            let headers = headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            self.seen.lock().unwrap().push((url.to_string(), headers));
            match self.status {
                0 => Err(ProviderError::Connect(format!("connect refused: {url}"))),
                200 => Ok(b"jpeg".to_vec()),
                status => Err(ProviderError::HttpStatus {
                    status,
                    url: url.to_string(),
                }),
            }
        }
        async fn get_with_bearer(&self, _url: &str, _t: &str) -> Result<Vec<u8>, ProviderError> {
            unreachable!()
        }
        async fn post_json(&self, _url: &str, _b: &str) -> Result<Vec<u8>, ProviderError> {
            unreachable!()
        }
    }

    #[test]
    fn each_host_builds_its_own_tile_url() {
        let gspe11 = AppleTileClient::new(GSPE11_TILE_URL);
        let sat_cdn = AppleTileClient::new(creds().sat_cdn_base);
        assert_eq!(
            gspe11.url(&creds(), 100, 200, 15),
            "https://gspe11-ssl.ls.apple.com/tile?style=7&size=1&scale=1&z=15&x=200&y=100&v=10491&accessKey=k%2F1"
        );
        assert_eq!(
            sat_cdn.url(&creds(), 100, 200, 15),
            "https://sat-cdn.apple-mapkit.com/tile?style=7&size=1&scale=1&z=15&x=200&y=100&v=10491&accessKey=k%2F1"
        );
    }

    #[tokio::test]
    async fn a_tile_request_sends_the_duckduckgo_origin_and_referer() {
        let http = Scripted::new(200);
        let answer = AppleTileClient::new(GSPE11_TILE_URL)
            .fetch(&http, &creds(), 1, 2, 16)
            .await;
        assert!(matches!(answer, TileAnswer::Tile(ref body) if body == b"jpeg"));
        let seen = http.seen.lock().unwrap();
        assert!(seen[0].0.starts_with(GSPE11_TILE_URL));
        assert_eq!(
            seen[0].1,
            [
                ("Origin".to_string(), "https://duckduckgo.com".to_string()),
                ("Referer".to_string(), "https://duckduckgo.com/".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn refusals_are_400_403_and_410_only() {
        let client = AppleTileClient::new(GSPE11_TILE_URL);
        for status in [400, 403, 410] {
            let answer = client
                .fetch(&Scripted::new(status), &creds(), 1, 2, 16)
                .await;
            assert!(
                matches!(answer, TileAnswer::Refused(_)),
                "{status}: {answer:?}"
            );
        }
        let answer = client.fetch(&Scripted::new(0), &creds(), 1, 2, 16).await;
        assert!(
            matches!(answer, TileAnswer::Unreachable(ProviderError::Connect(_))),
            "{answer:?}"
        );
        for status in [404, 500, 503] {
            let answer = client
                .fetch(&Scripted::new(status), &creds(), 1, 2, 16)
                .await;
            assert!(
                matches!(answer, TileAnswer::Failed(_)),
                "{status}: {answer:?}"
            );
        }
    }
}
