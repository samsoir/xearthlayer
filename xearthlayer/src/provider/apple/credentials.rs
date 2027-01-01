//! Apple Maps access credentials (#506): the DuckDuckGo token, Apple's
//! MapKit bootstrap, and the key's lifetime. One key serves both tile hosts.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::Deserialize;
use tokio::time::Instant;

use crate::provider::{AsyncHttpClient, HttpClient, ProviderError};

/// DuckDuckGo endpoint for obtaining the initial bearer token.
pub(super) const DUCKDUCKGO_TOKEN_URL: &str = "https://duckduckgo.com/local.js?get_mk_token=1";

/// Apple MapKit bootstrap endpoint for obtaining tile access credentials.
pub(super) const APPLE_BOOTSTRAP_URL: &str =
    "https://cdn.apple-mapkit.com/ma/bootstrap?apiVersion=2&mkjsVersion=5.79.95&poi=1";

/// The key is refreshed once this share of its lifetime has passed:
/// four fifths, 24 minutes of today's 30.
const REFRESH_AT_NUMERATOR: u32 = 4;
const REFRESH_AT_DENOMINATOR: u32 = 5;

/// The shortest key lifetime believed: a smaller `expiresInSeconds` would
/// have the key refreshed every few seconds.
const MIN_KEY_LIFETIME_SECS: u64 = 60;

/// The longest key lifetime believed (one day): a larger one is remote input
/// that must not overflow the refresh arithmetic.
const MAX_KEY_LIFETIME_SECS: u64 = 86_400;

/// The access key and what came with it from Apple's bootstrap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AppleCredentials {
    pub(super) access_key: String,
    pub(super) version: String,
    /// The satellite source's tile URL without its query
    /// (`https://sat-cdn.apple-mapkit.com/tile` today).
    pub(super) sat_cdn_base: String,
    /// How long the key lasts (`expiresInSeconds`), when the bootstrap says.
    pub(super) expires_in: Option<Duration>,
}

/// When the key should be refreshed ahead of its expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ahead {
    /// Refresh after this long; zero means now.
    RefreshIn(Duration),
    /// The key has expired; the next refusal refreshes it.
    Expired,
    /// The bootstrap gave no lifetime: refreshed only when refused.
    Never,
}

/// The current key, when it was set, and a generation counter so a refresh
/// that another request already did is not done twice.
#[derive(Clone)]
pub(super) struct AppleTokenManager {
    credentials: Arc<RwLock<AppleCredentials>>,
    set_at: Arc<RwLock<Instant>>,
    generation: Arc<AtomicU64>,
}

