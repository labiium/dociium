//! Fetcher module for downloading and managing Rust crate data

use anyhow::{anyhow, Context, Result};
use crates_io_api::{AsyncClient, CratesQuery, Sort};
use flate2::read::GzDecoder;
use governor::{Quota, RateLimiter};
use lru::LruCache;
use reqwest::Client;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use std::fmt;
use std::num::{NonZeroU32, NonZeroUsize};
use std::time::{Duration, Instant};
use tar::Archive;
use tempfile::TempDir;
use tokio::sync::Mutex;
use tracing::{debug, info, instrument, warn};

use crate::doc_engine::types::{CrateInfo, CrateSearchResult, DependencyInfo, VersionInfo};

/// Rate limiter for crates.io API calls (10 requests per second)
type ApiRateLimiter = RateLimiter<
    governor::state::direct::NotKeyed,
    governor::state::InMemoryState,
    governor::clock::QuantaClock,
>;

/// Fetcher handles downloading crates and metadata from crates.io
pub struct Fetcher {
    client: AsyncClient,
    http_client: Client,
    rate_limiter: ApiRateLimiter,
    crate_search_cache: Mutex<LruCache<String, (Instant, Vec<CrateSearchResult>)>>,
}

impl fmt::Debug for Fetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fetcher").finish()
    }
}

impl Fetcher {
    /// Create a new fetcher instance.
    ///
    /// # Errors
    /// Returns an error if either HTTP client cannot be initialized.
    pub fn new() -> Result<Self> {
        let client = AsyncClient::new(
            "rdocs-mcp (https://github.com/example/rdocs-mcp)",
            Duration::from_secs(10), // Reduced from 30s to 10s
        )
        .context("Failed to create crates.io client")?;

        let http_client = Client::builder()
            .timeout(Duration::from_secs(30)) // Reduced from 120s to 30s
            .gzip(true)
            .build()
            .context("Failed to create HTTP client")?;

        // Rate limit: 10 requests per second
        let requests_per_second =
            NonZeroU32::new(10).ok_or_else(|| anyhow!("rate limit must be nonzero"))?;
        let rate_limiter = RateLimiter::direct(Quota::per_second(requests_per_second));

        let search_capacity =
            NonZeroUsize::new(128).ok_or_else(|| anyhow!("search cache must be nonempty"))?;

        Ok(Self {
            client,
            http_client,
            rate_limiter,
            crate_search_cache: Mutex::new(LruCache::new(search_capacity)),
        })
    }

    /// Search for crates on crates.io
    #[instrument(skip(self), fields(query = %query, limit = %limit))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn search_crates(&self, query: &str, limit: u32) -> Result<Vec<CrateSearchResult>> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let bounded_limit = limit.min(100);
        let cache_key = format!("{}|{bounded_limit}", query.trim().to_ascii_lowercase());
        {
            let mut cache = self.crate_search_cache.lock().await;
            if let Some((inserted, results)) = cache.get(&cache_key) {
                if inserted.elapsed() <= Duration::from_secs(5 * 60) {
                    return Ok(results.clone());
                }
                cache.pop(&cache_key);
            }
        }

        // Wait for rate limit
        self.rate_limiter.until_ready().await;

        debug!("Searching crates.io for: {} (limit: {})", query, limit);

        let crates_query = CratesQuery::builder()
            .search(query)
            .sort(Sort::Relevance)
            .page_size(u64::from(bounded_limit));

        let response = self
            .client
            .crates(crates_query.build())
            .await
            .context("Failed to search crates")?;

        let mut results = Vec::new();
        for crate_data in response.crates {
            results.push(CrateSearchResult {
                name: crate_data.name,
                latest_version: crate_data.max_version,
                description: crate_data.description,
                downloads: crate_data.downloads,
                repository: crate_data.repository,
                documentation: crate_data.documentation,
                homepage: crate_data.homepage,
                keywords: crate_data.keywords.unwrap_or_default(),
                categories: crate_data.categories.unwrap_or_default(),
                created_at: Some(crate_data.created_at.to_rfc3339()),
                updated_at: Some(crate_data.updated_at.to_rfc3339()),
            });
        }

