//! Doc Engine - Rust crate documentation fetching and processing
//!
//! This crate provides functionality to fetch Rust crate documentation,
//! build rustdoc JSON, and provide a high-level API for querying documentation.
//! It also supports fetching source code from local environments for Python and Node.js.

use crate::{
    doc_engine::python_semantic::PythonSemanticIndex,
    index_core::{IndexCore, SymbolIndex, TraitImplIndex},
};
use anyhow::{Context, Result};
use lru::LruCache;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{fs, sync::Mutex};
use tracing::{info, warn};

use crate::doc_engine::processors::traits::{ImplementationContext, LanguageProcessor};

pub mod cache;
pub mod fetcher;
pub mod finder;
pub mod local;
pub mod processors;
pub mod python_analyzer;
pub mod python_semantic;
pub mod scraper;
pub mod types;

use crate::doc_engine::types::{
    CacheOperationResult, CacheStatistics, CrateInfo, CrateSearchResult, ImplItem, ItemDoc,
    SearchIndexData, SearchIndexItem, SourceLocation, SourceSnippet, SymbolSearchResult, TraitImpl,
    TypeImpl,
};
use crate::shared_types::SemanticSearchResult;

impl From<crate::index_core::types::SourceLocation> for SourceLocation {
    fn from(location: crate::index_core::types::SourceLocation) -> Self {
        Self {
            file: location.file,
            line: location.line,
            column: location.column,
            end_line: location.end_line,
            end_column: location.end_column,
        }
    }
}

fn one_based_line(content: &str, byte_offset: usize) -> u32 {
    content.get(..byte_offset).map_or(1, |prefix| {
        let preceding_newlines = prefix.bytes().filter(|byte| *byte == b'\n').count();
        u32::try_from(preceding_newlines.saturating_add(1)).unwrap_or(u32::MAX)
    })
}

/// Configuration options for the documentation engine.
#[derive(Debug, Clone, Default)]
pub struct DocEngineOptions {
    /// Optional default working directory used when resolving local packages.
    pub working_dir: Option<PathBuf>,
}

/// Main documentation engine that coordinates fetching, caching, and indexing
#[derive(Debug, Clone)]
pub struct DocEngine {
    fetcher: Arc<fetcher::Fetcher>,
    cache: Arc<cache::Cache>,
    index: Arc<IndexCore>,
    memory_cache: Arc<Mutex<LruCache<String, Arc<CrateDocumentation>>>>,
    python_semantic_cache: Arc<Mutex<LruCache<String, Arc<PythonSemanticIndex>>>>,
    pub python_processor: Arc<processors::python::PythonProcessor>,
    node_processor: Arc<processors::node::NodeProcessor>,
    rust_processor: Arc<processors::rust::RustProcessor>,
    working_dir: Option<PathBuf>,
}

impl DocEngine {
    /// Create a new documentation engine
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn new(cache_dir: impl AsRef<Path>) -> Result<Self> {
        Self::new_with_options(cache_dir, DocEngineOptions::default()).await
    }

    /// Create a new documentation engine with explicit options.
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn new_with_options(
        cache_dir: impl AsRef<Path>,
        options: DocEngineOptions,
    ) -> Result<Self> {
        let cache_dir = cache_dir.as_ref();
        fs::create_dir_all(cache_dir)
            .await
            .context("Failed to create cache directory")?;

        let fetcher = Arc::new(fetcher::Fetcher::new()?);
        let cache = Arc::new(cache::Cache::new(cache_dir)?);
        let index = Arc::new(IndexCore::new(cache_dir.join("index"))?);
        let memory_cache = Arc::new(Mutex::new(LruCache::new(
            NonZeroUsize::new(100).unwrap_or(NonZeroUsize::MIN),
        )));
        let python_semantic_cache = Arc::new(Mutex::new(LruCache::new(
            NonZeroUsize::new(32).unwrap_or(NonZeroUsize::MIN),
        )));
        let python_processor = Arc::new(processors::python::PythonProcessor);
        let node_processor = Arc::new(processors::node::NodeProcessor);
        let rust_processor = Arc::new(processors::rust::RustProcessor);
        let working_dir = options
            .working_dir
            .and_then(|dir| std::fs::canonicalize(&dir).ok().or(Some(dir)));

        Ok(Self {
            fetcher,
            cache,
            index,
            memory_cache,
            python_semantic_cache,
            python_processor,
            node_processor,
            rust_processor,
            working_dir,
        })
    }

    fn default_context_dir(&self) -> PathBuf {
        self.working_dir
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn normalize_context_path(&self, raw: &str) -> PathBuf {
        let candidate = PathBuf::from(raw);
        if candidate.is_absolute() {
            return candidate;
        }
        let base = self.default_context_dir();
        base.join(candidate)
    }

    pub(crate) fn resolve_context_dir(&self, context_path: Option<&str>) -> PathBuf {
        context_path.map_or_else(
            || self.default_context_dir(),
            |p| self.normalize_context_path(p),
        )
    }

    /// Search for crates on crates.io
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn search_crates(&self, query: &str, limit: u32) -> Result<Vec<CrateSearchResult>> {
        self.fetcher.search_crates(query, limit).await
    }

    /// Get detailed information about a crate
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn crate_info(&self, name: &str) -> Result<CrateInfo> {
        self.fetcher.crate_info(name).await
    }

    async fn resolve_requested_version(
        &self,
        crate_name: &str,
        requested_version: Option<&str>,
    ) -> Result<String> {
        Self::resolve_requested_version_with(requested_version, || async {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                self.fetcher.get_latest_version_string(crate_name),
            )
            .await
            .context("Timeout getting latest version")?
            .context("Failed to get latest version")
        })
        .await
    }

    async fn resolve_requested_version_with<F, Fut>(
        requested_version: Option<&str>,
        fetch_latest: F,
    ) -> Result<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String>>,
    {
        match requested_version {
            Some(version) if !version.eq_ignore_ascii_case("latest") => Ok(version.to_string()),
            _ => fetch_latest().await,
        }
    }

    /// Get documentation for a specific item
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn get_item_doc(
        &self,
        crate_name: &str,
        path: &str,
        version: Option<&str>,
    ) -> Result<ItemDoc> {
        // Resolve moving aliases before any cache lookup. Only the concrete
        // registry version is admitted as a cache identity.
        let version_str = self.resolve_requested_version(crate_name, version).await?;

        info!(
            "Checkpoint 1: Resolved version {} for {}",
            version_str, crate_name
        );
        info!(
            "Checkpoint 2: Checking item doc cache for {}::{}",
            crate_name, path
        );

        // Item-level cache (covers both local + remote fetched results)
        if let Some(cached_item) = self.cache.get_item_doc(crate_name, &version_str, path)? {
            info!(
                "Cache hit for item doc {}::{} (v {})",
                crate_name, path, version_str
            );
            return Ok(cached_item);
        }

        info!(
            "Checkpoint 3: Attempting local source doc extraction for {}@{}: {}",
            crate_name, version_str, path
        );

        // Attempt local extraction first (fast path when sources are present).
        let crate_name_owned = crate_name.to_string();
        let path_owned = path.to_string();
        let version_owned = version_str.clone();
        let local_start = std::time::Instant::now();

        let local_attempt = tokio::task::spawn_blocking(move || {
            local::fetch_local_item_doc(&crate_name_owned, &version_owned, &path_owned)
        })
        .await
        .map_err(|e| anyhow::anyhow!("Join error in local doc fetch: {e}"))
        .and_then(|inner| inner);

        match local_attempt {
            Ok(item_doc) => {
                info!(
                    "Local doc fetch succeeded for {}::{} in {:?}",
                    crate_name,
                    path,
                    local_start.elapsed()
                );
                self.cache
                    .store_item_doc(crate_name, &version_str, path, &item_doc)?;
                return Ok(item_doc);
            }
            Err(err) => {
                warn!(
                    "Local doc fetch failed for {}::{} ({}). Falling back to docs.rs scrape.",
                    crate_name, path, err
                );
            }
        }

        // Fallback: use docs.rs scraping via search index (ensure_crate_docs fetches index + builds structure)
        info!(
            "Checkpoint 4: Fetching / ensuring search index for fallback docs.rs scrape {}@{}",
            crate_name, version_str
        );
        let docs = self
            .ensure_crate_docs(crate_name, Some(&version_str))
            .await
            .context("Failed to ensure crate documentation for fallback")?;

        let scrape_start = std::time::Instant::now();
        let scraped = docs
            .get_item_doc(path)
            .await
            .with_context(|| format!("docs.rs scrape failed for {crate_name}::{path}"))?;

        info!(
            "Fallback docs.rs scrape succeeded for {}::{} in {:?}",
            crate_name,
            path,
            scrape_start.elapsed()
        );

        // Cache scraped result
        self.cache
            .store_item_doc(crate_name, &version_str, path, &scraped)?;

        Ok(scraped)
    }

    /// List all implementations of a trait
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn list_trait_impls(
        &self,
        crate_name: &str,
        trait_path: &str,
        version: Option<&str>,
    ) -> Result<Vec<TraitImpl>> {
        let docs = self.ensure_crate_docs(crate_name, version).await?;
        docs.list_trait_impls(trait_path)
    }

    /// List all trait implementations for a type
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn list_impls_for_type(
        &self,
        crate_name: &str,
        type_path: &str,
        version: Option<&str>,
    ) -> Result<Vec<TypeImpl>> {
        let docs = self.ensure_crate_docs(crate_name, version).await?;
        docs.list_impls_for_type(type_path)
    }

