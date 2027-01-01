//! Update checker trait and remote implementation.
//!
//! Provides [`UpdateChecker`] as the abstraction for version checking,
//! and [`RemoteUpdateChecker`] as the production implementation that
//! fetches `version.json` via HTTP with a 24-hour disk cache.

use std::path::PathBuf;

use thiserror::Error;

use super::{UpdateInfo, VersionManifest};

/// Errors that can occur during update checking.
#[derive(Debug, Error)]
pub enum UpdateError {
    /// Failed to parse a version string.
    #[error("Failed to parse version '{0}': {1}")]
    VersionParse(String, #[source] semver::Error),

    /// HTTP request failed.
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    /// Failed to read or write cache file.
    #[error("Cache I/O error: {0}")]
    CacheIo(#[from] std::io::Error),

    /// Failed to parse JSON (manifest or cache).
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Abstraction for version update checking.
///
/// Implementations may fetch from a remote URL, read from cache,
/// or return fixed values for testing.
pub trait UpdateChecker: Send + Sync {
    /// Check whether a newer version is available.
    ///
    /// Returns `Ok(Some(info))` if an update exists, `Ok(None)` if up-to-date,
    /// or `Err` on failure.
    fn check(&self, current_version: &str) -> Result<Option<UpdateInfo>, UpdateError>;
}

/// Production update checker that fetches `version.json` from a remote URL.
///
/// Implements a 24-hour disk cache at `paths::version_check_file()`, in the
/// state directory, to avoid unnecessary network requests on every startup.
/// `check` blocks (an HTTP request with a 10 s timeout when the cache is
/// stale), so callers run it in the background.
pub struct RemoteUpdateChecker {
    url: String,
    cache_path: PathBuf,
}

impl Default for RemoteUpdateChecker {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteUpdateChecker {
    /// Default URL for the version manifest.
    pub const DEFAULT_URL: &str = "https://github.com/samsoir/xearthlayer/raw/main/version.json";

    /// Cache validity duration (24 hours).
    const CACHE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

    /// Create a new checker with the default URL and cache path.
    pub fn new() -> Self {
        let cache_path = crate::paths::version_check_file();
        Self {
            url: Self::DEFAULT_URL.to_string(),
            cache_path,
        }
    }

    /// Create a checker with custom URL and cache path (for testing).
    pub fn with_url_and_cache(url: String, cache_path: PathBuf) -> Self {
        Self { url, cache_path }
    }

    /// Try to load a cached manifest that is still fresh (< 24h old).
    fn load_cached(&self) -> Option<VersionManifest> {
        let age = std::fs::metadata(&self.cache_path)
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok());
        let contents = std::fs::read_to_string(&self.cache_path).ok();
        usable_cache(age, contents.as_deref())
    }

    /// Save a manifest to the disk cache.
    fn save_cache(&self, manifest: &VersionManifest) {
        if let Some(parent) = self.cache_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let json = match serde_json::to_string_pretty(manifest) {
            Ok(j) => j,
            Err(_) => return,
        };
        let _ = std::fs::write(&self.cache_path, json);
    }

    /// Fetch the version manifest from the remote URL.
    fn fetch_remote(&self) -> Result<VersionManifest, UpdateError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .user_agent(format!("XEarthLayer/{}", crate::VERSION))
            .build()?;

        let response = client.get(&self.url).send()?;
        let body = response.text()?;
        let manifest: VersionManifest = serde_json::from_str(&body)?;
        Ok(manifest)
    }
}

impl RemoteUpdateChecker {
    /// The check with its fetch given: a usable cache answers, anything
    /// else calls `fetch` and caches what it returns.
    fn check_with(
        &self,
        current_version: &str,
        fetch: impl FnOnce() -> Result<VersionManifest, UpdateError>,
    ) -> Result<Option<UpdateInfo>, UpdateError> {
        // Try cache first
        if let Some(cached) = self.load_cached() {
            return cached.check_update(current_version);
        }

        // Fetch from remote
        let manifest = fetch()?;
        self.save_cache(&manifest);
        manifest.check_update(current_version)
    }
}

impl UpdateChecker for RemoteUpdateChecker {
    fn check(&self, current_version: &str) -> Result<Option<UpdateInfo>, UpdateError> {
        self.check_with(current_version, || self.fetch_remote())
    }
}

/// The cache rule: a manifest is used when the file's age is known and at
/// most [`RemoteUpdateChecker::CACHE_MAX_AGE`], and its contents parse.
fn usable_cache(
    age: Option<std::time::Duration>,
    contents: Option<&str>,
) -> Option<VersionManifest> {
    if age? > RemoteUpdateChecker::CACHE_MAX_AGE {
        return None;
    }
    serde_json::from_str(contents?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    // =========================================================================
    // Mock UpdateChecker for trait verification
    // =========================================================================

    struct MockUpdateChecker {
        result: Result<Option<UpdateInfo>, String>,
    }

    impl MockUpdateChecker {
        fn update_available(info: UpdateInfo) -> Self {
            Self {
                result: Ok(Some(info)),
            }
        }

        fn up_to_date() -> Self {
            Self { result: Ok(None) }
        }
    }

    impl UpdateChecker for MockUpdateChecker {
        fn check(&self, _current_version: &str) -> Result<Option<UpdateInfo>, UpdateError> {
            match &self.result {
                Ok(info) => Ok(info.clone()),
                Err(msg) => Err(UpdateError::VersionParse(
                    msg.clone(),
                    semver::Version::parse("bad").unwrap_err(),
                )),
            }
        }
    }

    #[test]
    fn test_mock_checker_returns_update() {
        let info = UpdateInfo {
            current: semver::Version::new(0, 4, 1),
            latest: semver::Version::new(0, 5, 0),
            homepage: "https://xearthlayer.app".to_string(),
        };
        let checker = MockUpdateChecker::update_available(info);
        let result = checker.check("0.4.1").unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().latest, semver::Version::new(0, 5, 0));
    }

    #[test]
    fn test_mock_checker_returns_up_to_date() {
        let checker = MockUpdateChecker::up_to_date();
        let result = checker.check("0.4.1").unwrap();
        assert!(result.is_none());
    }

    // =========================================================================
    // Cache behavior
    // =========================================================================

    fn create_cache_file(dir: &TempDir, manifest: &VersionManifest) -> PathBuf {
        let cache_path = dir.path().join("version_check.json");
        let json = serde_json::to_string_pretty(manifest).unwrap();
        let mut file = std::fs::File::create(&cache_path).unwrap();
        file.write_all(json.as_bytes()).unwrap();
        cache_path
    }

    #[test]
    fn test_fresh_cache_is_used() {
        let dir = TempDir::new().unwrap();
        let manifest = VersionManifest {
            version: "0.5.0".to_string(),
            tag: "v0.5.0".to_string(),
            homepage: "https://xearthlayer.app".to_string(),
        };
        let cache_path = create_cache_file(&dir, &manifest);

        let checker = RemoteUpdateChecker::with_url_and_cache(
            "unused://version.json".to_string(),
            cache_path,
        );

        // Should use cache (not hit network) and find an update
        let result = checker.check("0.4.1").unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().latest, semver::Version::new(0, 5, 0));
    }

    // The cache rule on its own: age and contents in, manifest out.

    const MANIFEST_JSON: &str =
        r#"{"version":"0.5.0","tag":"v0.5.0","homepage":"https://xearthlayer.app"}"#;

    fn hours(h: u64) -> std::time::Duration {
        std::time::Duration::from_secs(h * 3600)
    }

    fn manifest() -> VersionManifest {
        VersionManifest {
            version: "0.5.0".to_string(),
            tag: "v0.5.0".to_string(),
            homepage: "https://xearthlayer.app".to_string(),
        }
    }

    #[test]
    fn a_cache_older_than_a_day_is_not_used() {
        assert!(usable_cache(Some(hours(25)), Some(MANIFEST_JSON)).is_none());
    }

    #[test]
    fn a_cache_that_is_not_json_is_not_used() {
        assert!(usable_cache(Some(hours(1)), Some("not valid json")).is_none());
    }

    #[test]
    fn a_missing_cache_or_age_is_not_used() {
        assert!(usable_cache(None, None).is_none());
        assert!(usable_cache(Some(hours(1)), None).is_none());
        assert!(usable_cache(None, Some(MANIFEST_JSON)).is_none());
    }

    #[test]
    fn a_fresh_readable_cache_is_used_up_to_a_day() {
        let cached = usable_cache(Some(hours(1)), Some(MANIFEST_JSON)).unwrap();
        assert_eq!(cached.version, "0.5.0");
        assert!(usable_cache(Some(hours(24)), Some(MANIFEST_JSON)).is_some());
    }

    // The check: a usable cache answers, anything else fetches (and the
    // fetch is the test's own closure, so nothing leaves the process).

    fn checker_at(cache_path: PathBuf) -> RemoteUpdateChecker {
        RemoteUpdateChecker::with_url_and_cache("unused://version.json".to_string(), cache_path)
    }

    fn fetch_counting(
        fetched: &mut u32,
    ) -> impl FnOnce() -> Result<VersionManifest, UpdateError> + '_ {
        move || {
            *fetched += 1;
            Ok(manifest())
        }
    }