        info!("Found {} crates for query: {}", results.len(), query);
        self.crate_search_cache
            .lock()
            .await
            .put(cache_key, (Instant::now(), results.clone()));
        Ok(results)
    }

    /// Get detailed information about a specific crate
    #[instrument(skip(self), fields(name = %name))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn crate_info(&self, name: &str) -> Result<CrateInfo> {
        // Wait for rate limit
        self.rate_limiter.until_ready().await;

        debug!("Fetching crate info for: {}", name);

        let response = tokio::time::timeout(Duration::from_secs(15), self.client.get_crate(name))
            .await
            .context("Timeout getting crate info")?
            .with_context(|| format!("Failed to get crate info for: {name}"))?;

        let crate_data = response.crate_data;
        let versions = response.versions;

        // Get version information
        let mut version_info = Vec::new();
        for version in &versions {
            version_info.push(VersionInfo {
                version: version.num.clone(),
                downloads: version.downloads,
                yanked: version.yanked,
                created_at: Some(version.created_at.to_rfc3339()),
            });
        }

        // Sort versions by semver (latest first)
        version_info.sort_by(|a, b| {
            let ver_a = Version::parse(&a.version).unwrap_or_else(|_| Version::new(0, 0, 0));
            let ver_b = Version::parse(&b.version).unwrap_or_else(|_| Version::new(0, 0, 0));
            ver_b.cmp(&ver_a)
        });

        // Get dependencies for the latest version with timeout
        let mut dependencies = Vec::new();
        if let Some(latest_version) = versions.first() {
            self.rate_limiter.until_ready().await;
            if let Ok(Ok(deps)) = tokio::time::timeout(
                Duration::from_secs(10),
                self.client.crate_dependencies(name, &latest_version.num),
            )
            .await
            {
                for dep in deps {
                    dependencies.push(DependencyInfo {
                        name: dep.crate_id,
                        version_req: dep.req,
                        kind: dep.kind,
                        optional: dep.optional,
                        default_features: dep.default_features,
                        features: dep.features,
                    });
                }
            }
        }

        let crate_info = CrateInfo {
            name: crate_data.name,
            latest_version: crate_data.max_version,
            description: crate_data.description,
            homepage: crate_data.homepage,
            repository: crate_data.repository,
            documentation: crate_data.documentation,
            license: None, // License is now only available on FullCrate, not Crate
            downloads: crate_data.downloads,
            recent_downloads: crate_data.recent_downloads,
            feature_flags: Vec::new(), // Feature flags extraction from Cargo.toml not yet implemented
            dependencies,
            keywords: crate_data.keywords.unwrap_or_default(),
            categories: crate_data.categories.unwrap_or_default(),
            versions: version_info,
            authors: Vec::new(), // Crate authors metadata not currently extracted in this lightweight path
            created_at: Some(crate_data.created_at.to_rfc3339()),
            updated_at: Some(crate_data.updated_at.to_rfc3339()),
        };

        info!("Retrieved crate info for: {}", name);
        Ok(crate_info)
    }

    /// Download and extract a crate to a temporary directory
    #[instrument(skip(self), fields(name = %name, version = %version))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn download_crate(&self, name: &str, version: &Version) -> Result<TempDir> {
        info!("Downloading crate: {}@{}", name, version);

        // Wait for rate limit
        self.rate_limiter.until_ready().await;

        // Get download URL
        let download_url = format!("https://crates.io/api/v1/crates/{name}/{version}/download");

        // Download the crate tarball
        let response = self
            .http_client
            .get(&download_url)
            .send()
            .await
            .with_context(|| format!("Failed to download crate {name}@{version}"))?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "Failed to download crate {}@{}: HTTP {}",
                name,
                version,
                response.status()
            ));
        }

        // Get the response bytes
        let bytes = response
            .bytes()
            .await
            .context("Failed to read crate download response")?;

        // Verify checksum if available
        // Checksum verification against crates.io expected value not implemented in this version

        // Create temporary directory
        let temp_dir = TempDir::new().context("Failed to create temporary directory")?;

        // Extract the tarball
        let gz_decoder = GzDecoder::new(bytes.as_ref());
        let mut archive = Archive::new(gz_decoder);

        archive
            .unpack(temp_dir.path())
            .with_context(|| format!("Failed to extract crate {name}@{version}"))?;

        info!(
            "Successfully downloaded and extracted crate: {}@{}",
            name, version
        );
        Ok(temp_dir)
    }

    /// Get the latest stable version of a crate (fast - no dependencies)
    #[instrument(skip(self), fields(name = %name))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn get_latest_version(&self, name: &str) -> Result<Version> {
        debug!("Getting latest version for: {}", name);
        let latest = self.get_latest_version_string(name).await?;
        let version =
            Version::parse(&latest).with_context(|| format!("Invalid version format: {latest}"))?;

        debug!("Latest version for {}: {}", name, version);
        Ok(version)
    }

    /// Get the latest version as a string (even faster - no semver parsing)
    #[instrument(skip(self), fields(name = %name))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn get_latest_version_string(&self, name: &str) -> Result<String> {
        debug!("Getting latest version string for: {}", name);

        // Wait for rate limit
        self.rate_limiter.until_ready().await;

        debug!("Fetching basic crate info for: {}", name);

        #[derive(Deserialize)]
        struct CrateMetadata {
            max_version: String,
        }

        #[derive(Deserialize)]
        struct CrateMetadataEnvelope {
            #[serde(rename = "crate")]
            crate_data: CrateMetadata,
        }

        let url = format!("https://crates.io/api/v1/crates/{name}");
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            self.http_client
                .get(url)
                .header(
                    reqwest::header::USER_AGENT,
                    "dociium/2.0 (https://github.com/lambdaclass/dociium)",
                )
                .send(),
        )
        .await
        .context("Timeout getting latest version string")?
        .with_context(|| format!("Failed to request crate info for: {name}"))?
        .error_for_status()
        .with_context(|| format!("Failed to get crate info for: {name}"))?
        .json::<CrateMetadataEnvelope>()
        .await
        .with_context(|| format!("Failed to decode crate info for: {name}"))?;

        debug!(
            "Latest version for {}: {}",
            name, response.crate_data.max_version
        );
        Ok(response.crate_data.max_version)
    }

    /// Check if a crate exists
    #[instrument(skip(self), fields(name = %name))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn crate_exists(&self, name: &str) -> Result<bool> {
        debug!("Checking if crate exists: {}", name);

        // Wait for rate limit
        self.rate_limiter.until_ready().await;

        match tokio::time::timeout(Duration::from_secs(10), self.client.get_crate(name)).await {
            Ok(Ok(_)) => {
                debug!("Crate exists: {}", name);
                Ok(true)
            }
            Ok(Err(crates_io_api::Error::NotFound(_))) => {
                debug!("Crate does not exist: {}", name);
                Ok(false)
            }
            Ok(Err(e)) => {
                warn!("Error checking crate existence for {}: {}", name, e);
                Err(e.into())
            }
            Err(_) => {
                warn!("Timeout checking crate existence for {}", name);
                Err(anyhow::anyhow!("Timeout checking crate existence"))
            }
        }
    }

    /// Get crate download statistics
    #[instrument(skip(self), fields(name = %name))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn get_crate_stats(&self, name: &str) -> Result<CrateDownloadStats> {
        debug!("Getting download stats for: {}", name);

        let crate_info = self.crate_info(name).await?;
        let stats = CrateDownloadStats {
            total_downloads: crate_info.downloads,
            recent_downloads: crate_info.recent_downloads,
        };

        debug!("Retrieved stats for {}: {:?}", name, stats);
        Ok(stats)
    }

    /// Verify downloaded crate against checksum
    #[instrument(skip(self, data), fields(name = %name, version = %version))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn verify_crate_checksum(
        &self,
        name: &str,
        version: &Version,
        data: &[u8],
    ) -> Result<bool> {
        // Expected checksum retrieval from crates.io API not yet implemented
        // For now, just compute the SHA256 hash
        let mut hasher = Sha256::new();
        hasher.update(data);
        let hash = hasher.finalize();

        debug!(
            "Computed SHA256 for {}@{}: {}",
            name,
            version,
            hex::encode(hash)
        );

        // Comparison with expected checksum omitted (placeholder returns true)
        Ok(true)
    }
}

