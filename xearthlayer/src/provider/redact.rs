//! Credentials kept out of logs and error text.
//!
//! Some providers put a credential in the tile URL's query: the paid Google
//! Map Tiles API its API key (`key`) and session token (`session`), Mapbox
//! its access token (`access_token`), Apple the MapKit access key
//! (`accessKey`). A URL in a log line or an error message would write them
//! into the flight log, which users attach to public issues. Every URL a
//! provider error or a log line shows goes through [`redact_url`] first, and
//! every `reqwest::Error` turned into text through [`redact_error`].

use std::borrow::Cow;

/// The query parameters whose values are credentials: the one statement of
/// it. Matched against parameter names case-insensitively (ASCII), so a
/// differently cased spelling is redacted too; redacting a parameter that is
/// not a credential costs nothing, missing one leaks it.
///
/// - `key`: Google Map Tiles API key (`createSession` and tile URLs)
/// - `session`: Google Map Tiles session token (tile URLs)
/// - `access_token`: Mapbox access token
/// - `accessKey`: Apple MapKit access key (gspe11 and sat-cdn tile URLs)
///
/// Bing, GO2, ArcGIS and USGS send no credential; Apple's bootstrap and
/// DuckDuckGo token requests carry theirs in a header, not the URL.
pub const CREDENTIAL_PARAMS: &[&str] = &["key", "session", "access_token", "accessKey"];

/// What a credential's value is replaced with.
pub const REDACTED: &str = "REDACTED";

/// `url` with the value of every credential parameter
/// ([`CREDENTIAL_PARAMS`]) in its query replaced by [`REDACTED`]. Every
/// other byte is kept, so tile coordinates stay readable; a URL with no
/// credential comes back unchanged (borrowed). Text before the URL (the
/// `POST ` of a failed POST) is kept too: the query starts at the first `?`
/// and ends at a `#` (the fragment, kept as is) or the end of the text.
pub fn redact_url(url: &str) -> Cow<'_, str> {
    let Some(query_start) = url.find('?').map(|i| i + 1) else {
        return Cow::Borrowed(url);
    };
    let query_end = url[query_start..]
        .find('#')
        .map_or(url.len(), |i| query_start + i);
    let query = &url[query_start..query_end];
    if !query
        .split('&')
        .any(|pair| credential_value(pair).is_some())
    {
        return Cow::Borrowed(url);
    }
    let mut redacted = String::with_capacity(url.len());
    redacted.push_str(&url[..query_start]);
    for (i, pair) in query.split('&').enumerate() {
        if i > 0 {
            redacted.push('&');
        }
        match credential_value(pair) {
            Some(name) => {
                redacted.push_str(name);
                redacted.push('=');
                redacted.push_str(REDACTED);
            }
            None => redacted.push_str(pair),
        }
    }
    redacted.push_str(&url[query_end..]);
    Cow::Owned(redacted)
}

/// The name of a `name=value` pair whose value is a non-empty credential.
fn credential_value(pair: &str) -> Option<&str> {
    let (name, value) = pair.split_once('=')?;
    let is_credential = CREDENTIAL_PARAMS
        .iter()
        .any(|credential| credential.eq_ignore_ascii_case(name));
    (is_credential && !value.is_empty()).then_some(name)
}