    /// Get source code snippet for an item
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn source_snippet(
        &self,
        crate_name: &str,
        item_path: &str,
        context_lines: u32,
        version: Option<&str>,
    ) -> Result<SourceSnippet> {
        // A moving alias must never be used as an item/source cache key.
        let resolved_version = self.resolve_requested_version(crate_name, version).await?;
        if let Some(snippet) = self.cache.get_source_snippet(
            crate_name,
            &resolved_version,
            item_path,
            context_lines,
        )? {
            info!(
                "Cache hit for source snippet {}@{}::{} (context {})",
                crate_name, resolved_version, item_path, context_lines
            );
            return Ok(snippet);
        }

        let docs = self
            .ensure_crate_docs(crate_name, Some(&resolved_version))
            .await?;
        let snippet = self
            .get_or_fetch_source_snippet(
                &docs.crate_name,
                &docs.version,
                item_path,
                context_lines,
                docs.source_snippet(item_path, context_lines),
            )
            .await?;
        Ok(snippet)
    }

    async fn get_or_fetch_source_snippet<F>(
        &self,
        crate_name: &str,
        version: &str,
        item_path: &str,
        context_lines: u32,
        fetch: F,
    ) -> Result<SourceSnippet>
    where
        F: Future<Output = Result<SourceSnippet>>,
    {
        if let Some(snippet) =
            self.cache
                .get_source_snippet(crate_name, version, item_path, context_lines)?
        {
            info!(
                "Cache hit for source snippet {}@{}::{} (context {})",
                crate_name, version, item_path, context_lines
            );
            return Ok(snippet);
        }

        let snippet = fetch.await?;
        self.cache
            .store_source_snippet(crate_name, version, item_path, context_lines, &snippet)?;
        Ok(snippet)
    }

    /// Search for symbols within a crate
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn search_symbols(
        &self,
        crate_name: &str,
        query: &str,
        kinds: Option<&[String]>,
        limit: u32,
        version: Option<&str>,
    ) -> Result<Vec<SymbolSearchResult>> {
        let docs = self.ensure_crate_docs(crate_name, version).await?;
        docs.search_symbols(query, kinds, limit)
    }

    /// Perform semantic search within a local package (currently Python support).
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn semantic_search(
        &self,
        language: &str,
        package_name: &str,
        query: &str,
        limit: usize,
        context_path: Option<&str>,
    ) -> Result<Vec<SemanticSearchResult>> {
        match language {
            "python" => {
                self.semantic_search_python(package_name, query, limit, context_path)
                    .await
            }
            _ => Err(anyhow::anyhow!(
                "Semantic search is not implemented for language '{language}'"
            )),
        }
    }

    async fn semantic_search_python(
        &self,
        package_name: &str,
        query: &str,
        limit: usize,
        context_path: Option<&str>,
    ) -> Result<Vec<SemanticSearchResult>> {
        if query.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let context_dir = context_path.map_or_else(
            || self.default_context_dir(),
            |p| self.resolve_context_dir(Some(p)),
        );

        let package_root =
            if let Some(path) = Self::find_local_python_package(&context_dir, package_name) {
                path
            } else {
                self.find_python_package_via_finder(package_name, Some(context_dir.clone()))
                    .await?
            };

        let cache_key = format!("{}::{}", package_name, package_root.to_string_lossy());
        let index = {
            let mut cache = self.python_semantic_cache.lock().await;
            if let Some(existing) = cache.get(&cache_key) {
                Arc::clone(existing)
            } else {
                drop(cache);
                let package_root_clone = package_root.clone();
                let package_name_owned = package_name.to_string();
                let index = tokio::task::spawn_blocking(move || {
                    PythonSemanticIndex::build(&package_name_owned, &package_root_clone)
                })
                .await
                .map_err(|e| anyhow::anyhow!("Python semantic index worker failed: {e}"))??;
                let index = Arc::new(index);
                let mut cache = self.python_semantic_cache.lock().await;
                cache.put(cache_key.clone(), Arc::clone(&index));
                index
            }
        };

        Ok(index.search(query, limit))
    }

    async fn find_python_package_via_finder(
        &self,
        package_name: &str,
        context_path: Option<PathBuf>,
    ) -> Result<PathBuf> {
        let package_name = package_name.to_string();
        tokio::task::spawn_blocking(move || {
            finder::find_python_package_path_with_context(&package_name, context_path.as_deref())
        })
        .await
        .map_err(|e| anyhow::anyhow!("Failed to join python finder task: {e}"))?
    }

    fn find_local_python_package(context_path: &Path, package_name: &str) -> Option<PathBuf> {
        if !context_path.exists() {
            return None;
        }

        let mut roots = Vec::new();
        roots.push(context_path.to_path_buf());
        for extra in ["src", "python", "lib"] {
            let candidate = context_path.join(extra);
            if candidate.is_dir() {
                roots.push(candidate);
            }
        }

        let segments: Vec<&str> = package_name.split('.').collect();
        for root in roots {
            let mut path = root.clone();
            for segment in &segments {
                path.push(segment);
            }

            if path.is_dir() {
                return Some(path);
            }

            let init_candidate = path.join("__init__.py");
            if init_candidate.is_file() {
                return Some(path);
            }

            let module_file = path.with_extension("py");
            if module_file.is_file() {
                if let Some(parent) = module_file.parent() {
                    return Some(parent.to_path_buf());
                }
            }
        }
        None
    }