/// Download statistics for a crate
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrateDownloadStats {
    pub total_downloads: u64,
    pub recent_downloads: Option<u64>,
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        reason = "test assertions intentionally fail fast"
    )]

    use super::*;

    #[test]
    fn test_fetcher_creation() {
        let _fetcher = Fetcher::new().unwrap();
        // Just test that we can create the fetcher without panicking
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_real_crate_exists() {
        let fetcher = Fetcher::new().unwrap();

        // Test with a crate that should exist
        let exists = fetcher.crate_exists("serde").await.unwrap();
        assert!(exists);

        // Test with a crate that should not exist
        let exists = fetcher
            .crate_exists("nonexistent-crate-rdocs-mcp-12345")
            .await
            .unwrap();
        assert!(!exists);
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_real_search_crates() {
        let fetcher = Fetcher::new().unwrap();
        let results = fetcher.search_crates("serde", 5).await.unwrap();

        assert!(!results.is_empty());
        assert!(results.len() <= 5);
        assert!(
            results.iter().any(|result| result.name.contains("serde")),
            "crates.io ranking is dynamic, but a serde query should return a related crate; got {:?}",
            results.iter().map(|result| &result.name).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_real_get_latest_version() {
        let fetcher = Fetcher::new().unwrap();
        let version = fetcher.get_latest_version("serde").await.unwrap();

        assert!(version.major >= 1);
        assert!(version.pre.is_empty()); // Should be a stable version
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_real_download_crate() {
        let fetcher = Fetcher::new().unwrap();
        let version = Version::parse("1.0.0").unwrap();
        let temp_dir = fetcher.download_crate("itoa", &version).await.unwrap();

        // Verify that files were created
        let extracted_files: Vec<_> = walkdir::WalkDir::new(temp_dir.path())
            .into_iter()
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_type().is_file())
            .collect();

        assert!(!extracted_files.is_empty());

        // Look for Cargo.toml
        let has_cargo_toml = extracted_files
            .iter()
            .any(|entry| entry.path().file_name().unwrap() == "Cargo.toml");
        assert!(has_cargo_toml);
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_real_crate_info() {
        let fetcher = Fetcher::new().unwrap();
        let info = fetcher.crate_info("serde").await.unwrap();

        assert_eq!(info.name, "serde");
        assert!(!info.latest_version.is_empty());
        assert!(info.downloads > 0);
        assert!(!info.versions.is_empty());
    }
}