    #[test]
    fn a_stale_cache_fetches() {
        let dir = TempDir::new().unwrap();
        let cache_path = create_cache_file(&dir, &manifest());
        let old_time = filetime::FileTime::from_unix_time(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
                - 25 * 3600,
            0,
        );
        filetime::set_file_mtime(&cache_path, old_time).unwrap();

        let mut fetched = 0;
        let result = checker_at(cache_path)
            .check_with("0.4.1", fetch_counting(&mut fetched))
            .unwrap();
        assert_eq!(fetched, 1);
        assert_eq!(result.unwrap().latest, semver::Version::new(0, 5, 0));
    }

    #[test]
    fn a_missing_cache_fetches_and_saves_the_answer() {
        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("nonexistent.json");
        let mut fetched = 0;
        let result = checker_at(cache_path.clone())
            .check_with("0.4.1", fetch_counting(&mut fetched))
            .unwrap();
        assert_eq!(fetched, 1);
        assert!(result.is_some());
        assert!(cache_path.exists(), "the fetched manifest is cached");
    }

    #[test]
    fn a_corrupt_cache_fetches() {
        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("version_check.json");
        std::fs::write(&cache_path, "not valid json").unwrap();
        let mut fetched = 0;
        checker_at(cache_path)
            .check_with("0.4.1", fetch_counting(&mut fetched))
            .unwrap();
        assert_eq!(fetched, 1);
    }

