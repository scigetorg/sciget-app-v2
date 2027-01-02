//! Remote catalog fetcher (`domains.json`), 1-hour TTL cache, and atomic persistence.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use sciget_core::{Catalog, CatalogError};
use semver::Version;
use thiserror::Error;
use url::Url;

pub const DEFAULT_CATALOG_URL: &str = "https://apps-catalog.scigetorg.workers.dev/domains.json";
pub const CATALOG_TTL: Duration = Duration::from_secs(3600);
pub const MAX_CATALOG_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum CatalogStoreError {
    #[error("catalog URL must be https (or loopback http for tests): {0}")]
    InvalidUrl(String),
    #[error("network fetch failed: {0}")]
    Network(String),
    #[error("catalog payload exceeded {MAX_CATALOG_BYTES} bytes")]
    TooLarge,
    #[error("catalog validation failed: {0}")]
    InvalidCatalog(#[from] CatalogError),
    #[error("disk cache I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSource {
    RemoteFresh,
    DiskCache,
    BundledFallback,
}

#[derive(Debug, Clone)]
pub struct LoadedCatalog {
    pub catalog: Catalog,
    pub source: CatalogSource,
}

#[derive(Debug, Clone)]
pub struct CatalogStore {
    pub remote_url: String,
    pub cache_file: PathBuf,
    pub ttl: Duration,
}

impl CatalogStore {
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            remote_url: DEFAULT_CATALOG_URL.to_owned(),
            cache_file: cache_dir.into().join("domains.cache.json"),
            ttl: CATALOG_TTL,
        }
    }

    /// Loads immediately from disk cache if valid, otherwise bundled snapshot.
    pub fn load_startup(&self, bundled_json: &str, app_version: &Version) -> LoadedCatalog {
        let bundled = Catalog::parse_domains_json(bundled_json, app_version, None)
            .expect("bundled domains.json must always be valid");

        if let Ok(raw) = fs::read_to_string(&self.cache_file)
            && let Ok(cached) = Catalog::parse_domains_json(&raw, app_version, Some(&bundled))
        {
            return LoadedCatalog {
                catalog: cached,
                source: CatalogSource::DiskCache,
            };
        }

        LoadedCatalog {
            catalog: bundled,
            source: CatalogSource::BundledFallback,
        }
    }

    pub fn is_cache_fresh(&self) -> bool {
        let Ok(meta) = fs::metadata(&self.cache_file) else {
            return false;
        };
        let Ok(modified) = meta.modified() else {
            return false;
        };
        SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age < self.ttl)
    }

    /// Fetches, validates, and atomically writes a fresh `domains.json` snapshot.
    pub fn refresh(
        &self,
        app_version: &Version,
        fallback: &Catalog,
    ) -> Result<LoadedCatalog, CatalogStoreError> {
        let is_loopback_http = validate_fetch_url(&self.remote_url)?;
        let agent = fetch_agent(is_loopback_http);
        let mut resp = agent
            .get(&self.remote_url)
            .call()
            .map_err(|e| CatalogStoreError::Network(e.to_string()))?;

        let mut buf = Vec::new();
        resp.body_mut()
            .as_reader()
            .take((MAX_CATALOG_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| CatalogStoreError::Network(e.to_string()))?;
        if buf.len() > MAX_CATALOG_BYTES {
            return Err(CatalogStoreError::TooLarge);
        }
        let raw =
            String::from_utf8(buf).map_err(|e| CatalogStoreError::Network(e.to_string()))?;

        let catalog = Catalog::parse_domains_json(&raw, app_version, Some(fallback))?;
        atomic_write(&self.cache_file, raw.as_bytes())?;

        Ok(LoadedCatalog {
            catalog,
            source: CatalogSource::RemoteFresh,
        })
    }
}

/// Builds the agent for small metadata downloads. Unless the request itself is loopback HTTP,
/// every hop of a redirect chain must use HTTPS.
pub(crate) fn fetch_agent(is_loopback_http: bool) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .https_only(!is_loopback_http)
        .max_redirects(5)
        .timeout_global(Some(Duration::from_secs(10)))
        .build();
    ureq::Agent::new_with_config(config)
}

/// Returns whether an accepted URL is loopback HTTP rather than HTTPS.
fn validate_fetch_url(raw: &str) -> Result<bool, CatalogStoreError> {
    let u = Url::parse(raw).map_err(|_| CatalogStoreError::InvalidUrl(raw.to_owned()))?;
    match u.scheme() {
        "https" => Ok(false),
        "http" if matches!(u.host_str(), Some("127.0.0.1" | "localhost")) => Ok(true),
        _ => Err(CatalogStoreError::InvalidUrl(raw.to_owned())),
    }
}

/// Writes bytes to a sibling temporary file and atomically renames into place.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use crate::BUNDLED_DOMAINS_JSON;

    #[test]
    fn plain_http_is_limited_to_loopback_requests() {
        assert!(!validate_fetch_url(DEFAULT_CATALOG_URL).unwrap());
        assert!(validate_fetch_url("http://127.0.0.1:8080/domains.json").unwrap());
        assert!(validate_fetch_url("http://example.org/domains.json").is_err());

        // The agent used for HTTPS requests refuses plain HTTP before connecting.
        assert!(matches!(
            fetch_agent(false).get("http://127.0.0.1:9/").call(),
            Err(ureq::Error::RequireHttpsOnly(_))
        ));
    }

    #[test]
    fn fetches_validates_and_atomically_caches_catalog() {
        let dir = std::env::temp_dir().join(format!("sciget-cat-{}", uuid::Uuid::new_v4()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let payload = BUNDLED_DOMAINS_JSON.to_owned();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = sock.read(&mut req);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });

        let mut store = CatalogStore::new(&dir);
        store.remote_url = format!("http://127.0.0.1:{port}/domains.json");

        let startup = store.load_startup(BUNDLED_DOMAINS_JSON, &Version::new(2, 2, 0));
        assert_eq!(startup.source, CatalogSource::BundledFallback);

        let refreshed = store
            .refresh(&Version::new(2, 2, 0), &startup.catalog)
            .unwrap();
        assert_eq!(refreshed.source, CatalogSource::RemoteFresh);
        assert!(store.is_cache_fresh());

        // Subsequent startup reads from disk cache cleanly.
        let reloaded = store.load_startup(BUNDLED_DOMAINS_JSON, &Version::new(2, 2, 0));
        assert_eq!(reloaded.source, CatalogSource::DiskCache);

        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
