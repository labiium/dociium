//! Cache module for storing and retrieving crate documentation

use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::io::{Read, Write};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tracing::{debug, info};

use super::CrateDocumentation;
use crate::doc_engine::types::{
    CacheConfig, CacheOperation, CacheOperationResult, CacheStatistics, CrateCacheEntry,
    ItemCacheEntry, ItemDoc, SearchIndexData, SourceSnippet,
};

// Removed unused import

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "cache hit-rate metrics are intentionally approximate floating-point values"
)]
fn approximate_ratio(numerator: u64, denominator: u64) -> f64 {
    numerator as f64 / denominator as f64
}

/// Enhanced cache for storing crate documentation and metadata with item-level caching
#[derive(Debug)]
pub struct Cache {
    root: PathBuf,
    documents: Arc<Mutex<HashMap<String, CachedItem>>>,
    items: Arc<Mutex<HashMap<String, ItemCacheEntry>>>,
    sources: Arc<Mutex<HashMap<String, SourceCacheEntry>>>,
    crates: Arc<Mutex<HashMap<String, CrateCacheEntry>>>,
    config: CacheConfig,
    stats: Arc<Mutex<InternalCacheStats>>,
}

/// Internal cache statistics
#[derive(Debug, Default)]
struct InternalCacheStats {
    hits: u64,
    misses: u64,
    writes: u64,
    evictions: u64,
    total_requests: u64,
}

/// In-memory cached item
#[derive(Debug, Clone)]
struct CachedItem {
    data: Vec<u8>,
    last_accessed: SystemTime,
    size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceCacheEntry {
    snippet: SourceSnippet,
    cached_at: SystemTime,
}

/// Serializable cache entry
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    data: Vec<u8>,
    created_at: u64,
    last_accessed: u64,
    size: usize,
    version: String,
    checksum: String,
    metadata: HashMap<String, String>,
}

impl Cache {
    /// Create a new cache instance with default configuration
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn new(cache_dir: impl AsRef<Path>) -> Result<Self> {
        Self::with_config(cache_dir, CacheConfig::default())
    }

    /// Create a new cache instance with custom configuration
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn with_config(cache_dir: impl AsRef<Path>, config: CacheConfig) -> Result<Self> {
        let cache_dir = cache_dir.as_ref().to_path_buf();
        fs::create_dir_all(&cache_dir)?;

        // Create subdirectories for different cache types
        fs::create_dir_all(cache_dir.join("items"))?;
        fs::create_dir_all(cache_dir.join("sources"))?;
        fs::create_dir_all(cache_dir.join("crates"))?;
        fs::create_dir_all(cache_dir.join("indexes"))?;

        let memory_cache = Arc::new(Mutex::new(HashMap::new()));
        let item_cache = Arc::new(Mutex::new(HashMap::new()));
        let source_cache = Arc::new(Mutex::new(HashMap::new()));
        let crate_cache = Arc::new(Mutex::new(HashMap::new()));
        let stats = Arc::new(Mutex::new(InternalCacheStats::default()));

        Ok(Self {
            root: cache_dir,
            documents: memory_cache,
            items: item_cache,
            sources: source_cache,
            crates: crate_cache,
            config,
            stats,
        })
    }

    /// Store crate documentation in cache
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn store_crate_docs(&self, key: &str, docs: &CrateDocumentation) -> Result<()> {
        let serialized =
            bincode::serialize(docs).context("Failed to serialize crate documentation")?;

        let compressed = self.compress_data(&serialized)?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let entry = CacheEntry {
            data: compressed,
            created_at: now,
            last_accessed: now,
            size: serialized.len(),
            version: "1.0".to_string(),
            checksum: format!("{:x}", sha2::Sha256::digest(&serialized)),
            metadata: HashMap::new(),
        };

        // Store to disk
        let file_path = self.root.join(format!("{key}.cache"));
        let entry_bytes = bincode::serialize(&entry).context("Failed to serialize cache entry")?;
        fs::write(&file_path, entry_bytes)?;

        // Store in memory cache
        {
            let mut cache = self
                .documents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            // Evict old entries if needed
            if cache.len() >= self.config.max_memory_entries {
                Self::evict_lru_entries(&mut cache, self.config.max_memory_entries / 4);
            }

            cache.insert(
                key.to_string(),
                CachedItem {
                    data: serialized.clone(),
                    last_accessed: SystemTime::now(),
                    size: serialized.len(),
                },
            );
        }

        debug!("Stored crate documentation for: {}", key);
        self.increment_stat("puts");
        Ok(())
    }