/// `e` with its URL's credentials redacted ([`redact_url`]), for turning it
/// into text: reqwest's `Display` names the URL (`... for url (...)`). A URL
/// that would not parse again once redacted is removed instead.
pub fn redact_error(mut e: reqwest::Error) -> reqwest::Error {
    let Some(url) = e.url_mut() else {
        return e;
    };
    let Cow::Owned(redacted) = redact_url(url.as_str()) else {
        return e;
    };
    match reqwest::Url::parse(&redacted) {
        Ok(parsed) => {
            *url = parsed;
            e
        }
        Err(_) => e.without_url(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_with_no_query_is_unchanged() {
        let url = "https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/15/100/200";
        assert!(matches!(redact_url(url), Cow::Borrowed(u) if u == url));
    }

    #[test]
    fn a_url_with_no_credential_is_unchanged_byte_for_byte() {
        for url in [
            "https://ecn.t0.tiles.virtualearth.net/tiles/a0231.jpeg?g=1",
            "https://mt1.google.com/vt/lyrs=s&x=1&y=2&z=16",
            "https://h.example/t?keys=1&monkey=2&session_id=3&a=&b#key=frag",
            "https://h.example/t?",
            "https://h.example/t?key",
        ] {
            assert!(
                matches!(redact_url(url), Cow::Borrowed(u) if u == url),
                "{url}"
            );
        }
    }

    #[test]
    fn a_credential_first_is_redacted() {
        assert_eq!(
            redact_url("https://tile.googleapis.com/v1/createSession?key=AIzaSECRET"),
            "https://tile.googleapis.com/v1/createSession?key=REDACTED"
        );
    }

    #[test]
    fn credentials_in_the_middle_and_last_are_redacted() {
        assert_eq!(
            redact_url(
                "https://tile.googleapis.com/v1/2dtiles/16/200/100?session=SESSIONSECRET&key=AIzaSECRET"
            ),
            "https://tile.googleapis.com/v1/2dtiles/16/200/100?session=REDACTED&key=REDACTED"
        );
        assert_eq!(
            redact_url("https://h.example/t?z=16&key=SECRET&x=3"),
            "https://h.example/t?z=16&key=REDACTED&x=3"
        );
    }

    #[test]
    fn an_apple_tile_url_keeps_its_coordinates() {
        assert_eq!(
            redact_url(
                "https://gspe11-ssl.ls.apple.com/tile?style=7&size=1&scale=1&z=16&x=32611&y=23761&v=10491&accessKey=1797760688_6609_abc%2Fdef"
            ),
            "https://gspe11-ssl.ls.apple.com/tile?style=7&size=1&scale=1&z=16&x=32611&y=23761&v=10491&accessKey=REDACTED"
        );
    }

    #[test]
    fn a_percent_encoded_value_is_redacted_whole() {
        assert_eq!(
            redact_url("https://h.example/t?accessKey=k%2F1%3D%3D&v=1"),
            "https://h.example/t?accessKey=REDACTED&v=1"
        );
    }

    #[test]
    fn a_fragment_is_kept_and_ends_the_query() {
        assert_eq!(
            redact_url("https://h.example/t?key=SECRET#part"),
            "https://h.example/t?key=REDACTED#part"
        );
    }

    #[test]
    fn a_repeated_credential_is_redacted_every_time() {
        assert_eq!(
            redact_url("https://h.example/t?key=ONE&x=1&key=TWO"),
            "https://h.example/t?key=REDACTED&x=1&key=REDACTED"
        );
    }

    #[test]
    fn names_match_case_insensitively() {
        assert_eq!(
            redact_url("https://h.example/t?KEY=A&AccessKey=B&Access_Token=C&SESSION=D"),
            "https://h.example/t?KEY=REDACTED&AccessKey=REDACTED&Access_Token=REDACTED&SESSION=REDACTED"
        );
    }

    #[test]
    fn a_mapbox_token_is_redacted() {
        assert_eq!(
            redact_url(
                "https://api.mapbox.com/v4/mapbox.satellite/15/200/100.jpg?access_token=pk.SECRET"
            ),
            "https://api.mapbox.com/v4/mapbox.satellite/15/200/100.jpg?access_token=REDACTED"
        );
    }

    #[test]
    fn text_before_the_url_is_kept() {
        assert_eq!(
            redact_url("POST https://tile.googleapis.com/v1/createSession?key=AIzaSECRET"),
            "POST https://tile.googleapis.com/v1/createSession?key=REDACTED"
        );
    }

    #[test]
    fn an_empty_value_stays_empty() {
        let url = "https://h.example/t?key=&x=1";
        assert!(matches!(redact_url(url), Cow::Borrowed(u) if u == url));
    }

    /// A loopback port nothing listens on, with a key in the query.
    fn refused_url_with_key() -> String {
        format!(
            "{}?z=1&key=SECRETKEY",
            crate::provider::http::tests::refused_url()
        )
    }

    #[tokio::test]
    async fn a_reqwest_error_loses_its_credentials_but_keeps_its_host() {
        let url = refused_url_with_key();
        let e = reqwest::Client::new().get(&url).send().await.unwrap_err();
        assert!(e.to_string().contains("SECRETKEY"), "precondition: {e}");
        let text = redact_error(e).to_string();
        assert!(!text.contains("SECRETKEY"), "{text}");
        assert!(text.contains("127.0.0.1"), "{text}");
        assert!(text.contains("key=REDACTED"), "{text}");
    }
}