impl AppleTokenManager {
    pub(super) fn with_credentials(credentials: AppleCredentials) -> Self {
        Self {
            credentials: Arc::new(RwLock::new(credentials)),
            set_at: Arc::new(RwLock::new(Instant::now())),
            generation: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(super) fn with_credentials_at(credentials: AppleCredentials, set_at: Instant) -> Self {
        let manager = Self::with_credentials(credentials);
        *manager.set_at.write().unwrap() = set_at;
        manager
    }

    pub(super) fn get_credentials(&self) -> AppleCredentials {
        self.credentials.read().unwrap().clone()
    }

    pub(super) fn get_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Swaps in new credentials. Never cleared first, so concurrent
    /// requests always have a key; the generation moves on.
    pub(super) fn set_credentials(&self, credentials: AppleCredentials) {
        self.set_credentials_at(credentials, Instant::now());
    }

    /// [`set_credentials`](Self::set_credentials) with the instant the new
    /// key's lifetime starts from given.
    pub(super) fn set_credentials_at(&self, credentials: AppleCredentials, now: Instant) {
        *self.credentials.write().unwrap() = credentials;
        *self.set_at.write().unwrap() = now;
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// When to refresh ahead of expiry, seen at `now`.
    pub(super) fn ahead(&self, now: Instant) -> Ahead {
        let Some(life) = self.credentials.read().unwrap().expires_in else {
            return Ahead::Never;
        };
        let set_at = *self.set_at.read().unwrap();
        if now >= set_at + life {
            return Ahead::Expired;
        }
        let due = set_at + life * REFRESH_AT_NUMERATOR / REFRESH_AT_DENOMINATOR;
        Ahead::RefreshIn(due.saturating_duration_since(now))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bootstrap {
    #[serde(default)]
    tile_sources: Vec<TileSource>,
    expires_in_seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TileSource {
    /// `name` in the older shape.
    #[serde(alias = "name", default)]
    tile_source: String,
    #[serde(default)]
    domains: Vec<String>,
    #[serde(default)]
    path: String,
}

/// The satellite source's key, version and host from Apple's bootstrap.
pub(super) fn parse_bootstrap(text: &str) -> Result<AppleCredentials, ProviderError> {
    let invalid = |what: &str| ProviderError::InvalidResponse(format!("Apple bootstrap: {what}"));
    // The body holds the access key, and serde's message can quote a value
    // from it, so the error names only where parsing failed: it is logged,
    // and a key must never reach the log.
    let bootstrap: Bootstrap = serde_json::from_str(text).map_err(|e| {
        invalid(&format!(
            "not the expected JSON ({:?} error at line {}, column {}, {} bytes)",
            e.classify(),
            e.line(),
            e.column(),
            text.len()
        ))
    })?;
    let satellite = bootstrap
        .tile_sources
        .iter()
        .find(|source| source.tile_source == "satellite")
        .ok_or_else(|| invalid("satellite source not found"))?;
    let (base, query) = satellite
        .path
        .split_once('?')
        .unwrap_or((satellite.path.as_str(), ""));
    let sat_cdn_base = if base.starts_with("https://") || base.starts_with("http://") {
        base.to_string()
    } else {
        let domain = satellite
            .domains
            .first()
            .ok_or_else(|| invalid("satellite source has no domain"))?;
        format!("https://{domain}{base}")
    };
    // Query pairs; `{{...}}` values are templates MapKit JS fills in.
    let param = |name: &str| {
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(key, value)| *key == name && !value.is_empty() && !value.starts_with("{{"))
            .map(|(_, value)| value.to_string())
    };
    Ok(AppleCredentials {
        access_key: param("accessKey").ok_or_else(|| invalid("accessKey not found"))?,
        version: param("v").ok_or_else(|| invalid("tile version not found"))?,
        sat_cdn_base,
        expires_in: bootstrap.expires_in_seconds.map(|secs| {
            Duration::from_secs(secs.clamp(MIN_KEY_LIFETIME_SECS, MAX_KEY_LIFETIME_SECS))
        }),
    })
}

/// Fetch Apple Maps credentials using the sync HTTP client.
pub(super) fn fetch_credentials_sync<C: HttpClient>(
    http_client: &C,
) -> Result<AppleCredentials, ProviderError> {
    let ddg_response = http_client.get(DUCKDUCKGO_TOKEN_URL)?;
    let ddg_text = String::from_utf8(ddg_response).map_err(|e| {
        ProviderError::InvalidResponse(format!("Invalid UTF-8 from DuckDuckGo: {}", e))
    })?;
    let ddg_token = extract_ddg_token(&ddg_text)?;
    let bootstrap_response = http_client.get_with_bearer(APPLE_BOOTSTRAP_URL, &ddg_token)?;
    let bootstrap_text = String::from_utf8(bootstrap_response)
        .map_err(|e| ProviderError::InvalidResponse(format!("Invalid UTF-8 from Apple: {}", e)))?;
    parse_bootstrap(&bootstrap_text)
}

/// Fetch Apple Maps credentials using the async HTTP client.
pub(super) async fn fetch_credentials_async<C: AsyncHttpClient>(
    http_client: &C,
) -> Result<AppleCredentials, ProviderError> {
    let ddg_response = http_client.get(DUCKDUCKGO_TOKEN_URL).await?;
    let ddg_text = String::from_utf8(ddg_response).map_err(|e| {
        ProviderError::InvalidResponse(format!("Invalid UTF-8 from DuckDuckGo: {}", e))
    })?;
    let ddg_token = extract_ddg_token(&ddg_text)?;
    let bootstrap_response = http_client
        .get_with_bearer(APPLE_BOOTSTRAP_URL, &ddg_token)
        .await?;
    let bootstrap_text = String::from_utf8(bootstrap_response)
        .map_err(|e| ProviderError::InvalidResponse(format!("Invalid UTF-8 from Apple: {}", e)))?;
    parse_bootstrap(&bootstrap_text)
}

/// Extract the bearer token from DuckDuckGo's response.
fn extract_ddg_token(response: &str) -> Result<String, ProviderError> {
    let trimmed = response.trim();

    // DuckDuckGo now returns a raw JWT token directly
    // Format: eyJhbGciOiJFUzI1NiIsImtpZCI6...
    if trimmed.starts_with("eyJ") && trimmed.len() > 50 {
        return Ok(trimmed.to_string());
    }

    // Legacy format: JavaScript that contains the token in quotes
    // Example: DDG.Data.mapsAPIKey = "token_here";
    for pattern in &["mapsAPIKey", "mk_token", "token"] {
        if let Some(pos) = response.find(pattern) {
            let after_key = &response[pos..];
            // Look for quoted string after the key
            if let Some(quote_start) = after_key.find('"') {
                let after_quote = &after_key[quote_start + 1..];
                if let Some(quote_end) = after_quote.find('"') {
                    let token = &after_quote[..quote_end];
                    if !token.is_empty() && token.len() > 10 {
                        return Ok(token.to_string());
                    }
                }
            }
            // Also try single quotes
            if let Some(quote_start) = after_key.find('\'') {
                let after_quote = &after_key[quote_start + 1..];
                if let Some(quote_end) = after_quote.find('\'') {
                    let token = &after_quote[..quote_end];
                    if !token.is_empty() && token.len() > 10 {
                        return Ok(token.to_string());
                    }
                }
            }
        }
    }

    Err(ProviderError::InvalidResponse(
        "Could not extract DuckDuckGo token".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Today's bootstrap (December 2026), trimmed, with made-up keys.
    const BOOTSTRAP: &str = r#"{"tileSources":[
        {"tileSource":"standard","domains":["cdn.apple-mapkit.com"],"path":"/ti/tile?style=0&size={{tileSizeIndex}}&x={{x}}&y={{y}}&z={{z}}&scale={{resolution}}&lang={{lang}}&v=2612143&poi={{poi}}&accessKey=standard_key"},
        {"tileSource":"hybrid-overlay","domains":["cdn.apple-mapkit.com"],"path":"/ti/tile?style=46&size={{tileSizeIndex}}&x={{x}}&y={{y}}&z={{z}}&scale={{resolution}}&lang={{lang}}&v=2612143&poi={{poi}}&accessKey=hybrid_key"},
        {"tileSource":"satellite","domains":["sat-cdn.apple-mapkit.com"],"path":"/tile?style=7&size={{tileSizeIndex}}&scale={{resolution}}&z={{z}}&x={{x}}&y={{y}}&v=10491&accessKey=1797274449_123_abc%2Fdef"}
    ],"expiresInSeconds":1800}"#;

    fn credentials(key: &str, expires_in: Option<u64>) -> AppleCredentials {
        AppleCredentials {
            access_key: key.to_string(),
            version: "10491".to_string(),
            sat_cdn_base: "https://sat-cdn.apple-mapkit.com/tile".to_string(),
            expires_in: expires_in.map(Duration::from_secs),
        }
    }

    #[test]
    fn todays_bootstrap_gives_the_satellite_key_host_and_lifetime() {
        assert_eq!(
            parse_bootstrap(BOOTSTRAP).unwrap(),
            AppleCredentials {
                access_key: "1797274449_123_abc%2Fdef".to_string(),
                version: "10491".to_string(),
                sat_cdn_base: "https://sat-cdn.apple-mapkit.com/tile".to_string(),
                expires_in: Some(Duration::from_secs(1800)),
            }
        );
    }

    #[test]
    fn a_tiny_lifetime_is_raised_to_the_minimum() {
        let text = BOOTSTRAP.replace("\"expiresInSeconds\":1800", "\"expiresInSeconds\":1");
        let creds = parse_bootstrap(&text).unwrap();
        assert_eq!(creds.expires_in, Some(Duration::from_secs(60)));
    }

    #[test]
    fn a_huge_lifetime_is_capped_and_ahead_does_not_panic() {
        let text = BOOTSTRAP.replace(
            "\"expiresInSeconds\":1800",
            "\"expiresInSeconds\":18446744073709551615",
        );
        let creds = parse_bootstrap(&text).unwrap();
        assert_eq!(creds.expires_in, Some(Duration::from_secs(86_400)));
        let manager = AppleTokenManager::with_credentials(creds);
        assert!(matches!(manager.ahead(Instant::now()), Ahead::RefreshIn(_)));
    }

    #[test]
    fn entries_without_a_path_or_name_do_not_stop_the_parse() {
        let text = BOOTSTRAP.replace(
            "{\"tileSource\":\"standard\"",
            "{\"tileSource\":\"weather\"},{},{\"tileSource\":\"standard\"",
        );
        let creds = parse_bootstrap(&text).unwrap();
        assert_eq!(creds.version, "10491");
    }

    #[test]
    fn the_older_absolute_path_shape_still_parses() {
        let creds = parse_bootstrap(
            r#"{"tileSources":[{"name":"satellite","path":"https://sat-cdn.apple-mapkit.com/tile?style=7&v=9571&accessKey=test_key_abc"}]}"#,
        )
        .unwrap();
        assert_eq!(creds.access_key, "test_key_abc");
        assert_eq!(creds.version, "9571");
        assert_eq!(creds.sat_cdn_base, "https://sat-cdn.apple-mapkit.com/tile");
        assert_eq!(creds.expires_in, None);
    }

    #[test]
    fn a_bootstrap_that_fails_to_parse_keeps_its_key_out_of_the_error() {
        // serde's message quotes a value of the wrong type, and the value
        // here holds the access key; the error is logged, so it names only
        // where parsing failed.
        let text = BOOTSTRAP.replace(
            r#""domains":["sat-cdn.apple-mapkit.com"]"#,
            r#""domains":"sat-cdn.apple-mapkit.com/tile?accessKey=1797274449_123_abc%2Fdef""#,
        );
        assert_ne!(text, BOOTSTRAP, "the replacement must apply");
        let error = parse_bootstrap(&text).expect_err("a string for domains must fail");
        let message = error.to_string();
        assert!(
            !message.contains("1797274449_123_abc"),
            "key in the error: {message}"
        );
        assert!(message.contains("line"), "where it failed: {message}");
    }

    #[test]
    fn a_bootstrap_without_a_satellite_source_is_an_error() {
        let result = parse_bootstrap(
            r#"{"tileSources":[{"tileSource":"standard","domains":["cdn.apple-mapkit.com"],"path":"/ti/tile?v=1&accessKey=k"}]}"#,
        );
        assert!(
            matches!(result, Err(ProviderError::InvalidResponse(_))),
            "{result:?}"
        );
    }

    #[test]
    fn a_satellite_source_without_a_key_or_version_is_an_error_not_a_guess() {
        for path in ["/tile?style=7&v=10491", "/tile?style=7&accessKey=k"] {
            let text = format!(
                r#"{{"tileSources":[{{"tileSource":"satellite","domains":["sat-cdn.apple-mapkit.com"],"path":"{path}"}}]}}"#
            );
            let result = parse_bootstrap(&text);
            assert!(
                matches!(result, Err(ProviderError::InvalidResponse(_))),
                "{path}: {result:?}"
            );
        }
    }

    #[test]
    fn template_values_are_never_taken_as_the_key() {
        let result = parse_bootstrap(
            r#"{"tileSources":[{"tileSource":"satellite","domains":["sat-cdn.apple-mapkit.com"],"path":"/tile?v=1&accessKey={{key}}"}]}"#,
        );
        assert!(
            matches!(result, Err(ProviderError::InvalidResponse(_))),
            "{result:?}"
        );
    }

    #[test]
    fn a_bootstrap_that_is_not_json_is_an_error() {
        let result = parse_bootstrap("https://sat-cdn.apple-mapkit.com/tile?accessKey=k&v=1");
        assert!(
            matches!(result, Err(ProviderError::InvalidResponse(_))),
            "{result:?}"
        );
    }

    #[test]
    fn new_credentials_replace_the_key_and_move_the_generation_on() {
        let manager = AppleTokenManager::with_credentials(credentials("key1", Some(1800)));
        assert_eq!(manager.get_generation(), 1);
        manager.set_credentials(credentials("key2", Some(1800)));
        assert_eq!(manager.get_credentials().access_key, "key2");
        assert_eq!(manager.get_generation(), 2);
    }

    #[test]
    fn the_key_is_refreshed_at_four_fifths_of_its_lifetime() {
        let t0 = Instant::now();
        let manager = AppleTokenManager::with_credentials_at(credentials("k", Some(1800)), t0);
        let at = |secs| t0 + Duration::from_secs(secs);
        assert_eq!(
            manager.ahead(t0),
            Ahead::RefreshIn(Duration::from_secs(1440))
        );
        assert_eq!(
            manager.ahead(at(1000)),
            Ahead::RefreshIn(Duration::from_secs(440))
        );
        assert_eq!(manager.ahead(at(1440)), Ahead::RefreshIn(Duration::ZERO));
        assert_eq!(manager.ahead(at(1799)), Ahead::RefreshIn(Duration::ZERO));
        assert_eq!(manager.ahead(at(1800)), Ahead::Expired);
    }

    #[test]
    fn a_refresh_starts_the_next_lifetime_from_the_refresh() {
        let t0 = Instant::now();
        let manager = AppleTokenManager::with_credentials_at(credentials("k1", Some(1800)), t0);
        let refreshed_at = t0 + Duration::from_secs(1440);
        manager.set_credentials_at(credentials("k2", Some(1800)), refreshed_at);
        assert_eq!(manager.get_credentials().access_key, "k2");
        assert_eq!(manager.get_generation(), 2);
        assert_eq!(
            manager.ahead(refreshed_at),
            Ahead::RefreshIn(Duration::from_secs(1440)),
            "counted from the refresh, not from the first key"
        );
        assert_eq!(
            manager.ahead(t0 + Duration::from_secs(1800)),
            Ahead::RefreshIn(Duration::from_secs(1080)),
            "the first key's expiry no longer applies"
        );
    }

    #[test]
    fn a_key_without_a_lifetime_is_never_refreshed_ahead() {
        let manager = AppleTokenManager::with_credentials(credentials("k", None));
        assert_eq!(manager.ahead(Instant::now()), Ahead::Never);
    }

    #[test]
    fn test_extract_ddg_token_jwt() {
        // Current format: raw JWT token
        let response = "eyJhbGciOiJFUzI1NiIsImtpZCI6IjdONVczMlVUQzIiLCJ0eXAiOiJKV1QifQ.eyJpYXQiOjE3NjU5MDg0MzQsIm9yaWdpbiI6Imh0dHBzOi8vZHVja2R1Y2tnby5jb20iLCJpc3MiOiJIS0U5NzNWTFVXIiwiZXhwIjoxNzY1OTMwMDM0fQ.signature";
        let token = extract_ddg_token(response).unwrap();
        assert!(token.starts_with("eyJ"));
    }

    #[test]
    fn test_extract_ddg_token_legacy() {
        // Legacy format: JavaScript with mapsAPIKey
        let response = r#"DDG.Data.mapsAPIKey = "test_token_12345";"#;
        let token = extract_ddg_token(response).unwrap();
        assert_eq!(token, "test_token_12345");
    }

    #[test]
    fn test_extract_ddg_token_single_quotes() {
        let response = r#"DDG.Data.mapsAPIKey = 'test_token_67890';"#;
        let token = extract_ddg_token(response).unwrap();
        assert_eq!(token, "test_token_67890");
    }

    #[test]
    fn test_extract_ddg_token_not_found() {
        let response = r#"some random content without token"#;
        let result = extract_ddg_token(response);
        assert!(result.is_err());
    }
}