    /// Retrieve crate documentation from cache
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn get_crate_docs(&self, key: &str) -> Result<Option<CrateDocumentation>> {
        // Check memory cache first
        {
            let mut cache = self
                .documents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(item) = cache.get_mut(key) {
                item.last_accessed = SystemTime::now();
                let docs: CrateDocumentation = bincode::deserialize(&item.data)
                    .context("Failed to deserialize cached documentation")?;
                debug!("Cache hit (memory) for: {}", key);
                self.increment_stat("hits");
                return Ok(Some(docs));
            }
        }

        // Check disk cache
        let file_path = self.root.join(format!("{key}.cache"));
        if file_path.exists() {
            let entry_bytes = fs::read(&file_path)?;
            let mut entry: CacheEntry =
                bincode::deserialize(&entry_bytes).context("Failed to deserialize cache entry")?;

            let decompressed = self.decompress_data(&entry.data)?;
            let docs: CrateDocumentation = bincode::deserialize(&decompressed)
                .context("Failed to deserialize cached documentation")?;

            // Update last accessed time
            entry.last_accessed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();

            let updated_entry_bytes =
                bincode::serialize(&entry).context("Failed to serialize updated cache entry")?;
            fs::write(&file_path, updated_entry_bytes)?;

            // Add to memory cache
            {
                let mut cache = self
                    .documents
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.insert(
                    key.to_string(),
                    CachedItem {
                        data: decompressed.clone(),
                        last_accessed: SystemTime::now(),
                        size: decompressed.len(),
                    },
                );
            }

            debug!("Cache hit (disk) for: {}", key);
            self.increment_stat("hits");
            return Ok(Some(docs));
        }

        debug!("Cache miss for: {}", key);
        self.increment_stat("misses");
        Ok(None)
    }

    /// Store generic data in cache
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn store_data(&self, category: &str, key: &str, data: &[u8]) -> Result<()> {
        let compressed = self.compress_data(data)?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let entry = CacheEntry {
            data: compressed,
            created_at: now,
            last_accessed: now,
            size: data.len(),
            version: "1.0".to_string(),
            checksum: format!("{:x}", sha2::Sha256::digest(data)),
            metadata: HashMap::new(),
        };

        let entry_bytes = bincode::serialize(&entry).context("Failed to serialize cache entry")?;

        let file_path = self.root.join(format!("{category}_{key}.cache"));
        fs::write(&file_path, entry_bytes)?;

        debug!("Stored data for: {}:{}", category, key);
        self.increment_stat("puts");
        Ok(())
    }

    /// Retrieve generic data from cache
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn get_data(&self, category: &str, key: &str) -> Result<Option<Vec<u8>>> {
        let file_path = self.root.join(format!("{category}_{key}.cache"));

        if file_path.exists() {
            let entry_bytes = fs::read(&file_path)?;
            let mut entry: CacheEntry =
                bincode::deserialize(&entry_bytes).context("Failed to deserialize cache entry")?;

            let decompressed = self.decompress_data(&entry.data)?;

            // Update last accessed time
            entry.last_accessed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();

            let updated_entry_bytes =
                bincode::serialize(&entry).context("Failed to serialize updated cache entry")?;
            fs::write(&file_path, updated_entry_bytes)?;

            debug!("Retrieved data for: {}:{}", category, key);
            self.increment_stat("hits");
            return Ok(Some(decompressed));
        }

        debug!("Data not found for: {}:{}", category, key);
        self.increment_stat("misses");
        Ok(None)
    }

    /// Remove an entry from cache
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn remove(&self, category: &str, key: &str) -> Result<bool> {
        // Remove from memory cache
        {
            let mut cache = self
                .documents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.remove(key);
        }

        // Remove from disk cache
        let file_path = self.root.join(format!("{category}_{key}.cache"));
        let existed = file_path.exists();
        if existed {
            fs::remove_file(&file_path)?;
            debug!("Removed cache entry: {}:{}", category, key);
        }

        Ok(existed)
    }