    #[test]
    fn a_fresh_cache_answers_without_fetching() {
        let dir = TempDir::new().unwrap();
        let cache_path = create_cache_file(&dir, &manifest());
        let mut fetched = 0;
        let result = checker_at(cache_path)
            .check_with("0.4.1", fetch_counting(&mut fetched))
            .unwrap();
        assert_eq!(fetched, 0);
        assert!(result.is_some());
    }

    #[test]
    fn a_failed_fetch_is_the_checks_error() {
        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("nonexistent.json");
        let result = checker_at(cache_path.clone()).check_with("0.4.1", || {
            Err(UpdateError::CacheIo(std::io::Error::other("fetch failed")))
        });
        assert!(matches!(result, Err(UpdateError::CacheIo(_))));
        assert!(!cache_path.exists(), "nothing cached on failure");
    }

    #[test]
    fn test_save_cache_creates_file() {
        let dir = TempDir::new().unwrap();
        let cache_path = dir.path().join("subdir").join("version_check.json");

        let checker = RemoteUpdateChecker::with_url_and_cache(
            "unused://version.json".to_string(),
            cache_path.clone(),
        );

        let manifest = VersionManifest {
            version: "0.5.0".to_string(),
            tag: "v0.5.0".to_string(),
            homepage: "https://xearthlayer.app".to_string(),
        };

        checker.save_cache(&manifest);
        assert!(cache_path.exists());

        let contents = std::fs::read_to_string(&cache_path).unwrap();
        let loaded: VersionManifest = serde_json::from_str(&contents).unwrap();
        assert_eq!(loaded.version, "0.5.0");
    }
}