    /// Resolve one or more import statements (Rust/Python/Node) to concrete symbol locations with
    /// basic caching and re-export traversal.
    ///
    /// Supported:
    /// - Rust: `use path::to::{Type, func};` (handles simple `pub use` re-exports)
    /// - Python:
    ///   import pkg.mod
    ///   from pkg.mod import A, B
    /// - Node (ESM style only here for simplicity):
    ///   import X from "pkg/subpath"
    ///   import {A,B} from "pkg/subpath"
    ///   import * as NS from "pkg/subpath"
    ///
    /// Returns best-effort symbol locations. Re-exports:
    /// - Rust: scans encountered module files for `pub use ...` lines and recursively resolves.
    /// - Python: follows `from .sub import Name` style within same package plus `__all__` lists.
    /// - Node: processes `export {X} from "./file"` and `export * from "./file"`.
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    #[expect(
        clippy::unused_async,
        reason = "keeps import resolution compatible with async callers"
    )]
    pub async fn resolve_imports(
        &self,
        params: &crate::doc_engine::types::ImportResolutionParams,
    ) -> Result<crate::doc_engine::types::ImportResolutionResponse> {
        self.resolve_imports_sync(params)
    }

    pub(crate) fn resolve_imports_sync(
        &self,
        params: &crate::doc_engine::types::ImportResolutionParams,
    ) -> Result<crate::doc_engine::types::ImportResolutionResponse> {
        self.resolve_imports_sync_with_cancel(params, None)
    }

    #[expect(
        clippy::too_many_lines,
        clippy::items_after_statements,
        reason = "multi-language import resolution is one bounded orchestration boundary"
    )]
    pub(crate) fn resolve_imports_sync_with_cancel(
        &self,
        params: &crate::doc_engine::types::ImportResolutionParams,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<crate::doc_engine::types::ImportResolutionResponse> {
        use crate::doc_engine::types::{
            ImportResolutionResponse, ImportResolutionResult, ImportResolutionStatus,
            ImportSymbolLocation, MAX_IMPORT_INPUT_BYTES, MAX_IMPORT_LINES, MAX_IMPORT_RESULTS,
            MAX_IMPORT_WORK_ITEMS,
        };
        use std::collections::{HashMap, HashSet, VecDeque};
        use std::time::{Duration, Instant};

        let deadline = Instant::now()
            .checked_add(Duration::from_secs(25))
            .ok_or_else(|| anyhow::anyhow!("Import deadline overflow"))?;
        let check_budget = || -> Result<()> {
            if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
                anyhow::bail!("Import resolution was cancelled");
            }
            if Instant::now() >= deadline {
                anyhow::bail!("Import resolution exceeded its processing deadline");
            }
            Ok(())
        };

        check_budget()?;
        if params.import_line.is_some() == params.code_block.is_some() {
            anyhow::bail!("Provide exactly one of import_line or code_block");
        }
        let input = params
            .import_line
            .as_deref()
            .or(params.code_block.as_deref())
            .ok_or_else(|| anyhow::anyhow!("Exactly one import input must be provided"))?;
        if input.len() > MAX_IMPORT_INPUT_BYTES {
            anyhow::bail!(
                "Import input exceeds the {} KiB limit",
                MAX_IMPORT_INPUT_BYTES / 1024
            );
        }
        let line_count = input.lines().count();
        if line_count > MAX_IMPORT_LINES {
            anyhow::bail!("Import input exceeds the {MAX_IMPORT_LINES}-line limit");
        }
        if params.import_line.is_some() && line_count > 1 {
            anyhow::bail!("import_line must contain exactly one line");
        }
        let estimated_work_items =
            line_count.saturating_add(input.bytes().filter(|byte| *byte == b',').count());
        if estimated_work_items > MAX_IMPORT_WORK_ITEMS {
            anyhow::bail!("Import input exceeds the {MAX_IMPORT_WORK_ITEMS}-item processing limit");
        }
        match params.language.as_str() {
            "rust" => {
                crate::doc_engine::finder::validate_rust_crate_name(&params.package)?;
                if let Some(version) = &params.version {
                    crate::doc_engine::finder::validate_rust_version(version)?;
                }
            }
            "python" => {
                crate::doc_engine::finder::validate_python_package_name(&params.package)?;
                if params.version.is_some() {
                    anyhow::bail!("version is supported only for Rust imports");
                }
            }
            "node" => {
                crate::doc_engine::finder::validate_node_package_name(&params.package)?;
                if params.version.is_some() {
                    anyhow::bail!("version is supported only for Rust imports");
                }
            }
            other => anyhow::bail!("Unsupported language '{other}'"),
        }

        // ------------------------------------------------------------------
        // Bounded LRU + TTL cache for import resolution (per-process).
        // Key: language::package::resolved-root-or-version::import-line.
        // Capacity: 512 entries. TTL: 5 minutes.
        // Eviction policy: remove least-recently-used (front of deque) when full.
        // ------------------------------------------------------------------
        struct ImportCacheEntry {
            key: String,
            inserted: Instant,
            result: ImportResolutionResult,
        }

        struct ImportCache {
            map: HashMap<String, usize>,    // key -> index in entries
            order: VecDeque<String>,        // LRU order (front = oldest, back = newest)
            entries: Vec<ImportCacheEntry>, // storage (swap-remove on eviction)
            ttl: Duration,
            capacity: usize,
        }

        impl ImportCache {
            fn new(capacity: usize, ttl: Duration) -> Self {
                Self {
                    map: HashMap::new(),
                    order: VecDeque::new(),
                    entries: Vec::new(),
                    ttl,
                    capacity,
                }
            }

            fn norm_key(lang: &str, pkg: &str, context: &str, line: &str) -> String {
                let ctx = if context.is_empty() {
                    "<default>"
                } else {
                    context
                };
                let sanitized = ctx.replace("::", "/");
                format!("{lang}::{pkg}::{sanitized}::{}", line.trim())
            }

            fn get(
                &mut self,
                lang: &str,
                pkg: &str,
                context: &str,
                line: &str,
            ) -> Option<ImportResolutionResult> {
                let key = Self::norm_key(lang, pkg, context, line);
                if let Some(&idx) = self.map.get(&key) {
                    let Some(entry) = self.entries.get(idx) else {
                        self.map.remove(&key);
                        return None;
                    };
                    if Instant::now().duration_since(entry.inserted) > self.ttl {
                        self.remove(&key);
                        return None;
                    }
                    let result = entry.result.clone();
                    // promote
                    self.order.retain(|k| k != &key);
                    self.order.push_back(key);
                    return Some(result);
                }
                None
            }

            fn insert(
                &mut self,
                lang: &str,
                pkg: &str,
                context: &str,
                line: &str,
                result: ImportResolutionResult,
            ) {
                let key = Self::norm_key(lang, pkg, context, line);
                if let Some(&idx) = self.map.get(&key) {
                    if let Some(entry) = self.entries.get_mut(idx) {
                        entry.result = result;
                        entry.inserted = Instant::now();
                        self.order.retain(|k| k != &key);
                        self.order.push_back(key);
                        return;
                    }
                    self.map.remove(&key);
                }
                if self.entries.len() >= self.capacity {
                    if let Some(old_key) = self.order.pop_front() {
                        self.remove(&old_key);
                    }
                }
                let entry = ImportCacheEntry {
                    key: key.clone(),
                    inserted: Instant::now(),
                    result,
                };
                self.entries.push(entry);
                self.order.push_back(key.clone());
                if let Some(index) = self.entries.len().checked_sub(1) {
                    self.map.insert(key, index);
                }
            }

            fn remove(&mut self, key: &str) {
                if let Some(idx) = self.map.remove(key) {
                    self.order.retain(|k| k != key);
                    if idx >= self.entries.len() {
                        return;
                    }
                    self.entries.swap_remove(idx);
                    if let Some(entry) = self.entries.get(idx) {
                        let moved_key = entry.key.clone();
                        self.map.insert(moved_key, idx);
                    }
                }
            }
        }

        static IMPORT_CACHE: std::sync::OnceLock<std::sync::Mutex<ImportCache>> =
            std::sync::OnceLock::new();
        let cache_mutex = IMPORT_CACHE
            .get_or_init(|| std::sync::Mutex::new(ImportCache::new(512, Duration::from_secs(300))));

        let mut diagnostics = Vec::new();
        let mut import_lines: Vec<String> = Vec::new();
        if let Some(line) = &params.import_line {
            import_lines.push(line.trim().to_string());
        } else if let Some(block) = &params.code_block {
            for l in block.lines() {
                let t = l.trim();
                if t.starts_with("use ")
                    || t.starts_with("import ")
                    || t.starts_with("from ")
                    || t.starts_with("export ")
                {
                    import_lines.push(t.to_string());
                }
            }
        }
        if import_lines.is_empty() {
            diagnostics.push("No import lines detected.".to_string());
        }
        let mut work_items = import_lines.len();
        if work_items > MAX_IMPORT_WORK_ITEMS {
            anyhow::bail!("Import input exceeds the {MAX_IMPORT_WORK_ITEMS}-item processing limit");
        }
        let mut result_count = 0_usize;
        fn reserve_results(result_count: &mut usize, additional: usize) -> Result<()> {
            use crate::doc_engine::types::MAX_IMPORT_RESULTS;

            let next = result_count.saturating_add(additional);
            if next > MAX_IMPORT_RESULTS {
                anyhow::bail!("Import resolution exceeds the {MAX_IMPORT_RESULTS}-result limit");
            }
            *result_count = next;
            Ok(())
        }

        // Removed unused cache_key closure (LRU cache handles key construction internally)

        // Process per language
        let mut results: Vec<ImportResolutionResult> = Vec::new();

        match params.language.as_str() {
            "rust" => {
                // Determine crate root
                let version = if let Some(v) = &params.version {
                    v.clone()
                } else {
                    crate::doc_engine::finder::find_latest_rust_crate_version(&params.package)?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "No installed versions found for crate '{}'",
                                params.package
                            )
                        })?
                };
                let crate_root =
                    crate::doc_engine::finder::find_rust_crate_path(&params.package, &version)?;
                let source_root = crate_root.join("src");
                let module_root = if source_root.is_dir() {
                    let canonical_source_root = std::fs::canonicalize(&source_root)?;
                    if !canonical_source_root.starts_with(&crate_root) {
                        anyhow::bail!("Rust source root escapes the crate root");
                    }
                    canonical_source_root
                } else {
                    crate_root.clone()
                };
                let rust_cache_scope = format!("{version}::{}", crate_root.to_string_lossy());

                // Simple re-export index (file -> Vec<(public symbol, target path string)>)
                let mut reexport_cache: HashMap<std::path::PathBuf, Vec<(String, String)>> =
                    HashMap::new();

                for raw in import_lines {
                    check_budget()?;
                    let cached = cache_mutex
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get("rust", &params.package, &rust_cache_scope, &raw);
                    if let Some(cached) = cached {
                        reserve_results(&mut result_count, cached.resolved.len())?;
                        results.push(cached);
                        continue;
                    }

                    let mut resolution = ImportResolutionResult {
                        language: "rust".to_string(),
                        package: params.package.clone(),
                        import_statement: raw.clone(),
                        module_path: Vec::new(),
                        requested_symbols: Vec::new(),
                        resolved: Vec::new(),
                        diagnostics: Vec::new(),
                    };

                    // Parse & branch
                    let line = raw.trim().trim_end_matches(';');
                    if !line.starts_with("use ") {
                        resolution
                            .diagnostics
                            .push("Not a Rust use statement".to_string());
                        cache_mutex
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(
                                "rust",
                                &params.package,
                                &rust_cache_scope,
                                &raw,
                                resolution.clone(),
                            );
                        results.push(resolution);
                        continue;
                    }
                    let body = line.trim_start_matches("use ").trim();
                    let body_no_alias = body.split(" as ").next().unwrap_or(body).trim();

                    // Expand { ... } groups if present
                    let mut items: Vec<(Vec<String>, String)> = Vec::new();
                    if let Some(open) = body_no_alias.find('{') {
                        if let Some(close) = body_no_alias.rfind('}') {
                            let base = body_no_alias
                                .get(..open)
                                .unwrap_or_default()
                                .trim()
                                .trim_end_matches("::");
                            let base_segments: Vec<String> = base
                                .split("::")
                                .filter(|s| !s.is_empty())
                                .map(std::string::ToString::to_string)
                                .collect();
                            let grouped = open
                                .checked_add(1)
                                .and_then(|start| body_no_alias.get(start..close))
                                .unwrap_or_default();
                            for part in grouped.split(',') {
                                let sym = part.trim();
                                if sym.is_empty() {
                                    continue;
                                }
                                items.push((base_segments.clone(), sym.to_string()));
                            }
                        } else {
                            resolution
                                .diagnostics
                                .push("Mismatched braces in use statement".into());
                        }
                    } else {
                        let segs: Vec<String> = body_no_alias
                            .split("::")
                            .filter(|s| !s.is_empty())
                            .map(std::string::ToString::to_string)
                            .collect();
                        if segs.is_empty() {
                            resolution.diagnostics.push("Empty path".into());
                        } else if let Some((last, modules)) = segs.split_last() {
                            items.push((modules.to_vec(), last.clone()));
                        }
                    }
                    work_items = work_items.saturating_add(items.len());
                    if work_items > MAX_IMPORT_WORK_ITEMS {
                        anyhow::bail!(
                            "Import input exceeds the {MAX_IMPORT_WORK_ITEMS}-item processing limit"
                        );
                    }

                    // Resolve each item
                    for (module_segments, symbol) in items {
                        check_budget()?;
                        resolution.requested_symbols.push(symbol.clone());
                        let module_segments = if module_segments.first() == Some(&params.package) {
                            module_segments.get(1..).unwrap_or_default()
                        } else {
                            &module_segments
                        };
                        let (file_path_opt, _) =
                            Self::resolve_rust_module_file(&module_root, module_segments)?;
                        if let Some(file_path) = file_path_opt {
                            // gather symbol + re-export traversal
                            let mut found_any = false;
                            let mut visited_files = HashSet::new();
                            let mut queue: Vec<String> = vec![symbol.clone()];
                            while let Some(sym) = queue.pop() {
                                check_budget()?;
                                // direct search
                                let locs = Self::search_rust_symbols_in_file(
                                    &file_path,
                                    std::slice::from_ref(&sym),
                                )?;
                                if !locs.is_empty() {
                                    for (s, line_no, kind) in locs {
                                        if resolution.resolved.len() >= MAX_IMPORT_RESULTS {
                                            anyhow::bail!(
                                                "Import resolution exceeds the {MAX_IMPORT_RESULTS}-result limit"
                                            );
                                        }
                                        found_any = true;
                                        resolution.resolved.push(ImportSymbolLocation {
                                            symbol: s,
                                            file: file_path.to_string_lossy().into(),
                                            line: line_no,
                                            column: 1,
                                            end_line: None,
                                            end_column: None,
                                            kind,
                                            status: ImportResolutionStatus::Resolved,
                                            note: None,
                                        });
                                    }
                                }
                                // re-export scan
                                if !visited_files.insert(file_path.clone()) {
                                    continue;
                                }
                                let reexports =
                                    reexport_cache.entry(file_path.clone()).or_insert_with(|| {
                                        Self::scan_rust_reexports(&file_path)
                                            .unwrap_or_else(|_| Vec::new())
                                    });
                                for (pub_sym, target_path) in reexports.iter() {
                                    if pub_sym == &sym {
                                        // Attempt to resolve target_path recursively
                                        // naive: treat as full path path::to::Item
                                        let segs: Vec<String> = target_path
                                            .split("::")
                                            .filter(|s| !s.is_empty())
                                            .map(std::string::ToString::to_string)
                                            .collect();
                                        if let Some((last, mods)) = segs.split_last() {
                                            let (file_candidate, _) =
                                                Self::resolve_rust_module_file(&module_root, mods)?;
                                            if let Some(fc) = file_candidate {
                                                queue.push(last.clone());
                                                if fc != file_path {
                                                    let locs2 = Self::search_rust_symbols_in_file(
                                                        &fc,
                                                        std::slice::from_ref(last),
                                                    )
                                                    .unwrap_or_default();
                                                    for (s2, l2, k2) in locs2 {
                                                        if resolution.resolved.len()
                                                            >= MAX_IMPORT_RESULTS
                                                        {
                                                            anyhow::bail!(
                                                                "Import resolution exceeds the {MAX_IMPORT_RESULTS}-result limit"
                                                            );
                                                        }
                                                        found_any = true;
                                                        resolution.resolved.push(ImportSymbolLocation {
                                                            symbol: s2,
                                                            file: fc.to_string_lossy().into(),
                                                            line: l2,
                                                            column: 1,
                                                            end_line: None,
                                                            end_column: None,
                                                            kind: k2,
                                                            status: ImportResolutionStatus::Resolved,
                                                            note: Some("Resolved via re-export".into()),
                                                        });
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if !found_any {
                                resolution.resolved.push(ImportSymbolLocation {
                                    symbol: symbol.clone(),
                                    file: file_path.to_string_lossy().into(),
                                    line: 1,
                                    column: 1,
                                    end_line: None,
                                    end_column: None,
                                    kind: None,
                                    status: ImportResolutionStatus::NotFound,
                                    note: Some("Symbol not found in module or re-exports".into()),
                                });
                            }
                        } else {
                            resolution.resolved.push(ImportSymbolLocation {
                                symbol: symbol.clone(),
                                file: format!("{}/(unresolved module)", crate_root.display()),
                                line: 1,
                                column: 1,
                                end_line: None,
                                end_column: None,
                                kind: None,
                                status: ImportResolutionStatus::NotFound,
                                note: Some("Module file not found".into()),
                            });
                        }
                    }

                    reserve_results(&mut result_count, resolution.resolved.len())?;
                    cache_mutex
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            "rust",
                            &params.package,
                            &rust_cache_scope,
                            &raw,
                            resolution.clone(),
                        );
                    results.push(resolution);
                }
            }
            "python" => {
                // Root resolution
                let context_dir = self.resolve_context_dir(params.context_path.as_deref());
                let package_root =
                    crate::doc_engine::finder::find_python_package_path_with_context(
                        &params.package,
                        Some(&context_dir),
                    )?;
                let context_key = package_root.to_string_lossy().to_string();
                for raw in import_lines {
                    check_budget()?;
                    let cached = cache_mutex
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get("python", &params.package, &context_key, &raw);
                    if let Some(cached) = cached {
                        reserve_results(&mut result_count, cached.resolved.len())?;
                        results.push(cached);
                        continue;
                    }
                    let mut resolution = ImportResolutionResult {
                        language: "python".to_string(),
                        package: params.package.clone(),
                        import_statement: raw.clone(),
                        module_path: Vec::new(),
                        requested_symbols: Vec::new(),
                        resolved: Vec::new(),
                        diagnostics: Vec::new(),
                    };
                    // Patterns:
                    // 1) import pkg.sub.mod
                    // 2) from pkg.sub.mod import A, B
                    if raw.starts_with("from ") {
                        // from X import A, B
                        if let Some(rest) = raw.strip_prefix("from ") {
                            if let Some((module_part, import_part)) = rest.split_once(" import ") {
                                let symbols: Vec<String> = import_part
                                    .split(',')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                work_items = work_items.saturating_add(symbols.len());
                                if work_items > MAX_IMPORT_WORK_ITEMS {
                                    anyhow::bail!(
                                        "Import input exceeds the {MAX_IMPORT_WORK_ITEMS}-item processing limit"
                                    );
                                }
                                let mod_segs: Vec<&str> =
                                    module_part.split('.').filter(|s| !s.is_empty()).collect();
                                resolution.module_path = mod_segs
                                    .iter()
                                    .map(std::string::ToString::to_string)
                                    .collect();
                                // Build path
                                let (file_path, is_pkg) =
                                    Self::python_module_to_file(&package_root, &mod_segs)?;
                                for sym in &symbols {
                                    check_budget()?;
                                    resolution.requested_symbols.push(sym.clone());
                                    if let Some((fp, is_pkg)) =
                                        file_path.clone().map(|p| (p, is_pkg))
                                    {
                                        let loc = Self::search_python_symbol(&fp, sym.as_str())
                                            .unwrap_or(None);
                                        if let Some((line, kind)) = loc {
                                            resolution.resolved.push(ImportSymbolLocation {
                                                symbol: sym.clone(),
                                                file: fp.to_string_lossy().into(),
                                                line,
                                                column: 1,
                                                end_line: None,
                                                end_column: None,
                                                kind: Some(kind),
                                                status: ImportResolutionStatus::Resolved,
                                                note: if is_pkg {
                                                    Some("__init__ module".into())
                                                } else {
                                                    None
                                                },
                                            });
                                        } else {
                                            resolution.resolved.push(ImportSymbolLocation {
                                                symbol: sym.clone(),
                                                file: fp.to_string_lossy().into(),
                                                line: 1,
                                                column: 1,
                                                end_line: None,
                                                end_column: None,
                                                kind: None,
                                                status: ImportResolutionStatus::NotFound,
                                                note: Some("Symbol not found".into()),
                                            });
                                        }
                                    } else {
                                        resolution.resolved.push(ImportSymbolLocation {
                                            symbol: sym.clone(),
                                            file: format!(
                                                "{}/(unresolved module)",
                                                package_root.display()
                                            ),
                                            line: 1,
                                            column: 1,
                                            end_line: None,
                                            end_column: None,
                                            kind: None,
                                            status: ImportResolutionStatus::NotFound,
                                            note: Some("Module path not found".into()),
                                        });
                                    }
                                }
                            } else {
                                resolution
                                    .diagnostics
                                    .push("Malformed 'from ... import ...'".into());
                            }
                        }
                    } else if raw.starts_with("import ") {
                        // import pkg.mod.sub
                        if let Some(rest) = raw.strip_prefix("import ") {
                            let segs: Vec<&str> =
                                rest.split('.').filter(|s| !s.is_empty()).collect();
                            resolution.module_path =
                                segs.iter().map(std::string::ToString::to_string).collect();
                            // Just resolve file; no specific symbols
                            let (file_path, _is_pkg) =
                                Self::python_module_to_file(&package_root, &segs)?;
                            let symbol = segs.last().copied().unwrap_or_default().to_string();
                            if let Some(fp) = file_path {
                                resolution.resolved.push(ImportSymbolLocation {
                                    symbol,
                                    file: fp.to_string_lossy().into(),
                                    line: 1,
                                    column: 1,
                                    end_line: None,
                                    end_column: None,
                                    kind: Some("module".into()),
                                    status: ImportResolutionStatus::Resolved,
                                    note: None,
                                });
                            } else {
                                resolution.resolved.push(ImportSymbolLocation {
                                    symbol,
                                    file: format!("{}/(unresolved module)", package_root.display()),
                                    line: 1,
                                    column: 1,
                                    end_line: None,
                                    end_column: None,
                                    kind: None,
                                    status: ImportResolutionStatus::NotFound,
                                    note: Some("Module path not found".into()),
                                });
                            }
                        }
                    } else {
                        resolution
                            .diagnostics
                            .push("Unsupported python import form".into());
                    }
                    reserve_results(&mut result_count, resolution.resolved.len())?;
                    cache_mutex
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            "python",
                            &params.package,
                            &context_key,
                            &raw,
                            resolution.clone(),
                        );
                    results.push(resolution);
                }
            }
            "node" => {
                // Determine root (reuse finder)
                let context_dir = self.resolve_context_dir(params.context_path.as_deref());
                let package_root = crate::doc_engine::finder::find_node_package_path(
                    &params.package,
                    &context_dir,
                )?;
                let context_key = package_root.to_string_lossy().to_string();
                // Precompile regexes once outside the per-line loop (Clippy: regex_creation_in_loops)
                let import_re = regex::Regex::new(
                    r#"^import\s+(?P<what>[\s\*\{\}\w,]*?)\s+from\s+["'](?P<mod>[^"']+)["']"#,
                )?;
                let simple_import_re = regex::Regex::new(r#"^import\s+["'](?P<mod>[^"']+)["'];?"#)?;
                for raw in import_lines {
                    check_budget()?;
                    let cached = cache_mutex
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get("node", &params.package, &context_key, &raw);
                    if let Some(cached) = cached {
                        reserve_results(&mut result_count, cached.resolved.len())?;
                        results.push(cached);
                        continue;
                    }
                    let mut resolution = ImportResolutionResult {
                        language: "node".to_string(),
                        package: params.package.clone(),
                        import_statement: raw.clone(),
                        module_path: Vec::new(),
                        requested_symbols: Vec::new(),
                        resolved: Vec::new(),
                        diagnostics: Vec::new(),
                    };
                    // Parse ESM style
                    // import {A,B} from "mod";
                    // import X from "mod";
                    // import * as NS from "mod";
                    // reuse precompiled import_re
                    let re = &import_re;
                    if let Some(caps) = re.captures(&raw) {
                        let Some(module_path) = caps.name("mod").map(|capture| capture.as_str())
                        else {
                            resolution
                                .diagnostics
                                .push("Node import has no module".into());
                            results.push(resolution);
                            continue;
                        };
                        let what_raw = caps
                            .name("what")
                            .map(|capture| capture.as_str().trim())
                            .unwrap_or_default();
                        let (file_path, is_dir) =
                            Self::node_module_to_file(&package_root, &params.package, module_path)?;
                        if what_raw.starts_with('{') && what_raw.ends_with('}') {
                            // Named imports
                            let symbols: Vec<&str> = what_raw
                                .trim_start_matches('{')
                                .trim_end_matches('}')
                                .split(',')
                                .map(str::trim)
                                .filter(|symbol| !symbol.is_empty())
                                .collect();
                            work_items = work_items.saturating_add(symbols.len());
                            if work_items > MAX_IMPORT_WORK_ITEMS {
                                anyhow::bail!(
                                    "Import input exceeds the {MAX_IMPORT_WORK_ITEMS}-item processing limit"
                                );
                            }
                            let symbol_locations = if let Some(file) = file_path.as_deref() {
                                Self::search_node_symbols_in_file(file, &symbols)?
                            } else {
                                HashMap::new()
                            };
                            for s in symbols {
                                check_budget()?;
                                resolution.requested_symbols.push(s.to_string());
                                if let Some(fp) = file_path.clone() {
                                    if let Some((line, kind)) = symbol_locations.get(s) {
                                        resolution.resolved.push(ImportSymbolLocation {
                                            symbol: s.to_string(),
                                            file: fp.to_string_lossy().into(),
                                            line: *line,
                                            column: 1,
                                            end_line: None,
                                            end_column: None,
                                            kind: Some(kind.clone()),
                                            status: ImportResolutionStatus::Resolved,
                                            note: if is_dir {
                                                Some("directory index (index.js/ts)".into())
                                            } else {
                                                None
                                            },
                                        });
                                    } else {
                                        resolution.resolved.push(ImportSymbolLocation {
                                            symbol: s.to_string(),
                                            file: fp.to_string_lossy().into(),
                                            line: 1,
                                            column: 1,
                                            end_line: None,
                                            end_column: None,
                                            kind: None,
                                            status: ImportResolutionStatus::NotFound,
                                            note: Some("Symbol not found".into()),
                                        });
                                    }
                                } else {
                                    resolution.resolved.push(ImportSymbolLocation {
                                        symbol: s.to_string(),
                                        file: format!(
                                            "{}/(unresolved module)",
                                            package_root.display()
                                        ),
                                        line: 1,
                                        column: 1,
                                        end_line: None,
                                        end_column: None,
                                        kind: None,
                                        status: ImportResolutionStatus::NotFound,
                                        note: Some("Module path not found".into()),
                                    });
                                }
                            }
                        } else if what_raw.starts_with('*') {
                            // Namespace import, just resolve module
                            if let Some(fp) = file_path.clone() {
                                resolution.resolved.push(ImportSymbolLocation {
                                    symbol: module_path.to_string(),
                                    file: fp.to_string_lossy().into(),
                                    line: 1,
                                    column: 1,
                                    end_line: None,
                                    end_column: None,
                                    kind: Some("module".into()),
                                    status: ImportResolutionStatus::Resolved,
                                    note: Some("namespace import".into()),
                                });
                            } else {
                                resolution.resolved.push(ImportSymbolLocation {
                                    symbol: module_path.to_string(),
                                    file: format!("{}/(unresolved module)", package_root.display()),
                                    line: 1,
                                    column: 1,
                                    end_line: None,
                                    end_column: None,
                                    kind: None,
                                    status: ImportResolutionStatus::NotFound,
                                    note: Some("Module path not found".into()),
                                });
                            }
                        } else if !what_raw.is_empty() {
                            // Default import treated as exported name lookup
                            if let Some(fp) = file_path.clone() {
                                let loc = Self::search_node_symbol(&fp, what_raw).unwrap_or(None);
                                if let Some((line, kind)) = loc {
                                    resolution.resolved.push(ImportSymbolLocation {
                                        symbol: what_raw.to_string(),
                                        file: fp.to_string_lossy().into(),
                                        line,
                                        column: 1,
                                        end_line: None,
                                        end_column: None,
                                        kind: Some(kind),
                                        status: ImportResolutionStatus::Resolved,
                                        note: Some("default import heuristic".into()),
                                    });
                                } else {
                                    resolution.resolved.push(ImportSymbolLocation {
                                        symbol: what_raw.to_string(),
                                        file: fp.to_string_lossy().into(),
                                        line: 1,
                                        column: 1,
                                        end_line: None,
                                        end_column: None,
                                        kind: None,
                                        status: ImportResolutionStatus::NotFound,
                                        note: Some("Symbol not found".into()),
                                    });
                                }
                            }
                        }
                    } else if raw.starts_with("import ") {
                        // Fallback simple: import "module";
                        let re2 = &simple_import_re;
                        if let Some(caps) = re2.captures(&raw) {
                            let Some(module_path) =
                                caps.name("mod").map(|capture| capture.as_str())
                            else {
                                resolution
                                    .diagnostics
                                    .push("Node import has no module".into());
                                results.push(resolution);
                                continue;
                            };
                            let (file_path, is_dir) = Self::node_module_to_file(
                                &package_root,
                                &params.package,
                                module_path,
                            )?;
                            if let Some(fp) = file_path {
                                resolution.resolved.push(ImportSymbolLocation {
                                    symbol: module_path.to_string(),
                                    file: fp.to_string_lossy().into(),
                                    line: 1,
                                    column: 1,
                                    end_line: None,
                                    end_column: None,
                                    kind: Some("module".into()),
                                    status: ImportResolutionStatus::Resolved,
                                    note: if is_dir {
                                        Some("directory index (index.js/ts)".into())
                                    } else {
                                        None
                                    },
                                });
                            } else {
                                resolution.resolved.push(ImportSymbolLocation {
                                    symbol: module_path.to_string(),
                                    file: format!("{}/(unresolved module)", package_root.display()),
                                    line: 1,
                                    column: 1,
                                    end_line: None,
                                    end_column: None,
                                    kind: None,
                                    status: ImportResolutionStatus::NotFound,
                                    note: Some("Module path not found".into()),
                                });
                            }
                        }
                    } else {
                        resolution
                            .diagnostics
                            .push("Unsupported Node import form".into());
                    }
                    reserve_results(&mut result_count, resolution.resolved.len())?;
                    cache_mutex
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(
                            "node",
                            &params.package,
                            &context_key,
                            &raw,
                            resolution.clone(),
                        );
                    results.push(resolution);
                }
            }
            other => diagnostics.push(format!("Unsupported language '{other}'")),
        }

        let any_resolved = results.iter().any(|r| {
            r.resolved
                .iter()
                .any(|s| matches!(s.status, ImportResolutionStatus::Resolved))
        });

        Ok(ImportResolutionResponse {
            results,
            diagnostics,
            any_resolved,
        })
    }

    /// Internal helper: resolve Rust module file from segments.
    fn resolve_rust_module_file(
        crate_root: &std::path::Path,
        segments: &[String],
    ) -> Result<(Option<std::path::PathBuf>, bool)> {
        if segments.iter().any(|segment| {
            segment.is_empty()
                || !segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
        }) {
            anyhow::bail!("Invalid Rust module path");
        }
        if segments.is_empty() {
            if let Ok(lib_rs) =
                crate::doc_engine::finder::resolve_package_file(crate_root, "lib.rs")
            {
                return Ok((Some(lib_rs), true));
            }
        }
        let relative = segments.join("/");
        let direct = format!("{relative}.rs");
        if let Ok(direct_rs) = crate::doc_engine::finder::resolve_package_file(crate_root, &direct)
        {
            return Ok((Some(direct_rs), true));
        }
        let module = format!("{relative}/mod.rs");
        if let Ok(mod_rs) = crate::doc_engine::finder::resolve_package_file(crate_root, &module) {
            return Ok((Some(mod_rs), true));
        }
        Ok((None, false))
    }

    /// Search for given Rust symbols in a file, returning (symbol, line, kind).
    fn search_rust_symbols_in_file(
        path: &std::path::Path,
        symbols: &[String],
    ) -> Result<Vec<(String, u32, Option<String>)>> {
        crate::doc_engine::finder::ensure_source_file_size(path)?;
        let content = std::fs::read_to_string(path)?;
        let mut out = Vec::new();
        for sym in symbols {
            let pattern = format!(
                r"(?m)^(?:\s*(?:pub\s+(?:crate\s+)?)?(?:async\s+)?)((fn|struct|enum|trait|type|const|static)\s+{})\b",
                regex::escape(sym)
            );
            if let Ok(re) = Regex::new(&pattern) {
                if let Some(mat) = re.find(&content) {
                    let kind_caps = Regex::new(&format!(
                        r"(fn|struct|enum|trait|type|const|static)\s+{}",
                        regex::escape(sym)
                    ))
                    .ok()
                    .and_then(|regex| regex.captures(mat.as_str()));
                    let kind = kind_caps
                        .and_then(|c| c.get(1))
                        .map(|m| m.as_str().to_string());
                    let line = one_based_line(&content, mat.start());
                    out.push((sym.clone(), line, kind));
                }
            }
        }
        Ok(out)
    }

    /// Scan a Rust source file for simple `pub use path::to::Symbol;` re-exports.
    /// Returns Vec of (`public_symbol`, `target_full_path`).
    fn scan_rust_reexports(file: &std::path::Path) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        crate::doc_engine::finder::ensure_source_file_size(file)?;
        if let Ok(content) = std::fs::read_to_string(file) {
            // Pattern: pub use foo::bar::Baz;
            let re = Regex::new(r"(?m)^\s*pub\s+use\s+([A-Za-z0-9_:]+)::([A-Za-z0-9_]+)\s*;")?;
            for caps in re.captures_iter(&content) {
                if let (Some(base), Some(symbol)) = (caps.get(1), caps.get(2)) {
                    let base = base.as_str();
                    let symbol = symbol.as_str();
                    out.push((symbol.to_string(), format!("{base}::{symbol}")));
                }
            }
        }
        Ok(out)
    }

    /// Convert Python module path segments (relative to package root) into a source file.
    /// Returns (`Some(file_path)`, `is_package_init`) if resolved.
    fn python_module_to_file(
        package_root: &std::path::Path,
        segments: &[&str],
    ) -> Result<(Option<std::path::PathBuf>, bool)> {
        if segments.iter().any(|segment| {
            segment.is_empty()
                || !segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
        }) {
            anyhow::bail!("Invalid Python module path");
        }
        if package_root.is_file() {
            return Ok((Some(std::fs::canonicalize(package_root)?), false));
        }
        let package_dir_name = package_root
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.replace('-', "_"));
        let segments = if segments.first().is_some_and(|segment| {
            package_dir_name
                .as_deref()
                .is_some_and(|name| segment.replace('-', "_") == name)
        }) {
            segments.get(1..).unwrap_or_default()
        } else {
            segments
        };

        if segments.is_empty() {
            if let Ok(init_py) =
                crate::doc_engine::finder::resolve_package_file(package_root, "__init__.py")
            {
                return Ok((Some(init_py), true));
            }
            return Ok((None, false));
        }
        let relative = segments.join("/");
        let module_file = format!("{relative}.py");
        if let Ok(file_py) =
            crate::doc_engine::finder::resolve_package_file(package_root, &module_file)
        {
            return Ok((Some(file_py), false));
        }
        let init_file = format!("{relative}/__init__.py");
        if let Ok(init_py) =
            crate::doc_engine::finder::resolve_package_file(package_root, &init_file)
        {
            return Ok((Some(init_py), true));
        }
        Ok((None, false))
    }

    /// Heuristic Python symbol search: looks for class / def definitions.
    fn search_python_symbol(file: &std::path::Path, symbol: &str) -> Result<Option<(u32, String)>> {
        crate::doc_engine::finder::ensure_source_file_size(file)?;
        let Ok(content) = std::fs::read_to_string(file) else {
            return Ok(None);
        };
        let class_re = Regex::new(&format!(r"(?m)^class\s+{}\b", regex::escape(symbol)))?;
        if let Some(m) = class_re.find(&content) {
            let line = one_based_line(&content, m.start());
            return Ok(Some((line, "class".into())));
        }
        let def_re = Regex::new(&format!(r"(?m)^def\s+{}\b", regex::escape(symbol)))?;
        if let Some(m) = def_re.find(&content) {
            let line = one_based_line(&content, m.start());
            return Ok(Some((line, "function".into())));
        }
        if let Some(line) = Self::python_all_export_line(&content, symbol)? {
            return Ok(Some((line, "export".into())));
        }
        Ok(None)
    }

    fn python_all_export_line(content: &str, symbol: &str) -> Result<Option<u32>> {
        let all_re = Regex::new(r"(?ms)^__all__\s*=\s*\[(?P<items>.*?)\]")?;
        let Some(items) = all_re
            .captures(content)
            .and_then(|captures| captures.name("items"))
        else {
            return Ok(None);
        };
        let symbol_re = Regex::new(&format!(r#"[\"']{}[\"']"#, regex::escape(symbol)))?;
        let Some(found) = symbol_re.find(items.as_str()) else {
            return Ok(None);
        };
        let offset = items
            .start()
            .checked_add(found.start())
            .ok_or_else(|| anyhow::anyhow!("Python export byte offset overflow"))?;
        Ok(Some(one_based_line(content, offset)))
    }

    /// Resolve a Node (ESM) module path to a concrete file (js/ts) or directory index.
    /// Returns (`file_path`, `is_directory_index`).
    fn node_module_to_file(
        package_root: &std::path::Path,
        package_name: &str,
        module_path: &str,
    ) -> Result<(Option<std::path::PathBuf>, bool)> {
        let module = module_path.trim();
        let rel = if module == package_name {
            ""
        } else if let Some(subpath) = module.strip_prefix(&format!("{package_name}/")) {
            subpath
        } else {
            module.strip_prefix("./").unwrap_or(module)
        };
        if rel.starts_with('/')
            || rel.starts_with("../")
            || rel.split('/').any(|segment| segment == "..")
        {
            anyhow::bail!("Invalid Node module path");
        }
        if !rel.is_empty() {
            if let Ok(base) = crate::doc_engine::finder::resolve_package_file(package_root, rel) {
                return Ok((Some(base), false));
            }
        }
        for ext in &["js", "ts", "mjs", "cjs"] {
            let candidate = if rel.is_empty() {
                format!("index.{ext}")
            } else {
                format!("{rel}.{ext}")
            };
            if let Ok(file) =
                crate::doc_engine::finder::resolve_package_file(package_root, &candidate)
            {
                return Ok((Some(file), rel.is_empty()));
            }
        }
        if !rel.is_empty() {
            for ix in &["index.ts", "index.js", "index.mjs", "index.cjs"] {
                let candidate = format!("{rel}/{ix}");
                if let Ok(file) =
                    crate::doc_engine::finder::resolve_package_file(package_root, &candidate)
                {
                    return Ok((Some(file), true));
                }
            }
        }
        Ok((None, false))
    }

    /// Heuristic Node symbol search for exported entities.
    fn search_node_symbol(file: &std::path::Path, symbol: &str) -> Result<Option<(u32, String)>> {
        Ok(Self::search_node_symbols_in_file(file, &[symbol])?.remove(symbol))
    }

    fn search_node_symbols_in_file(
        file: &std::path::Path,
        symbols: &[&str],
    ) -> Result<HashMap<String, (u32, String)>> {
        crate::doc_engine::finder::ensure_source_file_size(file)?;
        let Ok(content) = std::fs::read_to_string(file) else {
            return Ok(HashMap::new());
        };
        let requested: HashSet<&str> = symbols.iter().copied().collect();
        let declaration = Regex::new(
            r"(?m)^\s*(?:export\s+)?(?P<kind>class|function|const|let|var)\s+(?P<name>[A-Za-z_$][A-Za-z0-9_$]*)\b",
        )?;
        let mut found = HashMap::new();
        for captures in declaration.captures_iter(&content) {
            let Some(name) = captures.name("name").map(|capture| capture.as_str()) else {
                continue;
            };
            if requested.contains(name) && !found.contains_key(name) {
                let Some(matched) = captures.get(0) else {
                    continue;
                };
                let line = one_based_line(&content, matched.start());
                let kind = match captures
                    .name("kind")
                    .map(|capture| capture.as_str())
                    .unwrap_or_default()
                {
                    "let" | "var" => "var",
                    other => other,
                };
                found.insert(name.to_string(), (line, kind.to_string()));
            }
        }
        Ok(found)
    }

    /// Get implementation context from a local environment for various languages.
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn get_implementation_context(
        &self,
        language: &str,
        package_name: &str,
        item_path: &str, // Format: "path/to/file.py#my_function"
        context_path: Option<&str>,
    ) -> Result<ImplementationContext> {
        let (relative_path, item_name) = item_path
            .split_once('#')
            .context("Invalid item_path format. Expected 'path/to/file#item_name'")?;

        let context_dir = self.resolve_context_dir(context_path);

        match language {
            "python" => {
                self.python_processor
                    .get_implementation_context(
                        package_name,
                        &context_dir,
                        relative_path,
                        item_name,
                    )
                    .await
            }
            "node" => {
                self.node_processor
                    .get_implementation_context(
                        package_name,
                        &context_dir,
                        relative_path,
                        item_name,
                    )
                    .await
            }
            "rust" => {
                // New RustProcessor integration: leverage locally downloaded crate sources.
                self.rust_processor
                    .get_implementation_context(
                        package_name,
                        &context_dir,
                        relative_path,
                        item_name,
                    )
                    .await
            }
            _ => anyhow::bail!(
                "Unsupported language: '{language}'. Supported languages are 'python' and 'node'."
            ),
        }
    }

    /// Ensure crate documentation is available and indexed
    async fn ensure_crate_docs(
        &self,
        crate_name: &str,
        version: Option<&str>,
    ) -> Result<Arc<CrateDocumentation>> {
        // Resolve `None` and the explicit `latest` alias before consulting any
        // memory or persistent cache. This keeps all documentation cache keys
        // immutable and makes a registry version advance immediately visible.
        let target_version = self.resolve_requested_version(crate_name, version).await?;
        let cache_key = format!("{crate_name}@{target_version}");

        // Check memory cache first
        {
            let mut cache = self.memory_cache.lock().await;
            if let Some(docs) = cache.get(&cache_key) {
                return Ok(Arc::clone(docs));
            }
        }

        // Check if we have cached search index data
        if let Some(search_data) = self.cache.get_crate_index(crate_name, &target_version)? {
            let docs = CrateDocumentation::new_from_search_index(search_data, &self.index).await?;
            let docs = Arc::new(docs);

            // Update memory cache
            {
                let mut cache = self.memory_cache.lock().await;
                cache.put(cache_key, Arc::clone(&docs));
            }

            return Ok(docs);
        }

        // Need to fetch search index from docs.rs
        info!(
            "Fetching search index for {}@{}",
            crate_name, target_version
        );

        let search_data = self.fetch_search_index(crate_name, &target_version).await?;
        let docs =
            CrateDocumentation::new_from_search_index(search_data.clone(), &self.index).await?;

        // Cache the search index data
        self.cache
            .store_crate_index(crate_name, &target_version, &search_data)?;

        let docs = Arc::new(docs);

        // Update memory cache
        {
            let mut cache = self.memory_cache.lock().await;
            cache.put(cache_key, Arc::clone(&docs));
        }

        Ok(docs)
    }

    /// Clear all cache entries
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn clear_all_cache(&self) -> Result<CacheOperationResult> {
        {
            let mut mem = self.memory_cache.lock().await;
            mem.clear();
        }
        {
            let mut python = self.python_semantic_cache.lock().await;
            python.clear();
        }
        self.cache.clear_all()
    }

    /// Clear cache entries for a specific crate
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    #[expect(clippy::unused_async, reason = "keeps the cache API uniformly async")]
    pub async fn clear_crate_cache(&self, crate_name: &str) -> Result<CacheOperationResult> {
        self.cache.clear_crate(crate_name)
    }

    /// Get cache statistics
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    #[expect(clippy::unused_async, reason = "keeps the cache API uniformly async")]
    pub async fn get_cache_stats(&self) -> Result<CacheStatistics> {
        self.cache.get_enhanced_stats()
    }

    /// Cleanup expired cache entries
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    #[expect(clippy::unused_async, reason = "keeps the cache API uniformly async")]
    pub async fn cleanup_expired_cache(&self) -> Result<CacheOperationResult> {
        self.cache.cleanup_expired_entries()
    }

    /// Fetch search index from docs.rs
    async fn fetch_search_index(&self, crate_name: &str, version: &str) -> Result<SearchIndexData> {
        let scraper = scraper::DocsRsScraper::new()?;
        scraper.fetch_search_index(crate_name, version).await
    }
}

/// Documentation for a specific crate
#[derive(Debug, Serialize, Deserialize)]
pub struct CrateDocumentation {
    crate_name: String,
    version: String,
    search_index_data: SearchIndexData,
    #[serde(skip)]
    trait_impl_index: TraitImplIndex,
    #[serde(skip)]
    symbol_index: Option<SymbolIndex>,
}

impl CrateDocumentation {
    /// Create new crate documentation from search index data
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn new_from_search_index(
        search_index_data: SearchIndexData,
        index_core: &IndexCore,
    ) -> Result<Self> {
        // Convert to index_core types
        let index_core_search_data = crate::index_core::traits::SearchIndexData {
            crate_name: search_index_data.crate_name.clone(),
            version: search_index_data.version.clone(),
            items: search_index_data
                .items
                .iter()
                .map(|item| crate::index_core::traits::SearchIndexItem {
                    name: item.name.clone(),
                    kind: item.kind.clone(),
                    path: item.path.clone(),
                    description: item.description.clone(),
                    parent_index: item.parent_index,
                })
                .collect(),
            paths: search_index_data.paths.clone(),
        };

        // Build indexes from search data
        let trait_impl_index = TraitImplIndex::from_search_index(&index_core_search_data)?;
        let symbol_index =
            Some(SymbolIndex::from_search_index(&index_core_search_data, index_core).await?);

        Ok(Self {
            crate_name: search_index_data.crate_name.clone(),
            version: search_index_data.version.clone(),
            search_index_data,
            trait_impl_index,
            symbol_index,
        })
    }

    /// Get documentation for a specific item (now uses on-demand scraping)
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn get_item_doc(&self, path: &str) -> Result<ItemDoc> {
        // Use scraper to fetch item documentation on-demand
        let scraper = scraper::DocsRsScraper::new()?;
        scraper
            .fetch_item_doc(&self.crate_name, &self.version, path)
            .await
    }

    /// List all implementations of a trait
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn list_trait_impls(&self, trait_path: &str) -> Result<Vec<TraitImpl>> {
        let impls = self.trait_impl_index.get_trait_impls(trait_path)?;
        // Convert from index_core types to doc_engine types
        Ok(impls
            .into_iter()
            .map(|impl_data| TraitImpl {
                for_type: impl_data.for_type,
                trait_path: impl_data.trait_path,
                generics: impl_data.generics,
                where_clause: impl_data.where_clause,
                source_span: impl_data.source_span.map(Into::into),
                impl_id: impl_data.impl_id,
                items: impl_data
                    .items
                    .into_iter()
                    .map(|item| ImplItem {
                        name: item.name,
                        kind: item.kind,
                        signature: item.signature,
                        doc: item.doc,
                        source_location: item.source_location.map(Into::into),
                    })
                    .collect(),
                is_blanket: impl_data.is_blanket,
                is_synthetic: impl_data.is_synthetic,
            })
            .collect())
    }

    /// List all trait implementations for a type
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn list_impls_for_type(&self, type_path: &str) -> Result<Vec<TypeImpl>> {
        let impls = self.trait_impl_index.get_type_impls(type_path)?;
        // Convert from index_core types to doc_engine types
        Ok(impls
            .into_iter()
            .map(|impl_data| TypeImpl {
                trait_path: impl_data.trait_path,
                generics: impl_data.generics,
                where_clause: impl_data.where_clause,
                source_span: impl_data.source_span.map(Into::into),
                impl_id: impl_data.impl_id,
                items: impl_data
                    .items
                    .into_iter()
                    .map(|item| ImplItem {
                        name: item.name,
                        kind: item.kind,
                        signature: item.signature,
                        doc: item.doc,
                        source_location: item.source_location.map(Into::into),
                    })
                    .collect(),
                is_blanket: impl_data.is_blanket,
                is_synthetic: impl_data.is_synthetic,
            })
            .collect())
    }

    /// Get source code snippet for an item
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn source_snippet(
        &self,
        item_path: &str,
        context_lines: u32,
    ) -> Result<SourceSnippet> {
        if self.find_item_by_path(item_path).is_none() {
            return Err(anyhow::anyhow!("Item not found: {item_path}"));
        }
        let scraper = scraper::DocsRsScraper::new()?;
        scraper
            .fetch_source_snippet(&self.crate_name, &self.version, item_path, context_lines)
            .await
    }

    /// Search for symbols within the crate
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn search_symbols(
        &self,
        query: &str,
        kinds: Option<&[String]>,
        limit: u32,
    ) -> Result<Vec<SymbolSearchResult>> {
        if let Some(symbol_index) = &self.symbol_index {
            let results =
                symbol_index.search(query, kinds, usize::try_from(limit).unwrap_or(usize::MAX))?;
            // Convert from index_core types to doc_engine types
            Ok(results
                .into_iter()
                .map(|result| SymbolSearchResult {
                    path: result.path,
                    kind: result.kind,
                    score: result.score,
                    doc_summary: result.doc_summary,
                    source_location: result.source_location.map(Into::into),
                    visibility: result.visibility,
                    signature: result.signature,
                    module_path: result.module_path,
                })
                .collect())
        } else {
            Ok(Vec::new())
        }
    }

    /// Find an item by its path in search index data
    fn find_item_by_path(&self, path: &str) -> Option<SearchIndexItem> {
        let requested = path
            .strip_prefix(&format!("{}::", self.crate_name))
            .unwrap_or(path);
        for item in &self.search_index_data.items {
            let indexed = item
                .path
                .strip_prefix(&format!("{}::", self.crate_name))
                .unwrap_or(&item.path);
            let legacy_full_path = format!("{indexed}::{}", item.name);
            if indexed == requested || legacy_full_path == requested {
                return Some(item.clone());
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        reason = "test assertions intentionally fail fast"
    )]

    use super::*;
    #[cfg(feature = "integration-tests")]
    use std::fs;
    #[cfg(feature = "integration-tests")]
    use std::path::Path;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_doc_engine_creation() {
        let temp_dir = tempdir().unwrap();
        let engine = DocEngine::new(temp_dir.path()).await;
        assert!(engine.is_ok());
    }

    #[tokio::test]
    async fn repeated_source_read_fetches_once_and_reuses_persistent_cache() {
        let temp_dir = tempdir().unwrap();
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        let make_snippet = || SourceSnippet {
            code: "pub struct Cached;".to_string(),
            file: "src/lib.rs".to_string(),
            line_start: 10,
            line_end: 10,
            context_lines: 2,
            highlighted_line: Some(10),
            language: "rust".to_string(),
        };

        let engine = DocEngine::new(temp_dir.path()).await.unwrap();
        let first = engine
            .get_or_fetch_source_snippet("cache-fixture", "1.2.3", "module::Cached", 2, async {
                fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(make_snippet())
            })
            .await
            .unwrap();
        let after_cold = engine.get_cache_stats().await.unwrap();
        assert_eq!(after_cold.hits, 0);
        assert_eq!(after_cold.misses, 1);
        assert_eq!(after_cold.writes, 1);
        assert_eq!(after_cold.requests, 1);
        assert!(after_cold.total_entries >= 2);

        let second = engine
            .get_or_fetch_source_snippet("cache-fixture", "1.2.3", "module::Cached", 2, async {
                fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(make_snippet())
            })
            .await
            .unwrap();
        let after_warm = engine.get_cache_stats().await.unwrap();
        assert_eq!(after_warm.hits, 1);
        assert_eq!(after_warm.misses, 1);
        assert_eq!(after_warm.writes, 1);
        assert_eq!(after_warm.requests, 2);

        let restarted_engine = DocEngine::new(temp_dir.path()).await.unwrap();
        let after_restart = restarted_engine
            .get_or_fetch_source_snippet("cache-fixture", "1.2.3", "module::Cached", 2, async {
                fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(make_snippet())
            })
            .await
            .unwrap();

        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(first.code, "pub struct Cached;");
        assert_eq!(second.code, first.code);
        assert_eq!(after_restart.code, first.code);
    }

    #[tokio::test]
    async fn latest_resolution_advance_never_returns_a_stale_source_alias() {
        let temp_dir = tempdir().unwrap();
        let engine = DocEngine::new(temp_dir.path()).await.unwrap();
        let latest_calls = std::sync::atomic::AtomicUsize::new(0);
        let fetches = std::sync::atomic::AtomicUsize::new(0);

        let first_version = DocEngine::resolve_requested_version_with(Some("latest"), || async {
            latest_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("1.0.0".to_string())
        })
        .await
        .unwrap();
        let first = engine
            .get_or_fetch_source_snippet(
                "advancing-fixture",
                &first_version,
                "module::Current",
                2,
                async {
                    fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(SourceSnippet {
                        code: "pub const VERSION: &str = \"1.0.0\";".to_string(),
                        file: "src/lib.rs".to_string(),
                        line_start: 1,
                        line_end: 1,
                        context_lines: 2,
                        highlighted_line: Some(1),
                        language: "rust".to_string(),
                    })
                },
            )
            .await
            .unwrap();

        // Simulate crates.io advancing while the same process and persistent
        // cache still contain the previous concrete release.
        let second_version = DocEngine::resolve_requested_version_with(Some("latest"), || async {
            latest_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("2.0.0".to_string())
        })
        .await
        .unwrap();
        let second = engine
            .get_or_fetch_source_snippet(
                "advancing-fixture",
                &second_version,
                "module::Current",
                2,
                async {
                    fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(SourceSnippet {
                        code: "pub const VERSION: &str = \"2.0.0\";".to_string(),
                        file: "src/lib.rs".to_string(),
                        line_start: 1,
                        line_end: 1,
                        context_lines: 2,
                        highlighted_line: Some(1),
                        language: "rust".to_string(),
                    })
                },
            )
            .await
            .unwrap();

        assert_eq!(latest_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(first_version, "1.0.0");
        assert_eq!(second_version, "2.0.0");
        assert!(first.code.contains("1.0.0"));
        assert!(second.code.contains("2.0.0"));
        assert!(
            engine
                .cache
                .get_source_snippet("advancing-fixture", "latest", "module::Current", 2)
                .unwrap()
                .is_none(),
            "the moving alias must never be admitted to the cache"
        );
    }

    #[tokio::test]
    async fn exact_version_resolution_does_not_call_latest_metadata() {
        let latest_calls = std::sync::atomic::AtomicUsize::new(0);
        let resolved = DocEngine::resolve_requested_version_with(Some("1.2.3"), || async {
            latest_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("9.9.9".to_string())
        })
        .await
        .unwrap();

        assert_eq!(resolved, "1.2.3");
        assert_eq!(latest_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_search_crates() {
        let temp_dir = tempdir().unwrap();
        let engine = DocEngine::new(temp_dir.path()).await.unwrap();

        // This test requires network access
        if std::env::var("ENABLE_NETWORK_TESTS").is_ok() {
            let results = engine.search_crates("serde", 5).await.unwrap();
            assert!(!results.is_empty());
            assert!(results.iter().any(|r| r.name == "serde"));
        }
    }

    #[tokio::test]
    async fn test_crate_documentation_from_search_index() {
        let temp_dir = tempdir().unwrap();
        let index_core = IndexCore::new(temp_dir.path()).unwrap();

        let search_data = SearchIndexData {
            crate_name: "test_crate".to_string(),
            version: "1.0.0".to_string(),
            items: vec![SearchIndexItem {
                name: "TestStruct".to_string(),
                kind: "struct".to_string(),
                path: "test_crate::TestStruct".to_string(),
                description: "A test struct".to_string(),
                parent_index: None,
            }],
            paths: vec!["test_crate".to_string()],
        };

        let docs = CrateDocumentation::new_from_search_index(search_data, &index_core).await;
        assert!(docs.is_ok());

        let docs = docs.unwrap();
        assert_eq!(docs.crate_name, "test_crate");
        assert_eq!(docs.version, "1.0.0");
    }

    #[test]
    fn python_module_resolution_accepts_package_qualified_paths() {
        let temp = tempdir().unwrap();
        let package_root = temp.path().join("pytestlab");
        let measurements = package_root.join("measurements");
        std::fs::create_dir_all(&measurements).unwrap();
        std::fs::write(package_root.join("__init__.py"), "__all__ = []\n").unwrap();
        std::fs::write(measurements.join("__init__.py"), "__all__ = []\n").unwrap();

        let (root, root_is_package) =
            DocEngine::python_module_to_file(&package_root, &["pytestlab"]).unwrap();
        assert_eq!(
            root,
            Some(std::fs::canonicalize(package_root.join("__init__.py")).unwrap())
        );
        assert!(root_is_package);

        let (nested, nested_is_package) =
            DocEngine::python_module_to_file(&package_root, &["pytestlab", "measurements"])
                .unwrap();
        assert_eq!(
            nested,
            Some(std::fs::canonicalize(measurements.join("__init__.py")).unwrap())
        );
        assert!(nested_is_package);
    }

    #[test]
    fn python_symbol_resolution_honors_public_all_exports() {
        let temp = tempdir().unwrap();
        let init = temp.path().join("__init__.py");
        std::fs::write(
            &init,
            concat!(
                "__all__ = [\n",
                "    \"Bench\",\n",
                "    'MeasurementSession',\n",
                "]\n",
                "# NotExported is only mentioned outside __all__.\n",
            ),
        )
        .unwrap();

        assert_eq!(
            DocEngine::search_python_symbol(&init, "Bench").unwrap(),
            Some((2, "export".to_string()))
        );
        assert_eq!(
            DocEngine::search_python_symbol(&init, "MeasurementSession").unwrap(),
            Some((3, "export".to_string()))
        );
        assert_eq!(
            DocEngine::search_python_symbol(&init, "NotExported").unwrap(),
            None
        );
    }

    #[cfg(feature = "integration-tests")]
    struct CargoHomeGuard(Option<String>);

    #[cfg(feature = "integration-tests")]
    impl CargoHomeGuard {
        fn set(path: &Path) -> Self {
            let old_value = std::env::var("CARGO_HOME").ok();
            std::env::set_var("CARGO_HOME", path);
            Self(old_value)
        }
    }

    #[cfg(feature = "integration-tests")]
    impl Drop for CargoHomeGuard {
        fn drop(&mut self) {
            if let Some(old_value) = &self.0 {
                std::env::set_var("CARGO_HOME", old_value);
            } else {
                std::env::remove_var("CARGO_HOME");
            }
        }
    }

    #[cfg(feature = "integration-tests")]
    fn setup_crate() -> (tempfile::TempDir, CargoHomeGuard) {
        let temp = tempdir().unwrap();
        let guard = CargoHomeGuard::set(temp.path());
        let crate_dir = temp
            .path()
            .join("registry")
            .join("src")
            .join("test-reg")
            .join("mycrate-0.1.0");
        fs::create_dir_all(crate_dir.join("src")).unwrap();
        fs::write(
            crate_dir.join("src/lib.rs"),
            concat!(
                "/// Example struct\n",
                "pub struct MyStruct;\n\n",
                "/// Example function\n",
                "pub fn my_fn() {}\n",
            ),
        )
        .unwrap();
        (temp, guard)
    }

    #[tokio::test(flavor = "current_thread")]
    #[cfg(feature = "integration-tests")]
    #[allow(clippy::await_holding_lock)]
    async fn get_item_doc_from_local_sources() {
        let _env_lock = crate::doc_engine::finder::CARGO_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (dir, _guard) = setup_crate();
        let cache_dir = tempdir().unwrap();
        let engine = DocEngine::new(cache_dir.path()).await.unwrap();
        let doc = engine
            .get_item_doc("mycrate", "mycrate::MyStruct", Some("0.1.0"))
            .await
            .unwrap();
        assert_eq!(doc.kind, "struct");
        assert_eq!(doc.rendered_markdown, "Example struct");
        assert!(dir.path().join("registry").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    #[cfg(feature = "integration-tests")]
    #[allow(clippy::await_holding_lock)]
    async fn rust_import_cache_is_scoped_by_version_and_root() {
        let _env_lock = crate::doc_engine::finder::CARGO_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cargo_home = tempdir().unwrap();
        let _guard = CargoHomeGuard::set(cargo_home.path());
        let registry = cargo_home.path().join("registry/src/test-reg");
        for version in ["1.0.0", "2.0.0"] {
            let source_dir = registry.join(format!("demo-{version}/src"));
            fs::create_dir_all(&source_dir).unwrap();
            fs::write(source_dir.join("lib.rs"), "pub struct Marker;\n").unwrap();
        }

        let cache_dir = tempdir().unwrap();
        let engine = DocEngine::new(cache_dir.path()).await.unwrap();
        let resolve = |version: &str| crate::doc_engine::types::ImportResolutionParams {
            language: "rust".to_string(),
            package: "demo".to_string(),
            version: Some(version.to_string()),
            import_line: Some("use demo::Marker;".to_string()),
            code_block: None,
            context_path: None,
        };

        let first = engine.resolve_imports(&resolve("1.0.0")).await.unwrap();
        let second = engine.resolve_imports(&resolve("2.0.0")).await.unwrap();
        let first_file = &first.results[0].resolved[0].file;
        let second_file = &second.results[0].resolved[0].file;
        assert!(first_file.contains("demo-1.0.0"));
        assert!(second_file.contains("demo-2.0.0"));
        assert_ne!(first_file, second_file);
    }

    #[cfg(all(feature = "integration-tests", unix))]
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn rust_import_rejects_symlinked_source_root_escape() {
        let _env_lock = crate::doc_engine::finder::CARGO_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cargo_home = tempdir().unwrap();
        let _guard = CargoHomeGuard::set(cargo_home.path());
        let crate_root = cargo_home.path().join("registry/src/test-reg/escape-1.0.0");
        let external_source = cargo_home.path().join("external-source");
        fs::create_dir_all(&crate_root).unwrap();
        fs::create_dir_all(&external_source).unwrap();
        fs::write(external_source.join("lib.rs"), "pub struct Marker;\n").unwrap();
        std::os::unix::fs::symlink(&external_source, crate_root.join("src")).unwrap();

        let cache_dir = tempdir().unwrap();
        let engine = DocEngine::new(cache_dir.path()).await.unwrap();
        let params = crate::doc_engine::types::ImportResolutionParams {
            language: "rust".to_string(),
            package: "escape".to_string(),
            version: Some("1.0.0".to_string()),
            import_line: Some("use escape::Marker;".to_string()),
            code_block: None,
            context_path: None,
        };

        let error = engine.resolve_imports(&params).await.unwrap_err();
        assert!(error.to_string().contains("escapes the crate root"));
    }
}