    /// Clear all cache entries
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn clear(&self) -> Result<()> {
        // Clear memory cache
        {
            let mut cache = self
                .documents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.clear();
        }

        // Clear disk cache
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "cache") {
                fs::remove_file(path)?;
            }
        }

        info!("Cleared all cache entries");
        Ok(())
    }

    /// Get cache statistics (legacy call now delegates to enhanced stats).
    /// This preserves backward compatibility while ensuring callers
    /// receive fully instrumented metrics.
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn get_stats(&self) -> Result<CacheStatistics> {
        self.get_enhanced_stats()
    }

    /// Clean up expired entries
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn cleanup_expired(&self, max_age: Duration) -> Result<usize> {
        let cutoff = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(max_age.as_secs());

        let mut removed_count = 0_usize;

        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "cache") {
                if let Ok(entry_bytes) = fs::read(&path) {
                    if let Ok(cache_entry) = bincode::deserialize::<CacheEntry>(&entry_bytes) {
                        if cache_entry.last_accessed < cutoff {
                            fs::remove_file(&path)?;
                            removed_count = removed_count.saturating_add(1);
                        }
                    }
                }
            }
        }

        if removed_count > 0 {
            info!("Cleaned up {} expired cache entries", removed_count);
        }

        Ok(removed_count)
    }

    /// Compress data using gzip
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn compress_data(&self, data: &[u8]) -> Result<Vec<u8>> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data)?;
        let compressed = encoder.finish()?;
        Ok(compressed)
    }

    /// Compatibility alias for [`Self::compress_data`].
    ///
    /// # Errors
    /// Returns an error if gzip compression fails.
    #[deprecated(note = "use compress_data")]
    pub fn _compress_data(&self, data: &[u8]) -> Result<Vec<u8>> {
        self.compress_data(data)
    }

    /// Decompress gzip-compressed data
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn decompress_data(&self, data: &[u8]) -> Result<Vec<u8>> {
        let mut decoder = GzDecoder::new(data);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out)?;
        Ok(out)
    }

    /// Compatibility alias for [`Self::decompress_data`].
    ///
    /// # Errors
    /// Returns an error if gzip decompression fails.
    #[deprecated(note = "use decompress_data")]
    pub fn _decompress_data(&self, data: &[u8]) -> Result<Vec<u8>> {
        self.decompress_data(data)
    }

    /// Evict LRU entries from memory cache
    fn evict_lru_entries(cache: &mut HashMap<String, CachedItem>, count: usize) {
        let mut entries: Vec<_> = cache
            .iter()
            .map(|(k, v)| (k.clone(), v.last_accessed))
            .collect();
        entries.sort_by_key(|(_, last_accessed)| *last_accessed);

        for (key, _) in entries.into_iter().take(count) {
            cache.remove(&key);
        }

        debug!("Evicted {} entries from memory cache", count);
    }

    /// Store individual item documentation in cache
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn store_item_doc(
        &self,
        crate_name: &str,
        version: &str,
        item_path: &str,
        item_doc: &ItemDoc,
    ) -> Result<()> {
        let cache_key = format!("{crate_name}@{version}::{item_path}");

        let entry = ItemCacheEntry {
            item_doc: item_doc.clone(),
            cached_at: SystemTime::now(),
            version: version.to_string(),
            etag: None,
        };

        // Store in memory cache
        {
            let mut cache = self
                .items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            // Evict old entries if needed
            if cache.len() >= self.config.max_memory_entries {
                self.evict_item_cache_entries(&mut cache, self.config.max_memory_entries / 4);
            }

            cache.insert(cache_key.clone(), entry.clone());
        }

        // Store to disk
        let file_path = self
            .root
            .join("items")
            .join(format!("{}.item", self.sanitize_filename(&cache_key)));
        let serialized = bincode::serialize(&entry)?;
        let compressed = if self.config.enable_compression {
            self.compress_data(&serialized)?
        } else {
            serialized
        };

        fs::write(&file_path, compressed)?;

        debug!("Stored item documentation for: {}", cache_key);
        self.increment_stat("puts");
        Ok(())
    }

    /// Retrieve individual item documentation from cache
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn get_item_doc(
        &self,
        crate_name: &str,
        version: &str,
        item_path: &str,
    ) -> Result<Option<ItemDoc>> {
        let cache_key = format!("{crate_name}@{version}::{item_path}");

        // Check memory cache first
        {
            let cache = self
                .items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = cache.get(&cache_key) {
                debug!("Item cache hit (memory) for: {}", cache_key);
                self.increment_stat("hits");
                return Ok(Some(entry.item_doc.clone()));
            }
        }

        // Check disk cache
        let file_path = self
            .root
            .join("items")
            .join(format!("{}.item", self.sanitize_filename(&cache_key)));
        if file_path.exists() {
            let compressed = fs::read(&file_path)?;
            let serialized = if self.config.enable_compression {
                self.decompress_data(&compressed)?
            } else {
                compressed
            };

            if let Ok(entry) = bincode::deserialize::<ItemCacheEntry>(&serialized) {
                // Add to memory cache
                {
                    let mut cache = self
                        .items
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    cache.insert(cache_key.clone(), entry.clone());
                }

                debug!("Item cache hit (disk) for: {}", cache_key);
                self.increment_stat("hits");
                return Ok(Some(entry.item_doc));
            }
        }

        debug!("Item cache miss for: {}", cache_key);
        self.increment_stat("misses");
        Ok(None)
    }

    /// Store a rendered docs.rs source snippet.
    ///
    /// The identity includes the crate resource, exact resolved version, item
    /// path, and requested context. Source entries use their own bounded cache
    /// namespace so they participate in normal clear/cleanup operations without
    /// colliding with item documentation.
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn store_source_snippet(
        &self,
        crate_name: &str,
        version: &str,
        item_path: &str,
        context_lines: u32,
        snippet: &SourceSnippet,
    ) -> Result<()> {
        let cache_key = Self::source_cache_key(crate_name, version, item_path, context_lines);
        let entry = SourceCacheEntry {
            snippet: snippet.clone(),
            cached_at: SystemTime::now(),
        };

        {
            let mut cache = self
                .sources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let capacity = self.config.max_memory_entries.max(1);
            if cache.len() >= capacity && !cache.contains_key(&cache_key) {
                self.evict_source_cache_entries(&mut cache, (capacity / 4).max(1));
            }
            cache.insert(cache_key.clone(), entry.clone());
        }

        let serialized = bincode::serialize(&entry)?;
        let compressed = if self.config.enable_compression {
            self.compress_data(&serialized)?
        } else {
            serialized
        };
        let file_path = self.source_cache_path(crate_name, version, &cache_key);
        fs::write(&file_path, compressed)?;
        self.enforce_source_disk_bounds()?;

        debug!("Stored source snippet for: {}", cache_key);
        self.increment_stat("puts");
        Ok(())
    }

    /// Retrieve a rendered docs.rs source snippet if its versioned cache entry
    /// has not expired.
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn get_source_snippet(
        &self,
        crate_name: &str,
        version: &str,
        item_path: &str,
        context_lines: u32,
    ) -> Result<Option<SourceSnippet>> {
        let cache_key = Self::source_cache_key(crate_name, version, item_path, context_lines);

        {
            let mut cache = self
                .sources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = cache.get(&cache_key).cloned() {
                if self.cache_entry_is_expired(entry.cached_at) {
                    cache.remove(&cache_key);
                } else {
                    drop(cache);
                    debug!("Source cache hit (memory) for: {}", cache_key);
                    self.increment_stat("hits");
                    return Ok(Some(entry.snippet));
                }
            }
        }

        let file_path = self.source_cache_path(crate_name, version, &cache_key);
        if file_path.exists() {
            let compressed = fs::read(&file_path)?;
            let serialized = if self.config.enable_compression {
                self.decompress_data(&compressed)?
            } else {
                compressed
            };

            if let Ok(entry) = bincode::deserialize::<SourceCacheEntry>(&serialized) {
                if self.cache_entry_is_expired(entry.cached_at) {
                    fs::remove_file(&file_path)?;
                } else {
                    let mut cache = self
                        .sources
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let capacity = self.config.max_memory_entries.max(1);
                    if cache.len() >= capacity {
                        self.evict_source_cache_entries(&mut cache, (capacity / 4).max(1));
                    }
                    cache.insert(cache_key.clone(), entry.clone());
                    drop(cache);
                    debug!("Source cache hit (disk) for: {}", cache_key);
                    self.increment_stat("hits");
                    return Ok(Some(entry.snippet));
                }
            }
        }

        debug!("Source cache miss for: {}", cache_key);
        self.increment_stat("misses");
        Ok(None)
    }

    /// Store crate-level search index data
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn store_crate_index(
        &self,
        crate_name: &str,
        version: &str,
        search_data: &SearchIndexData,
    ) -> Result<()> {
        let cache_key = format!("{crate_name}@{version}");

        let entry = CrateCacheEntry {
            crate_name: crate_name.to_string(),
            version: version.to_string(),
            search_index_data: Some(search_data.clone()),
            cached_at: SystemTime::now(),
            last_verified: SystemTime::now(),
        };

        // Store in memory cache
        {
            let mut cache = self
                .crates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.insert(cache_key.clone(), entry.clone());
        }

        // Store to disk
        let file_path = self
            .root
            .join("crates")
            .join(format!("{}.crate", self.sanitize_filename(&cache_key)));
        let serialized = bincode::serialize(&entry)?;
        let compressed = if self.config.enable_compression {
            self.compress_data(&serialized)?
        } else {
            serialized
        };

        fs::write(&file_path, compressed)?;

        debug!("Stored crate index for: {}", cache_key);
        self.increment_stat("puts");
        Ok(())
    }

    /// Retrieve crate-level search index data
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn get_crate_index(
        &self,
        crate_name: &str,
        version: &str,
    ) -> Result<Option<SearchIndexData>> {
        let cache_key = format!("{crate_name}@{version}");

        // Check memory cache first
        {
            let cache = self
                .crates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = cache.get(&cache_key) {
                if let Some(ref search_data) = entry.search_index_data {
                    debug!("Crate cache hit (memory) for: {}", cache_key);
                    self.increment_stat("hits");
                    return Ok(Some(search_data.clone()));
                }
            }
        }

        // Check disk cache
        let file_path = self
            .root
            .join("crates")
            .join(format!("{}.crate", self.sanitize_filename(&cache_key)));
        if file_path.exists() {
            let compressed = fs::read(&file_path)?;
            let serialized = if self.config.enable_compression {
                self.decompress_data(&compressed)?
            } else {
                compressed
            };

            if let Ok(entry) = bincode::deserialize::<CrateCacheEntry>(&serialized) {
                // Add to memory cache
                {
                    let mut cache = self
                        .crates
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    cache.insert(cache_key.clone(), entry.clone());
                }

                debug!("Crate cache hit (disk) for: {}", cache_key);
                self.increment_stat("hits");
                if let Some(search_data) = entry.search_index_data {
                    return Ok(Some(search_data));
                }
            }
        }

        debug!("Crate cache miss for: {}", cache_key);
        self.increment_stat("misses");
        Ok(None)
    }

    /// Clear all cache entries
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn clear_all(&self) -> Result<CacheOperationResult> {
        let mut items_affected = 0_usize;
        let mut size_freed = 0u64;

        // Clear memory caches
        {
            let mut memory_cache = self
                .documents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            items_affected = items_affected.saturating_add(memory_cache.len());
            memory_cache.clear();
        }
        {
            let mut item_cache = self
                .items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            items_affected = items_affected.saturating_add(item_cache.len());
            item_cache.clear();
        }
        {
            let mut source_cache = self
                .sources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            items_affected = items_affected.saturating_add(source_cache.len());
            source_cache.clear();
        }
        {
            let mut crate_cache = self
                .crates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            items_affected = items_affected.saturating_add(crate_cache.len());
            crate_cache.clear();
        }

        // Clear disk cache
        for subdir in &["items", "sources", "crates", "indexes"] {
            let dir_path = self.root.join(subdir);
            if dir_path.exists() {
                for entry in fs::read_dir(&dir_path)? {
                    let entry = entry?;
                    let path = entry.path();
                    if path.is_file() {
                        if let Ok(metadata) = path.metadata() {
                            size_freed = size_freed.saturating_add(metadata.len());
                        }
                        fs::remove_file(path)?;
                        items_affected = items_affected.saturating_add(1);
                    }
                }
            }
        }

        // Clear legacy cache files
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "cache") {
                if let Ok(metadata) = path.metadata() {
                    size_freed = size_freed.saturating_add(metadata.len());
                }
                fs::remove_file(path)?;
                items_affected = items_affected.saturating_add(1);
            }
        }

        // Reset stats
        {
            let mut stats = self
                .stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *stats = InternalCacheStats::default();
        }

        info!(
            "Cleared all cache entries: {} items, {} bytes freed",
            items_affected, size_freed
        );

        Ok(CacheOperationResult {
            operation: CacheOperation::Clear,
            success: true,
            message: format!("Cleared {items_affected} items, freed {size_freed} bytes"),
            items_affected,
            size_freed_bytes: size_freed,
        })
    }

    /// Clear cache entries for a specific crate
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn clear_crate(&self, crate_name: &str) -> Result<CacheOperationResult> {
        let mut items_affected = 0_usize;
        let mut size_freed = 0u64;

        // Clear from memory caches
        {
            let mut item_cache = self
                .items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keys_to_remove: Vec<String> = item_cache
                .keys()
                .filter(|key| key.starts_with(&format!("{crate_name}@")))
                .cloned()
                .collect();

            for key in keys_to_remove {
                item_cache.remove(&key);
                items_affected = items_affected.saturating_add(1);
            }
            drop(item_cache);
        }

        {
            let mut source_cache = self
                .sources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keys_to_remove: Vec<String> = source_cache
                .keys()
                .filter(|key| key.starts_with(&format!("{crate_name}@")))
                .cloned()
                .collect();

            for key in keys_to_remove {
                source_cache.remove(&key);
                items_affected = items_affected.saturating_add(1);
            }
            drop(source_cache);
        }

        {
            let mut crate_cache = self
                .crates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keys_to_remove: Vec<String> = crate_cache
                .keys()
                .filter(|key| key.starts_with(&format!("{crate_name}@")))
                .cloned()
                .collect();

            for key in keys_to_remove {
                crate_cache.remove(&key);
                items_affected = items_affected.saturating_add(1);
            }
            drop(crate_cache);
        }

        // Clear from disk cache
        for subdir in &["items", "sources", "crates", "indexes"] {
            let dir_path = self.root.join(subdir);
            if dir_path.exists() {
                for entry in fs::read_dir(&dir_path)? {
                    let entry = entry?;
                    let path = entry.path();
                    if path.is_file() {
                        if let Some(filename) = path.file_name().and_then(|n| n.to_str()) {
                            if filename.starts_with(&format!("{crate_name}@")) {
                                if let Ok(metadata) = path.metadata() {
                                    size_freed = size_freed.saturating_add(metadata.len());
                                }
                                fs::remove_file(path)?;
                                items_affected = items_affected.saturating_add(1);
                            }
                        }
                    }
                }
            }
        }

        info!(
            "Cleared cache for crate {}: {} items, {} bytes freed",
            crate_name, items_affected, size_freed
        );

        Ok(CacheOperationResult {
            operation: CacheOperation::Delete,
            success: true,
            message: format!(
                "Cleared crate {crate_name} cache: {items_affected} items, {size_freed} bytes freed"
            ),
            items_affected,
            size_freed_bytes: size_freed,
        })
    }

    /// Get enhanced cache statistics
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn get_enhanced_stats(&self) -> Result<CacheStatistics> {
        let (memory_entries, memory_size, item_entries, source_entries, crate_entries) = {
            let memory_cache = self
                .documents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let item_cache = self
                .items
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let source_cache = self
                .sources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let crate_cache = self
                .crates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let memory_size = memory_cache
                .values()
                .map(|item| u64::try_from(item.size).unwrap_or(u64::MAX))
                .fold(0_u64, u64::saturating_add);

            (
                memory_cache.len(),
                memory_size,
                item_cache.len(),
                source_cache.len(),
                crate_cache.len(),
            )
        };

        // Calculate disk usage
        let disk_size = self.calculate_disk_usage()?;

        // Count disk entries
        let mut disk_entries = 0_usize;
        for subdir in &["items", "sources", "crates", "indexes"] {
            let dir_path = self.root.join(subdir);
            if dir_path.exists() {
                for entry in fs::read_dir(&dir_path)? {
                    if entry?.path().is_file() {
                        disk_entries = disk_entries.saturating_add(1);
                    }
                }
            }
        }

        let (hits, misses, writes, evictions, total_requests) = {
            let stats = self
                .stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                stats.hits,
                stats.misses,
                stats.writes,
                stats.evictions,
                stats.total_requests,
            )
        };

        let hit_rate = if total_requests > 0 {
            approximate_ratio(hits, total_requests)
        } else {
            0.0
        };

        let miss_rate = 1.0 - hit_rate;

        // Calculate oldest entry age
        let oldest_entry_age_hours = self.calculate_oldest_entry_age()?;

        Ok(CacheStatistics {
            hits,
            misses,
            writes,
            requests: total_requests,
            total_entries: memory_entries
                .saturating_add(item_entries)
                .saturating_add(source_entries)
                .saturating_add(crate_entries)
                .saturating_add(disk_entries),
            memory_entries: memory_entries
                .saturating_add(item_entries)
                .saturating_add(source_entries)
                .saturating_add(crate_entries),
            disk_entries,
            total_size_bytes: memory_size.saturating_add(disk_size),
            memory_size_bytes: memory_size,
            disk_size_bytes: disk_size,
            hit_rate,
            miss_rate,
            evictions,
            oldest_entry_age_hours,
        })
    }

    /// Cleanup expired entries based on TTL
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    #[expect(
        clippy::too_many_lines,
        reason = "cleanup is one cohesive pass over the cache namespaces"
    )]
    pub fn cleanup_expired_entries(&self) -> Result<CacheOperationResult> {
        let ttl = Duration::from_secs(self.config.entry_ttl_hours.saturating_mul(3600));
        let cutoff = SystemTime::now().checked_sub(ttl).unwrap_or(UNIX_EPOCH);

        let mut items_affected = 0_usize;
        let mut size_freed = 0u64;

        // Cleanup item cache files
        let items_dir = self.root.join("items");
        if items_dir.exists() {
            for entry in fs::read_dir(&items_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    if let Ok(metadata) = path.metadata() {
                        if let Ok(modified) = metadata.modified() {
                            if modified < cutoff {
                                size_freed = size_freed.saturating_add(metadata.len());
                                fs::remove_file(&path)?;
                                items_affected = items_affected.saturating_add(1);

                                // Also remove from memory cache
                                if let Some(filename) = path.file_stem().and_then(|n| n.to_str()) {
                                    let mut item_cache = self
                                        .items
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    item_cache.remove(filename);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Cleanup crate cache files
        let crates_dir = self.root.join("crates");
        if crates_dir.exists() {
            for entry in fs::read_dir(&crates_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    if let Ok(metadata) = path.metadata() {
                        if let Ok(modified) = metadata.modified() {
                            if modified < cutoff {
                                size_freed = size_freed.saturating_add(metadata.len());
                                fs::remove_file(&path)?;
                                items_affected = items_affected.saturating_add(1);

                                // Also remove from memory cache
                                if let Some(filename) = path.file_stem().and_then(|n| n.to_str()) {
                                    let mut crate_cache = self
                                        .crates
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    crate_cache.remove(filename);
                                }
                            }
                        }
                    }
                }
            }
        }

        let sources_dir = self.root.join("sources");
        if sources_dir.exists() {
            for entry in fs::read_dir(&sources_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    let expired = fs::read(&path)
                        .ok()
                        .and_then(|compressed| {
                            if self.config.enable_compression {
                                self.decompress_data(&compressed).ok()
                            } else {
                                Some(compressed)
                            }
                        })
                        .and_then(|serialized| {
                            bincode::deserialize::<SourceCacheEntry>(&serialized).ok()
                        })
                        .is_none_or(|entry| self.cache_entry_is_expired(entry.cached_at));
                    if expired {
                        if let Ok(metadata) = path.metadata() {
                            size_freed = size_freed.saturating_add(metadata.len());
                        }
                        fs::remove_file(&path)?;
                        items_affected = items_affected.saturating_add(1);
                    }
                }
            }
            self.sources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|_, entry| !self.cache_entry_is_expired(entry.cached_at));
        }

        if items_affected > 0 {
            info!(
                "Cleaned up {} expired cache entries, freed {} bytes",
                items_affected, size_freed
            );
        }

        Ok(CacheOperationResult {
            operation: CacheOperation::Cleanup,
            success: true,
            message: format!(
                "Cleaned up {items_affected} expired entries, freed {size_freed} bytes"
            ),
            items_affected,
            size_freed_bytes: size_freed,
        })
    }

    /// Sanitize filename for safe filesystem usage
    #[must_use]
    pub fn sanitize_filename(&self, input: &str) -> String {
        input
            .replace("::", "_")
            .replace(['/', '\\', '<', '>', ':', '"', '|', '?', '*'], "_")
    }

    /// Evict LRU entries from item cache
    fn evict_item_cache_entries(&self, cache: &mut HashMap<String, ItemCacheEntry>, count: usize) {
        let mut entries: Vec<_> = cache
            .iter()
            .map(|(k, v)| (k.clone(), v.cached_at))
            .collect();
        entries.sort_by_key(|(_, cached_at)| *cached_at);

        for (key, _) in entries.into_iter().take(count) {
            cache.remove(&key);
        }

        self.increment_stat("evictions");
        debug!("Evicted {} entries from item cache", count);
    }

    fn evict_source_cache_entries(
        &self,
        cache: &mut HashMap<String, SourceCacheEntry>,
        count: usize,
    ) {
        let mut entries: Vec<_> = cache
            .iter()
            .map(|(key, entry)| (key.clone(), entry.cached_at))
            .collect();
        entries.sort_by_key(|(_, cached_at)| *cached_at);

        for (key, _) in entries.into_iter().take(count) {
            cache.remove(&key);
        }

        self.increment_stat("evictions");
        debug!("Evicted {} entries from source cache", count);
    }

    fn source_cache_key(
        crate_name: &str,
        version: &str,
        item_path: &str,
        context_lines: u32,
    ) -> String {
        format!("{crate_name}@{version}::docs.rs-source::{item_path}::context={context_lines}")
    }

    fn source_cache_path(&self, crate_name: &str, version: &str, cache_key: &str) -> PathBuf {
        let digest = format!("{:x}", sha2::Sha256::digest(cache_key.as_bytes()));
        let resource = self.sanitize_filename(&format!("{crate_name}@{version}"));
        self.root
            .join("sources")
            .join(format!("{resource}__docs.rs-source__{digest}.source"))
    }

    fn cache_entry_is_expired(&self, cached_at: SystemTime) -> bool {
        let ttl = Duration::from_secs(self.config.entry_ttl_hours.saturating_mul(3600));
        SystemTime::now()
            .duration_since(cached_at)
            .is_ok_and(|age| age > ttl)
    }

    fn enforce_source_disk_bounds(&self) -> Result<()> {
        let sources_dir = self.root.join("sources");
        let mut entries = fs::read_dir(&sources_dir)?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let metadata = entry.metadata().ok()?;
                metadata.is_file().then_some((
                    entry.path(),
                    metadata.modified().ok(),
                    metadata.len(),
                ))
            })
            .collect::<Vec<_>>();
        entries.sort_by_key(|(_, modified, _)| *modified);

        let max_entries = self.config.max_memory_entries.max(1);
        let max_bytes = self
            .config
            .max_disk_size_mb
            .saturating_mul(1024)
            .saturating_mul(1024);
        let mut total_bytes = self.calculate_disk_usage()?;
        let mut evicted = 0usize;
        while entries.len() > max_entries || total_bytes > max_bytes {
            let Some((path, _, size)) = entries.first().cloned() else {
                break;
            };
            fs::remove_file(path)?;
            entries.remove(0);
            total_bytes = total_bytes.saturating_sub(size);
            evicted = evicted.saturating_add(1);
        }
        if evicted > 0 {
            self.increment_stat("evictions");
            debug!("Evicted {} source cache files", evicted);
        }
        Ok(())
    }

    /// Increment cache statistics
    /// Only count GET operations (hits/misses) toward `total_requests` so that
    /// `hit_rate` = hits / (hits + misses). Puts/evictions are excluded from the
    /// denominator to avoid skewing accuracy metrics.
    fn increment_stat(&self, stat_type: &str) {
        let mut stats = self
            .stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match stat_type {
            "hits" => {
                stats.hits = stats.hits.saturating_add(1);
                stats.total_requests = stats.total_requests.saturating_add(1);
            }
            "misses" => {
                stats.misses = stats.misses.saturating_add(1);
                stats.total_requests = stats.total_requests.saturating_add(1);
            }
            "evictions" => stats.evictions = stats.evictions.saturating_add(1),
            "puts" => stats.writes = stats.writes.saturating_add(1), // excluded from denominator
            _ => {}
        }
    }

    /// Calculate the age of the oldest cache entry in hours
    fn calculate_oldest_entry_age(&self) -> Result<f64> {
        let mut oldest = SystemTime::now();

        // Check all cache directories
        for subdir in &["items", "sources", "crates", "indexes"] {
            let dir_path = self.root.join(subdir);
            if dir_path.exists() {
                for entry in fs::read_dir(&dir_path)? {
                    let entry = entry?;
                    if let Ok(metadata) = entry.metadata() {
                        if let Ok(created) = metadata.created().or_else(|_| metadata.modified()) {
                            if created < oldest {
                                oldest = created;
                            }
                        }
                    }
                }
            }
        }

        let age = SystemTime::now().duration_since(oldest).unwrap_or_default();
        Ok(age.as_secs_f64() / 3600.0)
    }

    /// Calculate disk usage
    fn calculate_disk_usage(&self) -> Result<u64> {
        fn visit_dir(dir: &Path, total_size: &mut u64) -> Result<()> {
            if dir.is_dir() {
                for entry in fs::read_dir(dir)? {
                    let entry = entry?;
                    let path = entry.path();
                    if path.is_dir() {
                        visit_dir(&path, total_size)?;
                    } else {
                        *total_size = total_size.saturating_add(entry.metadata()?.len());
                    }
                }
            }
            Ok(())
        }

        let mut total_size = 0_u64;
        visit_dir(&self.root, &mut total_size)?;
        Ok(total_size)
    }
}

// Tests moved to separate integration test file: tests/cache_tests.rs
