//! Provider types and traits

use super::redact::redact_url;
use std::fmt;
use std::future::Future;

/// Errors that can occur during provider operations.
///
/// `Display` and `Debug` both show an `HttpStatus` URL through
/// [`redact_url`], so neither writes a credential into a log.
#[derive(Clone, PartialEq)]
pub enum ProviderError {
    /// HTTP request failed before a response arrived (connect, send, read)
    HttpError(String),
    /// The server answered with a non-success status code.
    ///
    /// Carried as a number so callers decide on the status itself rather than
    /// by searching the message: a 404 is a permanent "no imagery here"
    /// (#301) while a 5xx is worth retrying. `url` is the URL as requested,
    /// credentials included (Apple's tests read the key out of it); the
    /// `Display` text shows it through [`redact_url`].
    HttpStatus { status: u16, url: String },
    /// The host could not be reached: DNS, a refused or failed connection
    /// (`reqwest::Error::is_connect`). Retryable like `HttpError`; a
    /// provider with another host may try that one (Apple, #506).
    Connect(String),
    /// Coordinates outside provider's supported range
    UnsupportedCoordinates { row: u32, col: u32, zoom: u8 },
    /// Zoom level not supported by this provider
    UnsupportedZoom(u8),
    /// Invalid response data from provider
    InvalidResponse(String),
    /// Provider-specific error
    ProviderSpecific(String),
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderError::HttpError(msg) => write!(f, "HTTP error: {}", msg),
            ProviderError::Connect(msg) => write!(f, "Connection failed: {}", msg),
            ProviderError::HttpStatus { status, url } => {
                write!(f, "HTTP {} from {}", status, redact_url(url))
            }
            ProviderError::UnsupportedCoordinates { row, col, zoom } => {
                write!(
                    f,
                    "Coordinates ({}, {}) at zoom {} not supported by provider",
                    row, col, zoom
                )
            }
            ProviderError::UnsupportedZoom(zoom) => {
                write!(f, "Zoom level {} not supported by provider", zoom)
            }
            ProviderError::InvalidResponse(msg) => write!(f, "Invalid response: {}", msg),
            ProviderError::ProviderSpecific(msg) => write!(f, "Provider error: {}", msg),
        }
    }
}

impl fmt::Debug for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderError::HttpError(msg) => f.debug_tuple("HttpError").field(msg).finish(),
            ProviderError::HttpStatus { status, url } => f
                .debug_struct("HttpStatus")
                .field("status", status)
                .field("url", &redact_url(url))
                .finish(),
            ProviderError::Connect(msg) => f.debug_tuple("Connect").field(msg).finish(),
            ProviderError::UnsupportedCoordinates { row, col, zoom } => f
                .debug_struct("UnsupportedCoordinates")
                .field("row", row)
                .field("col", col)
                .field("zoom", zoom)
                .finish(),
            ProviderError::UnsupportedZoom(zoom) => {
                f.debug_tuple("UnsupportedZoom").field(zoom).finish()
            }
            ProviderError::InvalidResponse(msg) => {
                f.debug_tuple("InvalidResponse").field(msg).finish()
            }
            ProviderError::ProviderSpecific(msg) => {
                f.debug_tuple("ProviderSpecific").field(msg).finish()
            }
        }
    }
}

impl std::error::Error for ProviderError {}

/// Trait for satellite imagery providers.
///
/// Implementors provide satellite imagery chunks from various sources
/// (Bing Maps, Google, NAIP, etc.).
pub trait Provider: Send + Sync {
    /// Downloads a 256×256 pixel imagery chunk.
    ///
    /// # Arguments
    ///
    /// * `row` - Tile row coordinate at chunk resolution
    /// * `col` - Tile column coordinate at chunk resolution
    /// * `zoom` - Zoom level
    ///
    /// # Returns
    ///
    /// Raw image data (typically JPEG format) or an error.
    fn download_chunk(&self, row: u32, col: u32, zoom: u8) -> Result<Vec<u8>, ProviderError>;

    /// Returns the provider's name for logging and identification.
    fn name(&self) -> &str;

    /// Returns the minimum supported zoom level.
    fn min_zoom(&self) -> u8;

    /// Returns the maximum supported zoom level.
    fn max_zoom(&self) -> u8;

    /// Checks if this provider supports the given zoom level.
    fn supports_zoom(&self, zoom: u8) -> bool {
        zoom >= self.min_zoom() && zoom <= self.max_zoom()
    }
}

/// Async trait for satellite imagery providers.
///
/// This is the preferred provider trait for new code. It uses non-blocking
/// I/O via async/await, avoiding thread pool exhaustion under high load.
///
/// Implementors provide satellite imagery chunks from various sources
/// (Bing Maps, Google, NAIP, etc.) using async HTTP clients.
pub trait AsyncProvider: Send + Sync {
    /// Downloads a 256×256 pixel imagery chunk asynchronously.
    ///
    /// # Arguments
    ///
    /// * `row` - Tile row coordinate at chunk resolution
    /// * `col` - Tile column coordinate at chunk resolution
    /// * `zoom` - Zoom level
    ///
    /// # Returns
    ///
    /// Raw image data (typically JPEG format) or an error.
    fn download_chunk(
        &self,
        row: u32,
        col: u32,
        zoom: u8,
    ) -> impl Future<Output = Result<Vec<u8>, ProviderError>> + Send;

    /// Returns the provider's name for logging and identification.
    fn name(&self) -> &str;

    /// Returns the minimum supported zoom level.
    fn min_zoom(&self) -> u8;

    /// Returns the maximum supported zoom level.
    fn max_zoom(&self) -> u8;

    /// Checks if this provider supports the given zoom level.
    fn supports_zoom(&self, zoom: u8) -> bool {
        zoom >= self.min_zoom() && zoom <= self.max_zoom()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_http_status_shows_a_google_tile_url_without_key_or_session() {
        let e = ProviderError::HttpStatus {
            status: 429,
            url: "https://tile.googleapis.com/v1/2dtiles/16/200/100?session=SESSIONSECRET&key=AIzaSECRET"
                .to_string(),
        };
        let text = e.to_string();
        assert!(!text.contains("SESSIONSECRET"), "{text}");
        assert!(!text.contains("AIzaSECRET"), "{text}");
        assert_eq!(
            text,
            "HTTP 429 from https://tile.googleapis.com/v1/2dtiles/16/200/100?session=REDACTED&key=REDACTED"
        );
    }

    #[test]
    fn an_http_status_shows_an_apple_tile_url_without_its_access_key() {
        let e = ProviderError::HttpStatus {
            status: 404,
            url: "https://gspe11-ssl.ls.apple.com/tile?style=7&size=1&scale=1&z=16&x=32611&y=23761&v=10491&accessKey=1797760688_6609_SECRET"
                .to_string(),
        };
        let text = e.to_string();
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains("z=16&x=32611&y=23761"), "{text}");
    }

    #[test]
    fn the_debug_form_never_shows_a_credential_either() {
        let e = ProviderError::HttpStatus {
            status: 403,
            url: "https://tile.googleapis.com/v1/createSession?key=AIzaSECRET".to_string(),
        };
        let text = format!("{e:?}");
        assert!(!text.contains("AIzaSECRET"), "{text}");
        assert!(
            text.contains("HttpStatus") && text.contains("403"),
            "{text}"
        );
    }

    #[test]
    fn an_http_status_keeps_its_stored_url() {
        // Callers may read the URL they asked for; only the text is redacted.
        let url = "https://h.example/t?accessKey=key1".to_string();
        let e = ProviderError::HttpStatus {
            status: 403,
            url: url.clone(),
        };
        assert!(matches!(e, ProviderError::HttpStatus { url: u, .. } if u == url));
    }
}
