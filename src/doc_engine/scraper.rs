//! Docs.rs scraper module for fetching documentation from docs.rs
//!
//! This module handles web scraping of pre-built documentation from docs.rs,
//! replacing the previous approach of building rustdoc JSON locally.

use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use scraper::{ElementRef, Html, Selector};

use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tracing::{debug, info, instrument, warn};
use url::Url;

use crate::doc_engine::types::{ItemDoc, SourceLocation, SourceSnippet};

const MAX_RUSTDOC_RESOURCE_BYTES: usize = 32 * 1024 * 1024;
const MAX_RUSTDOC_ITEMS: usize = 250_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustdocAssets {
    crate_root: Url,
    search_root: Url,
    all_items: Url,
}

#[derive(Debug, Clone)]
struct StringdexColumnMeta {
    counts: Vec<usize>,
    hashes: Vec<Vec<u8>>,
    empty_rows: HashSet<usize>,
}

type StringdexColumn = Vec<Option<Vec<u8>>>;

/// Docs.rs scraper for fetching documentation
pub struct DocsRsScraper {
    client: Client,
    base_url: String,
}

use crate::doc_engine::types::{SearchIndexData, SearchIndexItem};

/// Configuration for the docs.rs scraper
#[derive(Debug, Clone)]
pub struct ScraperConfig {
    pub timeout: Duration,
    pub max_retries: u32,
    pub retry_delay: Duration,
    pub user_agent: String,
    pub head_timeout: Duration,
    pub fetch_timeout: Duration,
}

impl Default for ScraperConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            max_retries: 2,
            retry_delay: Duration::from_millis(500),
            user_agent: "dociium-scraper/1.0".to_string(),
            head_timeout: Duration::from_secs(5),
            fetch_timeout: Duration::from_secs(10),
        }
    }
}

impl DocsRsScraper {
    /// Create a new docs.rs scraper
    ///
    /// # Errors
    /// Returns an error if the HTTP client cannot be initialized.
    pub fn new() -> Result<Self> {
        Self::with_config(ScraperConfig::default())
    }

    /// Create a new docs.rs scraper with custom configuration
    ///
    /// # Errors
    /// Returns an error if the HTTP client cannot be initialized.
    pub fn with_config(config: ScraperConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(config.timeout)
            .user_agent(config.user_agent)
            .gzip(true)
            .build()
            .context("Failed to create HTTP client for scraper")?;

        Ok(Self {
            client,
            base_url: "https://docs.rs".to_string(),
        })
    }

    /// Fetch and parse documentation for a specific item
    #[instrument(skip(self), fields(crate_name = %crate_name, version = %version, item_path = %item_path))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn fetch_item_doc(
        &self,
        crate_name: &str,
        version: &str,
        item_path: &str,
    ) -> Result<ItemDoc> {
        info!(
            "Fetching documentation for {}@{}: {}",
            crate_name, version, item_path
        );

        // Try to discover the correct URL for the item's documentation page
        let url = self
            .discover_item_url(crate_name, version, item_path)
            .await?;
        debug!("Fetching from URL: {}", url);
        let item_anchor = Url::parse(&url)
            .context("Invalid discovered rustdoc item URL")?
            .fragment()
            .map(str::to_string);

        // Fetch the HTML content
        let html_content = self.fetch_html(&url).await?;
        let document = Html::parse_document(&html_content);

        // Parse the documentation content
        let item_doc =
            Self::parse_item_documentation_at(&document, item_path, item_anchor.as_deref())?;

        info!("Successfully fetched documentation for {}", item_path);
        Ok(item_doc)
    }

    /// Fetch the real source range linked from a rustdoc item page.
    #[instrument(skip(self), fields(crate_name = %crate_name, version = %version, item_path = %item_path))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn fetch_source_snippet(
        &self,
        crate_name: &str,
        version: &str,
        item_path: &str,
        context_lines: u32,
    ) -> Result<SourceSnippet> {
        let item_url = self
            .discover_item_url(crate_name, version, item_path)
            .await?;
        let item_url = Url::parse(&item_url)
            .with_context(|| format!("Invalid rustdoc item URL for {item_path}"))?;
        let item_anchor = item_url.fragment().map(str::to_string);
        let item_html = self
            .fetch_html(item_url.as_str())
            .await
            .with_context(|| format!("Failed to fetch rustdoc item page {item_url}"))?;
        let source_href = {
            let item_document = Html::parse_document(&item_html);
            let source_selector = Selector::parse("a.src, a.src-link")
                .map_err(|error| anyhow!("Invalid source-link selector: {error}"))?;
            let source_link = if let Some(anchor) = item_anchor.as_deref() {
                Self::associated_item_section(&item_document, anchor)?
                    .select(&source_selector)
                    .next()
            } else {
                item_document.select(&source_selector).next()
            };
            source_link
                .and_then(|element| element.value().attr("href"))
                .map(str::to_string)
                .ok_or_else(|| {
                    anyhow!(
                        "Rustdoc item page has no source link for {crate_name}@{version}::{item_path}"
                    )
                })?
        };
        let source_location = Self::parse_source_location(&source_href).with_context(|| {
            format!(
                "Invalid rustdoc source link for {crate_name}@{version}::{item_path}: {source_href}"
            )
        })?;

        let mut source_url = item_url
            .join(&source_href)
            .with_context(|| format!("Invalid relative rustdoc source URL: {source_href}"))?;
        self.ensure_docs_rs_url(&source_url)?;
        source_url.set_fragment(None);

        let source_html = self
            .fetch_html(source_url.as_str())
            .await
            .with_context(|| format!("Failed to fetch rustdoc source page {source_url}"))?;
        Self::parse_source_snippet(&source_html, &source_location, context_lines, item_path)
    }

    /// Fetch and parse the search index for an entire crate
    #[instrument(skip(self), fields(crate_name = %crate_name, version = %version))]
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn fetch_search_index(
        &self,
        crate_name: &str,
        version: &str,
    ) -> Result<SearchIndexData> {
        info!("Fetching search index for {}@{}", crate_name, version);

        let crate_root_url = self.crate_root_url(crate_name, version)?;
        let root_html = self
            .fetch_html(crate_root_url.as_str())
            .await
            .with_context(|| {
                format!("Failed to fetch rustdoc crate page {crate_name}@{version}")
            })?;

        let search_data = match self.parse_rustdoc_assets(&root_html, &crate_root_url) {
            Ok(assets) => {
                debug!(
                    "Fetching modern sharded rustdoc search root from {}",
                    assets.search_root
                );
                let root_payload = self
                    .fetch_text(assets.search_root.as_str())
                    .await
                    .with_context(|| {
                        format!(
                            "Failed to fetch modern rustdoc search root {}",
                            assets.search_root
                        )
                    })?;
                match self
                    .fetch_stringdex_index(&assets, &root_payload, crate_name, version)
                    .await
                {
                    Ok(index) => index,
                    Err(stringdex_error) => {
                        // `all.html` is intentionally a bounded compatibility fallback.
                        // It has no descriptions or internal row relationships, so it must
                        // never replace a decodable Stringdex index.
                        warn!(
                            "Unable to decode modern rustdoc Stringdex index ({stringdex_error:#}); \
                             falling back to {}",
                            assets.all_items
                        );
                        let all_items_html = self
                            .fetch_html(assets.all_items.as_str())
                            .await
                            .with_context(|| {
                                format!(
                                    "Stringdex decoding failed ({stringdex_error:#}); fallback \
                                     rustdoc item catalogue fetch also failed: {}",
                                    assets.all_items
                                )
                            })?;
                        Self::parse_all_items(&all_items_html, crate_name, version)?
                    }
                }
            }
            Err(modern_error) => {
                let legacy_url = format!(
                    "{}/{}/{}/search-index.js",
                    self.base_url, crate_name, version
                );
                debug!(
                    "Modern rustdoc metadata unavailable ({modern_error:#}); trying legacy index {}",
                    legacy_url
                );
                let legacy_payload = self.fetch_text(&legacy_url).await.with_context(|| {
                    format!(
                        "Modern rustdoc discovery failed ({modern_error:#}); legacy search index fetch also failed"
                    )
                })?;
                Self::parse_search_index(&legacy_payload, crate_name, version)?
            }
        };

        info!(
            "Successfully fetched search index with {} items",
            search_data.items.len()
        );
        Ok(search_data)
    }

    fn crate_root_url(&self, crate_name: &str, version: &str) -> Result<Url> {
        let base = Url::parse(&format!("{}/", self.base_url.trim_end_matches('/')))
            .context("Invalid docs.rs base URL")?;
        let path = format!("{crate_name}/{version}/{}/", crate_name.replace('-', "_"));
        let url = base.join(&path).context("Invalid rustdoc crate root URL")?;
        self.ensure_docs_rs_url(&url)?;
        Ok(url)
    }

    fn ensure_docs_rs_url(&self, url: &Url) -> Result<()> {
        let base = Url::parse(&self.base_url).context("Invalid docs.rs base URL")?;
        if url.scheme() != base.scheme()
            || url.host_str() != base.host_str()
            || url.port_or_known_default() != base.port_or_known_default()
        {
            return Err(anyhow!(
                "Rustdoc URL escaped the configured documentation origin: {url}"
            ));
        }
        Ok(())
    }

    fn parse_rustdoc_assets(&self, html: &str, crate_root_url: &Url) -> Result<RustdocAssets> {
        let document = Html::parse_document(html);
        let selector = Selector::parse("meta[name=\"rustdoc-vars\"]")
            .map_err(|error| anyhow!("Invalid rustdoc metadata selector: {error}"))?;
        let metadata = document
            .select(&selector)
            .next()
            .ok_or_else(|| anyhow!("rustdoc-vars metadata not found"))?;
        let root_path = metadata
            .value()
            .attr("data-root-path")
            .ok_or_else(|| anyhow!("rustdoc-vars is missing data-root-path"))?;
        let resource_suffix = metadata
            .value()
            .attr("data-resource-suffix")
            .ok_or_else(|| anyhow!("rustdoc-vars is missing data-resource-suffix"))?;
        if resource_suffix.len() > 256
            || !resource_suffix
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || ".-_".contains(character))
        {
            return Err(anyhow!("Invalid rustdoc resource suffix"));
        }

        let resource_root = crate_root_url
            .join(root_path)
            .context("Invalid rustdoc data-root-path")?;
        let search_root_url = resource_root
            .join(&format!("search.index/root{resource_suffix}.js"))
            .context("Invalid rustdoc sharded search root URL")?;
        let all_items_url = crate_root_url
            .join("all.html")
            .context("Invalid rustdoc all-items URL")?;
        self.ensure_docs_rs_url(&search_root_url)?;
        self.ensure_docs_rs_url(&all_items_url)?;

        Ok(RustdocAssets {
            crate_root: crate_root_url.clone(),
            search_root: search_root_url,
            all_items: all_items_url,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the parser validates one compact Stringdex metadata record"
    )]
    fn parse_stringdex_root(payload: &str) -> Result<HashMap<String, StringdexColumnMeta>> {
        if payload.len() > MAX_RUSTDOC_RESOURCE_BYTES {
            return Err(anyhow!(
                "Rustdoc sharded search root exceeds {MAX_RUSTDOC_RESOURCE_BYTES} bytes"
            ));
        }

        let payload = payload.trim();
        let inner = payload
            .strip_prefix("rr_('")
            .and_then(|value| value.strip_suffix("')"))
            .or_else(|| {
                payload
                    .strip_prefix("window.rr_('")
                    .and_then(|value| value.strip_suffix("')"))
            })
            .ok_or_else(|| anyhow!("Unsupported rustdoc sharded search root callback"))?;
        let decoded: serde_json::Value =
            serde_json::from_str(inner).context("Invalid rustdoc sharded search root JSON")?;
        let columns = decoded
            .as_object()
            .ok_or_else(|| anyhow!("Rustdoc sharded search root must contain a JSON object"))?;
        if columns.is_empty() || columns.len() > 128 {
            return Err(anyhow!(
                "Rustdoc sharded search root has an invalid column count: {}",
                columns.len()
            ));
        }
        let normalized_name = columns
            .get("normalizedName")
            .ok_or_else(|| anyhow!("Rustdoc sharded search root is missing normalizedName"))?;
        if normalized_name
            .get("I")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(anyhow!(
                "Rustdoc sharded search root normalizedName index is empty"
            ));
        }

        let mut parsed = HashMap::new();
        for column_name in ["normalizedName", "name", "path", "entry", "desc"] {
            let column = columns
                .get(column_name)
                .ok_or_else(|| anyhow!("Rustdoc sharded search root is missing {column_name}"))?;
            let counts = Self::decode_stringdex_counts(
                column
                    .get("N")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| anyhow!("Stringdex {column_name} column is missing N"))?,
            )
            .with_context(|| format!("Invalid Stringdex {column_name} bucket counts"))?;
            if counts.is_empty() || counts.len() > 4096 {
                return Err(anyhow!(
                    "Stringdex {column_name} has an invalid bucket count: {}",
                    counts.len()
                ));
            }
            let item_count = counts.iter().try_fold(0usize, |total, count| {
                total
                    .checked_add(*count)
                    .ok_or_else(|| anyhow!("Stringdex {column_name} item count overflow"))
            })?;
            if item_count > MAX_RUSTDOC_ITEMS {
                return Err(anyhow!(
                    "Stringdex {column_name} exceeds {MAX_RUSTDOC_ITEMS} entries"
                ));
            }

            let hash_bytes = Self::decode_base64(
                column
                    .get("H")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| anyhow!("Stringdex {column_name} column is missing H"))?,
            )
            .with_context(|| format!("Invalid Stringdex {column_name} bucket hashes"))?;
            if hash_bytes
                .len()
                .checked_rem(counts.len())
                .is_none_or(|remainder| remainder != 0)
            {
                return Err(anyhow!(
                    "Stringdex {column_name} hash table does not align with its buckets"
                ));
            }
            let hash_width = hash_bytes
                .len()
                .checked_div(counts.len())
                .ok_or_else(|| anyhow!("Stringdex {column_name} has no hash buckets"))?;
            if !(4..=32).contains(&hash_width) {
                return Err(anyhow!(
                    "Stringdex {column_name} has unsupported hash width {hash_width}"
                ));
            }
            let hashes = hash_bytes
                .chunks_exact(hash_width)
                .map(<[u8]>::to_vec)
                .collect();

            let empty_bytes = Self::decode_base64(
                column
                    .get("E")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| anyhow!("Stringdex {column_name} column is missing E"))?,
            )
            .with_context(|| format!("Invalid Stringdex {column_name} empty-row bitmap"))?;
            let empty_rows = Self::decode_roaring_rows(&empty_bytes)
                .with_context(|| format!("Invalid Stringdex {column_name} empty-row bitmap"))?;

            parsed.insert(
                column_name.to_string(),
                StringdexColumnMeta {
                    counts,
                    hashes,
                    empty_rows,
                },
            );
        }
        Ok(parsed)
    }

    async fn fetch_stringdex_index(
        &self,
        assets: &RustdocAssets,
        root_payload: &str,
        crate_name: &str,
        version: &str,
    ) -> Result<SearchIndexData> {
        let metadata = Self::parse_stringdex_root(root_payload)?;
        let name_meta = metadata
            .get("name")
            .ok_or_else(|| anyhow!("Stringdex name metadata is unavailable"))?;
        let names = self
            .fetch_stringdex_column(assets, "name", name_meta, None)
            .await?;
        let row_count = names.len();
        if row_count == 0 || row_count > MAX_RUSTDOC_ITEMS {
            return Err(anyhow!("Stringdex has an invalid row count: {row_count}"));
        }

        let paths = self
            .fetch_stringdex_column(
                assets,
                "path",
                metadata
                    .get("path")
                    .ok_or_else(|| anyhow!("Stringdex path metadata is unavailable"))?,
                Some(row_count),
            )
            .await?;
        let entries = self
            .fetch_stringdex_column(
                assets,
                "entry",
                metadata
                    .get("entry")
                    .ok_or_else(|| anyhow!("Stringdex entry metadata is unavailable"))?,
                Some(row_count),
            )
            .await?;
        let descriptions = self
            .fetch_stringdex_column(
                assets,
                "desc",
                metadata
                    .get("desc")
                    .ok_or_else(|| anyhow!("Stringdex description metadata is unavailable"))?,
                Some(row_count),
            )
            .await?;

        Self::normalize_stringdex_columns(
            crate_name,
            version,
            &names,
            &paths,
            &entries,
            &descriptions,
        )
    }

    async fn fetch_stringdex_column(
        &self,
        assets: &RustdocAssets,
        column_name: &str,
        metadata: &StringdexColumnMeta,
        expected_rows: Option<usize>,
    ) -> Result<StringdexColumn> {
        let resource_root = assets
            .search_root
            .join("./")
            .context("Invalid Stringdex resource root")?;
        let mut rows = Vec::new();
        let mut row_id = 0usize;

        for (bucket, (count, hash)) in metadata.counts.iter().zip(&metadata.hashes).enumerate() {
            let hash = hex::encode(hash);
            let shard_url = resource_root
                .join(&format!("{column_name}/{hash}.js"))
                .with_context(|| {
                    format!("Invalid Stringdex {column_name} shard URL for bucket {bucket}")
                })?;
            self.ensure_docs_rs_url(&shard_url)?;
            let payload = self.fetch_text(shard_url.as_str()).await.with_context(|| {
                format!("Failed to fetch Stringdex {column_name} bucket {bucket} from {shard_url}")
            })?;
            let values = Self::decode_stringdex_shard(&payload).with_context(|| {
                format!("Failed to decode Stringdex {column_name} bucket {bucket}")
            })?;
            if values.len() != *count {
                return Err(anyhow!(
                    "Stringdex {column_name} bucket {bucket} declared {count} values but decoded {}",
                    values.len()
                ));
            }

            for value in values {
                while metadata.empty_rows.contains(&row_id) {
                    rows.push(None);
                    row_id = row_id
                        .checked_add(1)
                        .ok_or_else(|| anyhow!("Stringdex row index overflow"))?;
                }
                rows.push(Some(value));
                row_id = row_id
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("Stringdex row index overflow"))?;
                if row_id > MAX_RUSTDOC_ITEMS {
                    return Err(anyhow!(
                        "Stringdex {column_name} exceeds {MAX_RUSTDOC_ITEMS} rows"
                    ));
                }
            }
        }

        if let Some(expected_rows) = expected_rows {
            if row_id > expected_rows
                || metadata
                    .empty_rows
                    .iter()
                    .any(|empty_row| *empty_row >= expected_rows)
            {
                return Err(anyhow!(
                    "Stringdex {column_name} row layout exceeds the {expected_rows}-row name column"
                ));
            }
            rows.resize(expected_rows, None);
        }
        Ok(rows)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "normalization validates and converts one synchronized column set"
    )]
    fn normalize_stringdex_columns(
        crate_name: &str,
        version: &str,
        names: &StringdexColumn,
        paths: &StringdexColumn,
        entries: &StringdexColumn,
        descriptions: &StringdexColumn,
    ) -> Result<SearchIndexData> {
        if paths.len() != names.len()
            || entries.len() != names.len()
            || descriptions.len() != names.len()
        {
            return Err(anyhow!("Stringdex columns have inconsistent row counts"));
        }

        let string_at = |column: &StringdexColumn, id: usize| -> Result<Option<String>> {
            column
                .get(id)
                .ok_or_else(|| anyhow!("Stringdex row reference {id} is out of bounds"))?
                .as_ref()
                .map(|bytes| {
                    String::from_utf8(bytes.clone())
                        .with_context(|| format!("Stringdex row {id} is not valid UTF-8"))
                })
                .transpose()
        };
        let name_at = |id: usize| -> Result<String> {
            string_at(names, id)?
                .filter(|name| !name.is_empty())
                .ok_or_else(|| anyhow!("Stringdex name row {id} is empty"))
        };
        let qualified_path_at = |id: usize| -> Result<String> {
            let item_name = name_at(id)?;
            let path_text =
                string_at(paths, id)?.ok_or_else(|| anyhow!("Stringdex path row {id} is empty"))?;
            let path: Vec<serde_json::Value> = serde_json::from_str(&path_text)
                .with_context(|| format!("Invalid Stringdex path row {id}"))?;
            let prefix = path
                .get(1)
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow!("Stringdex path row {id} has no module prefix"))?;
            if prefix.is_empty() || prefix == item_name {
                Ok(item_name)
            } else {
                Ok(format!("{prefix}::{item_name}"))
            }
        };

        let mut items = Vec::new();
        let mut item_paths = HashSet::new();
        for (id, entry_bytes) in entries.iter().enumerate() {
            let Some(entry_bytes) = entry_bytes else {
                continue;
            };
            let entry_text = std::str::from_utf8(entry_bytes)
                .with_context(|| format!("Stringdex entry row {id} is not valid UTF-8"))?;
            if entry_text.is_empty() {
                continue;
            }
            let entry: Vec<serde_json::Value> = serde_json::from_str(entry_text)
                .with_context(|| format!("Invalid Stringdex entry row {id}"))?;
            if entry.len() < 7 {
                return Err(anyhow!("Stringdex entry row {id} is truncated"));
            }
            let reference = |position: usize| -> Result<Option<usize>> {
                let raw = entry
                    .get(position)
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        anyhow!("Stringdex entry row {id} reference {position} is not an integer")
                    })?;
                if raw == 0 {
                    Ok(None)
                } else {
                    usize::try_from(raw.saturating_sub(1))
                        .map(Some)
                        .context("Stringdex row reference exceeds usize")
                }
            };
            let crate_id = usize::try_from(
                entry
                    .first()
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| anyhow!("Stringdex entry row {id} has no crate reference"))?,
            )
            .context("Stringdex crate reference exceeds usize")?;
            if name_at(crate_id)? != crate_name.replace('-', "_") {
                continue;
            }

            let kind_id = usize::try_from(
                entry
                    .get(1)
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| anyhow!("Stringdex entry row {id} has no item kind"))?,
            )
            .context("Stringdex item kind exceeds usize")?;
            let name = name_at(id)?;
            let module_path = if let Some(module_id) = reference(2)? {
                qualified_path_at(module_id)?
            } else {
                crate_name.replace('-', "_")
            };
            let parent_index = reference(4)?;
            let owner_path = if let Some(parent_id) = parent_index {
                qualified_path_at(parent_id)?
            } else {
                module_path
            };
            let path = if owner_path == name {
                name.clone()
            } else {
                format!("{owner_path}::{name}")
            };
            if !item_paths.insert(path.clone()) {
                continue;
            }
            let description = string_at(descriptions, id)?.unwrap_or_default();
            items.push(SearchIndexItem {
                name,
                kind: Self::modern_kind_id_to_string(kind_id),
                path,
                description,
                parent_index,
            });
        }

        if items.is_empty() {
            return Err(anyhow!(
                "Stringdex contains no entries for crate {crate_name}"
            ));
        }
        let mut paths = item_paths.into_iter().collect::<Vec<_>>();
        paths.sort();
        Ok(SearchIndexData {
            crate_name: crate_name.to_string(),
            version: version.to_string(),
            items,
            paths,
        })
    }

    fn modern_kind_id_to_string(kind_id: usize) -> String {
        match kind_id {
            0 => "keyword",
            1 => "primitive",
            2 => "module",
            3 => "extern_crate",
            4 => "import",
            5 => "struct",
            6 => "enum",
            7 => "function",
            8 => "type_def",
            9 => "static",
            10 => "trait",
            11 => "impl",
            12 => "tymethod",
            13 => "method",
            14 => "structfield",
            15 => "variant",
            16 => "macro",
            17 => "assoc_type",
            18 => "constant",
            19 => "assoc_const",
            20 => "union",
            21 => "foreign_type",
            22 => "existential",
            23 => "attr",
            24 => "derive",
            25 => "trait_alias",
            26 => "generic",
            27 => "attribute",
            28 => "decl_macro_attribute",
            29 => "decl_macro_derive",
            _ => return format!("unknown_{kind_id}"),
        }
        .to_string()
    }

    fn decode_stringdex_counts(encoded: &str) -> Result<Vec<usize>> {
        let chars = encoded.chars().collect::<Vec<_>>();
        let mut counts = Vec::new();
        let mut offset = 0usize;
        while offset < chars.len() {
            let mut value = 0usize;
            loop {
                let character = *chars
                    .get(offset)
                    .ok_or_else(|| anyhow!("unterminated Stringdex count"))?;
                let code = u32::from(character);
                let nibble =
                    usize::try_from(code & 0x0f).context("Stringdex count nibble exceeds usize")?;
                value = value
                    .checked_mul(16)
                    .and_then(|value| value.checked_add(nibble))
                    .ok_or_else(|| anyhow!("Stringdex count overflow"))?;
                offset = offset
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("Stringdex count offset overflow"))?;
                if code >= 96 {
                    break;
                }
            }
            counts.push(value);
        }
        Ok(counts)
    }

    fn decode_stringdex_shard(payload: &str) -> Result<Vec<Vec<u8>>> {
        if payload.len() > MAX_RUSTDOC_RESOURCE_BYTES {
            return Err(anyhow!(
                "Stringdex shard exceeds {MAX_RUSTDOC_RESOURCE_BYTES} bytes"
            ));
        }
        let payload = payload.trim();
        let (callback, argument) = payload
            .strip_suffix(';')
            .unwrap_or(payload)
            .strip_suffix(')')
            .and_then(|value| value.split_once('('))
            .ok_or_else(|| anyhow!("Unsupported Stringdex data callback"))?;
        if callback != "rd_" && callback != "rb_" {
            return Err(anyhow!("Unsupported Stringdex data callback {callback}"));
        }
        let decoded_argument = Self::decode_javascript_string(argument)?;
        let bytes = if callback == "rb_" {
            let base64 = String::from_utf8(decoded_argument)
                .context("Stringdex rb_ callback is not UTF-8")?;
            Self::decode_base64(&base64)?
        } else {
            decoded_argument
        };

        let mut values = Vec::new();
        let mut back_references: Vec<Vec<u8>> = Vec::new();
        let mut offset = 0usize;
        while offset < bytes.len() {
            let character = *bytes
                .get(offset)
                .ok_or_else(|| anyhow!("Stringdex shard offset is out of bounds"))?;
            if (48..=63).contains(&character) {
                let reference = usize::from(character.saturating_sub(48));
                values.push(
                    back_references
                        .get(reference)
                        .ok_or_else(|| {
                            anyhow!("Stringdex shard contains an invalid back-reference")
                        })?
                        .clone(),
                );
                offset = offset
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("Stringdex shard offset overflow"))?;
                continue;
            }

            let mut length = 0usize;
            loop {
                let character = *bytes
                    .get(offset)
                    .ok_or_else(|| anyhow!("Stringdex shard has an unterminated item length"))?;
                length = length
                    .checked_mul(16)
                    .and_then(|value| value.checked_add(usize::from(character & 0x0f)))
                    .ok_or_else(|| anyhow!("Stringdex shard item length overflow"))?;
                offset = offset
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("Stringdex shard offset overflow"))?;
                if character >= 96 {
                    break;
                }
            }
            let end = offset
                .checked_add(length)
                .ok_or_else(|| anyhow!("Stringdex shard item boundary overflow"))?;
            let item = bytes
                .get(offset..end)
                .ok_or_else(|| anyhow!("Stringdex shard item exceeds the payload"))?
                .to_vec();
            offset = end;
            values.push(item.clone());
            back_references.insert(0, item);
            back_references.truncate(16);
            if values.len() > MAX_RUSTDOC_ITEMS {
                return Err(anyhow!(
                    "Stringdex shard exceeds {MAX_RUSTDOC_ITEMS} values"
                ));
            }
        }
        Ok(values)
    }

    fn decode_javascript_string(literal: &str) -> Result<Vec<u8>> {
        let mut chars = literal.chars();
        let quote = chars
            .next()
            .filter(|quote| *quote == '\'' || *quote == '"')
            .ok_or_else(|| anyhow!("Stringdex callback argument is not a string literal"))?;
        let mut output = Vec::new();
        let mut escaped = false;
        while let Some(character) = chars.next() {
            if !escaped {
                if character == quote {
                    if chars.as_str().trim().is_empty() {
                        return Ok(output);
                    }
                    return Err(anyhow!("Stringdex string literal has trailing data"));
                }
                if character == '\\' {
                    escaped = true;
                    continue;
                }
                let code = u32::from(character);
                output.push(
                    u8::try_from(code)
                        .context("Stringdex string literal contains a non-byte character")?,
                );
                continue;
            }

            escaped = false;
            match character {
                '\'' => output.push(b'\''),
                '"' => output.push(b'"'),
                '\\' => output.push(b'\\'),
                'b' => output.push(8),
                'f' => output.push(12),
                'n' => output.push(b'\n'),
                'r' => output.push(b'\r'),
                't' => output.push(b'\t'),
                'v' => output.push(11),
                '0' => output.push(0),
                '\n' => {}
                '\r' => {
                    if chars.as_str().starts_with('\n') {
                        chars.next();
                    }
                }
                'x' => output.push(
                    u8::try_from(Self::decode_hex_escape(&mut chars, 2)?)
                        .context("Stringdex hexadecimal escape does not represent a byte")?,
                ),
                'u' => {
                    let code = Self::decode_hex_escape(&mut chars, 4)?;
                    output.push(
                        u8::try_from(code)
                            .context("Stringdex Unicode escape does not represent a byte")?,
                    );
                }
                other => {
                    // ECMAScript permits non-escape characters such as \' in
                    // quoted strings. Their value is the escaped character.
                    let code = u32::from(other);
                    output.push(
                        u8::try_from(code).context("Stringdex escape does not represent a byte")?,
                    );
                }
            }
        }
        Err(anyhow!("Unterminated Stringdex string literal"))
    }

    fn decode_hex_escape(chars: &mut std::str::Chars<'_>, digits: usize) -> Result<u32> {
        let mut value = 0u32;
        for _ in 0..digits {
            let digit = chars
                .next()
                .and_then(|character| character.to_digit(16))
                .ok_or_else(|| anyhow!("Invalid Stringdex hexadecimal escape"))?;
            value = (value << 4) | digit;
        }
        Ok(value)
    }

    fn decode_base64(encoded: &str) -> Result<Vec<u8>> {
        let mut output = Vec::with_capacity(encoded.len().saturating_mul(3) / 4);
        let mut block = [0u8; 4];
        let mut block_len = 0usize;
        let mut saw_padding = false;

        for character in encoded.bytes() {
            if character.is_ascii_whitespace() {
                continue;
            }
            if saw_padding {
                return Err(anyhow!("Base64 data follows padding"));
            }
            let slot = block
                .get_mut(block_len)
                .ok_or_else(|| anyhow!("Base64 block exceeds four bytes"))?;
            *slot = character;
            block_len = block_len
                .checked_add(1)
                .ok_or_else(|| anyhow!("Base64 block length overflow"))?;
            if block_len != 4 {
                continue;
            }

            let padding = block.iter().rev().take_while(|byte| **byte == b'=').count();
            let payload_len = 4usize
                .checked_sub(padding)
                .ok_or_else(|| anyhow!("Invalid base64 padding"))?;
            let payload = block
                .get(..payload_len)
                .ok_or_else(|| anyhow!("Invalid base64 block length"))?;
            if padding > 2 || payload.contains(&b'=') {
                return Err(anyhow!("Invalid base64 padding"));
            }
            let mut value = 0u32;
            for byte in payload {
                value = (value << 6) | u32::from(Self::base64_value(*byte)?);
            }
            value = value
                .checked_shl(u32::try_from(6usize.saturating_mul(padding)).unwrap_or(u32::MAX))
                .ok_or_else(|| anyhow!("Invalid base64 shift"))?;
            output.push(u8::try_from((value >> 16) & 0xff).context("Invalid base64 byte")?);
            if padding < 2 {
                output.push(u8::try_from((value >> 8) & 0xff).context("Invalid base64 byte")?);
            }
            if padding == 0 {
                output.push(u8::try_from(value & 0xff).context("Invalid base64 byte")?);
            }
            saw_padding = padding != 0;
            block_len = 0;
        }
        if block_len != 0 {
            return Err(anyhow!("Base64 input length is not a multiple of four"));
        }
        Ok(output)
    }

    fn base64_value(byte: u8) -> Result<u8> {
        match byte {
            b'A'..=b'Z' => byte
                .checked_sub(b'A')
                .ok_or_else(|| anyhow!("Invalid uppercase base64 byte")),
            b'a'..=b'z' => byte
                .checked_sub(b'a')
                .and_then(|value| value.checked_add(26))
                .ok_or_else(|| anyhow!("Invalid lowercase base64 byte")),
            b'0'..=b'9' => byte
                .checked_sub(b'0')
                .and_then(|value| value.checked_add(52))
                .ok_or_else(|| anyhow!("Invalid numeric base64 byte")),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(anyhow!("Invalid base64 character")),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the decoder handles the documented roaring container variants in one parser"
    )]
    fn decode_roaring_rows(bytes: &[u8]) -> Result<HashSet<usize>> {
        let mut rows = HashSet::new();
        let Some(&header) = bytes.first() else {
            return Ok(rows);
        };
        if header == 0 {
            return Ok(rows);
        }
        if header > 0xf0 {
            let count = usize::from(header & 0x0f);
            if count == 0 {
                return Err(anyhow!("Invalid compact roaring row count"));
            }
            let mut offset = 1usize;
            let first = Self::read_u32_entry(bytes, &mut offset)?;
            Self::insert_roaring_row(&mut rows, first)?;
            let mut entry = first;
            for _ in 1..count {
                entry = entry
                    .checked_add(usize::from(Self::read_u16(bytes, &mut offset)?))
                    .ok_or_else(|| anyhow!("Compact roaring row overflow"))?;
                Self::insert_roaring_row(&mut rows, entry)?;
            }
            return Ok(rows);
        }
        if header > 0xe0 {
            let run_count = usize::from(header & 0x0f).saturating_add(1);
            let records_end = 1usize
                .checked_add(run_count.saturating_mul(4))
                .ok_or_else(|| anyhow!("Compact roaring run boundary overflow"))?;
            let run_lengths_end = records_end
                .checked_add(run_count.div_ceil(2))
                .ok_or_else(|| anyhow!("Compact roaring run-length boundary overflow"))?;
            let run_lengths = bytes
                .get(records_end..run_lengths_end)
                .ok_or_else(|| anyhow!("Compact roaring run lengths are truncated"))?;
            let mut offset = 1usize;
            for run in 0..run_count {
                let value = usize::from(Self::read_u16(bytes, &mut offset)?);
                let key = usize::from(Self::read_u16(bytes, &mut offset)?);
                let packed = *run_lengths
                    .get(run / 2)
                    .ok_or_else(|| anyhow!("Compact roaring run length is truncated"))?;
                let nibble = if run % 2 == 0 {
                    packed >> 4
                } else {
                    packed & 0x0f
                };
                Self::insert_roaring_run(
                    &mut rows,
                    key,
                    value,
                    usize::from(nibble).saturating_add(1),
                )?;
            }
            return Ok(rows);
        }
        if header > 0xd0 {
            let count = usize::from(header & 0x0f);
            if count == 0 {
                return Err(anyhow!("Invalid compact roaring delta row count"));
            }
            let mut offset = 1usize;
            let first = Self::read_u32_entry(bytes, &mut offset)?;
            Self::insert_roaring_row(&mut rows, first)?;
            let mut entry = first;
            for _ in 1..count {
                entry = entry
                    .checked_add(usize::from(
                        *bytes
                            .get(offset)
                            .ok_or_else(|| anyhow!("Compact roaring delta is truncated"))?,
                    ))
                    .ok_or_else(|| anyhow!("Compact roaring delta overflow"))?;
                offset = offset
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("Compact roaring delta offset overflow"))?;
                Self::insert_roaring_row(&mut rows, entry)?;
            }
            return Ok(rows);
        }
        if header > 0x80 {
            let length = usize::from(header & 0x3f);
            if length == 0 {
                return Err(anyhow!("Invalid compact roaring run length"));
            }
            let mut offset = 1usize;
            let value = usize::from(Self::read_u16(bytes, &mut offset)?);
            let key = usize::from(Self::read_u16(bytes, &mut offset)?);
            Self::insert_roaring_run(&mut rows, key, value, length)?;
            return Ok(rows);
        }
        if header < 0x3a {
            let count = usize::from(header);
            let mut offset = 1usize;
            for _ in 0..count {
                let row = Self::read_u32_entry(bytes, &mut offset)?;
                Self::insert_roaring_row(&mut rows, row)?;
            }
            return Ok(rows);
        }
        if header != 0x3a && header != 0x3b {
            return Err(anyhow!("Unsupported roaring bitmap header {header:#x}"));
        }

        let has_runs = header == 0x3b;
        let mut offset = if has_runs { 2 } else { 4 };
        let container_count = if has_runs {
            usize::from(Self::read_u16(bytes, &mut offset)?).saturating_add(1)
        } else {
            usize::try_from(Self::read_u32(bytes, &mut offset)?)
                .context("Roaring container count exceeds usize")?
        };
        if container_count > 65_536 {
            return Err(anyhow!("Roaring bitmap has too many containers"));
        }
        let run_bitmap = if has_runs {
            let length = container_count.div_ceil(8);
            let end = offset
                .checked_add(length)
                .ok_or_else(|| anyhow!("Roaring run bitmap boundary overflow"))?;
            let bitmap = bytes
                .get(offset..end)
                .ok_or_else(|| anyhow!("Roaring run bitmap is truncated"))?;
            offset = end;
            bitmap
        } else {
            &[]
        };
        let key_cardinality_length = container_count
            .checked_mul(4)
            .ok_or_else(|| anyhow!("Roaring key table length overflow"))?;
        let key_cardinalities = bytes
            .get(
                offset
                    ..offset
                        .checked_add(key_cardinality_length)
                        .ok_or_else(|| anyhow!("Roaring key table boundary overflow"))?,
            )
            .ok_or_else(|| anyhow!("Roaring key table is truncated"))?;
        offset = offset
            .checked_add(key_cardinality_length)
            .ok_or_else(|| anyhow!("Roaring key table offset overflow"))?;

        let has_offsets = !has_runs || container_count >= 4;
        let offsets = if has_offsets {
            let mut parsed = Vec::with_capacity(container_count);
            for _ in 0..container_count {
                parsed.push(
                    usize::try_from(Self::read_u32(bytes, &mut offset)?)
                        .context("Roaring offset exceeds usize")?,
                );
            }
            Some(parsed)
        } else {
            None
        };

        for container in 0..container_count {
            if offsets
                .as_ref()
                .is_some_and(|offsets| offsets.get(container).is_none_or(|value| *value != offset))
            {
                return Err(anyhow!(
                    "Roaring container {container} has an invalid offset"
                ));
            }
            let base = container
                .checked_mul(4)
                .ok_or_else(|| anyhow!("Roaring key table index overflow"))?;
            let record: [u8; 4] = key_cardinalities
                .get(base..base.saturating_add(4))
                .ok_or_else(|| anyhow!("Roaring key table record is truncated"))?
                .try_into()
                .context("Roaring key table record has invalid length")?;
            let key = usize::from(u16::from_le_bytes([record[0], record[1]]));
            let cardinality =
                usize::from(u16::from_le_bytes([record[2], record[3]])).saturating_add(1);
            let container_start = key
                .checked_shl(16)
                .ok_or_else(|| anyhow!("Roaring container key overflow"))?;
            if container_start >= MAX_RUSTDOC_ITEMS {
                return Err(anyhow!(
                    "Roaring bitmap row exceeds the {MAX_RUSTDOC_ITEMS}-item bound"
                ));
            }
            let is_run = has_runs
                && run_bitmap
                    .get(container / 8)
                    .is_some_and(|byte| byte & (1 << (container % 8)) != 0);
            if is_run {
                let run_count = usize::from(Self::read_u16(bytes, &mut offset)?);
                for _ in 0..run_count {
                    let start = usize::from(Self::read_u16(bytes, &mut offset)?);
                    let length = usize::from(Self::read_u16(bytes, &mut offset)?).saturating_add(1);
                    Self::insert_roaring_run(&mut rows, key, start, length)?;
                }
            } else if cardinality >= 4096 {
                let end = offset
                    .checked_add(8192)
                    .ok_or_else(|| anyhow!("Roaring bitset boundary overflow"))?;
                let bitset = bytes
                    .get(offset..end)
                    .ok_or_else(|| anyhow!("Roaring bitset container is truncated"))?;
                offset = end;
                for value in 0..65_536usize {
                    if bitset
                        .get(value / 8)
                        .is_some_and(|byte| byte & (1 << (value % 8)) != 0)
                    {
                        Self::insert_roaring_row(&mut rows, container_start | value)?;
                    }
                }
            } else {
                for _ in 0..cardinality {
                    let value = usize::from(Self::read_u16(bytes, &mut offset)?);
                    Self::insert_roaring_row(&mut rows, container_start | value)?;
                }
            }
        }
        Ok(rows)
    }

    fn read_u16(bytes: &[u8], offset: &mut usize) -> Result<u16> {
        let end = offset
            .checked_add(2)
            .ok_or_else(|| anyhow!("Roaring bitmap offset overflow"))?;
        let value = bytes
            .get(*offset..end)
            .ok_or_else(|| anyhow!("Roaring bitmap is truncated"))?;
        *offset = end;
        let value: [u8; 2] = value
            .try_into()
            .context("Roaring u16 entry has invalid length")?;
        Ok(u16::from_le_bytes(value))
    }

    fn read_u32(bytes: &[u8], offset: &mut usize) -> Result<u32> {
        let end = offset
            .checked_add(4)
            .ok_or_else(|| anyhow!("Roaring bitmap offset overflow"))?;
        let value = bytes
            .get(*offset..end)
            .ok_or_else(|| anyhow!("Roaring bitmap is truncated"))?;
        *offset = end;
        let value: [u8; 4] = value
            .try_into()
            .context("Roaring u32 entry has invalid length")?;
        Ok(u32::from_le_bytes(value))
    }

    fn read_u32_entry(bytes: &[u8], offset: &mut usize) -> Result<usize> {
        let value = usize::from(Self::read_u16(bytes, offset)?);
        let key = usize::from(Self::read_u16(bytes, offset)?);
        Ok(key
            .checked_shl(16)
            .ok_or_else(|| anyhow!("Roaring entry key overflow"))?
            | value)
    }

    fn insert_roaring_run(
        rows: &mut HashSet<usize>,
        key: usize,
        start: usize,
        length: usize,
    ) -> Result<()> {
        let end = start
            .checked_add(length)
            .filter(|end| *end <= 65_536)
            .ok_or_else(|| anyhow!("Roaring run exceeds its container"))?;
        let container_start = key
            .checked_shl(16)
            .ok_or_else(|| anyhow!("Roaring container key overflow"))?;
        for value in start..end {
            Self::insert_roaring_row(rows, container_start | value)?;
        }
        Ok(())
    }

    fn insert_roaring_row(rows: &mut HashSet<usize>, row: usize) -> Result<()> {
        if row >= MAX_RUSTDOC_ITEMS {
            return Err(anyhow!(
                "Roaring bitmap row exceeds the {MAX_RUSTDOC_ITEMS}-item bound"
            ));
        }
        rows.insert(row);
        Ok(())
    }

    fn parse_all_items(html: &str, crate_name: &str, version: &str) -> Result<SearchIndexData> {
        let document = Html::parse_document(html);
        let selector = Selector::parse("ul.all-items li a")
            .map_err(|error| anyhow!("Invalid rustdoc all-items selector: {error}"))?;
        let mut items = Vec::new();
        let mut paths = HashSet::new();

        for link in document.select(&selector) {
            if items.len() >= MAX_RUSTDOC_ITEMS {
                return Err(anyhow!(
                    "Rustdoc item catalogue exceeds {MAX_RUSTDOC_ITEMS} entries"
                ));
            }
            let Some(href) = link.value().attr("href") else {
                continue;
            };
            if href.starts_with('/')
                || href.contains("://")
                || href.split('/').any(|segment| segment == "..")
            {
                continue;
            }
            let relative_path = link.text().collect::<String>().trim().to_string();
            if relative_path.is_empty() {
                continue;
            }
            let name = relative_path
                .rsplit("::")
                .next()
                .unwrap_or(&relative_path)
                .to_string();
            let kind = Self::kind_from_rustdoc_href(href);
            let path = if relative_path == crate_name
                || relative_path.starts_with(&format!("{crate_name}::"))
            {
                relative_path
            } else {
                format!("{crate_name}::{relative_path}")
            };
            if !paths.insert(path.clone()) {
                continue;
            }
            items.push(SearchIndexItem {
                name,
                kind,
                path,
                description: String::new(),
                parent_index: None,
            });
        }

        if items.is_empty() {
            return Err(anyhow!("Rustdoc all-items catalogue contains no items"));
        }
        let mut paths = paths.into_iter().collect::<Vec<_>>();
        paths.sort();
        Ok(SearchIndexData {
            crate_name: crate_name.to_string(),
            version: version.to_string(),
            items,
            paths,
        })
    }

    fn kind_from_rustdoc_href(href: &str) -> String {
        let filename = href
            .split('#')
            .next()
            .unwrap_or(href)
            .rsplit('/')
            .next()
            .unwrap_or(href);
        if filename == "index.html" {
            return "module".to_string();
        }
        filename
            .split_once('.')
            .map_or("unknown", |(kind, _)| match kind {
                "fn" => "function",
                "mod" => "module",
                "type" => "type_def",
                "constant" => "constant",
                other => other,
            })
            .to_string()
    }

    /// Check if documentation exists for a crate version
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn check_docs_available(&self, crate_name: &str, version: &str) -> Result<bool> {
        let url = format!(
            "{}/{}/{}/{}/",
            self.base_url,
            crate_name,
            version,
            crate_name.replace('-', "_")
        );

        Ok(self
            .client
            .head(&url)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success()))
    }

    /// Try to find the correct URL by checking multiple patterns
    async fn discover_item_url(
        &self,
        crate_name: &str,
        version: &str,
        item_path: &str,
    ) -> Result<String> {
        let crate_root_url = self.crate_root_url(crate_name, version)?;
        let all_items_url = crate_root_url
            .join("all.html")
            .context("Invalid rustdoc all-items URL")?;
        let all_items_html = self.fetch_html(all_items_url.as_str()).await.ok();
        debug!(
            all_items_available = all_items_html.is_some(),
            "Fetched rustdoc all-items catalogue"
        );
        if let Some(all_items_html) = all_items_html.as_deref() {
            if let Some(item_href) = Self::find_item_href(all_items_html, crate_name, item_path) {
                let item_url = crate_root_url
                    .join(&item_href)
                    .context("Invalid item URL in rustdoc all-items catalogue")?;
                self.ensure_docs_rs_url(&item_url)?;
                return Ok(item_url.to_string());
            }
        }

        let path_parts: Vec<&str> = item_path.split("::").collect();

        if path_parts.is_empty() {
            return Err(anyhow!("Empty item path"));
        }

        // Skip the crate name if it's the first component
        let start_index = usize::from(path_parts.first() == Some(&crate_name));
        let relevant_parts = path_parts.get(start_index..).unwrap_or_default();

        if relevant_parts.is_empty() {
            return Err(anyhow!("No item name found in path"));
        }

        let (item_name, modules) = relevant_parts
            .split_last()
            .ok_or_else(|| anyhow!("No item name found in path"))?;

        if let Some(url) = self
            .discover_associated_item_url(
                &crate_root_url,
                all_items_html.as_deref(),
                crate_name,
                item_path,
                item_name,
                modules,
            )
            .await?
        {
            return Ok(url);
        }

        self.discover_standalone_item_url(
            crate_name,
            version,
            item_path,
            item_name,
            &modules.join("/"),
        )
        .await
    }

    async fn discover_standalone_item_url(
        &self,
        crate_name: &str,
        version: &str,
        item_path: &str,
        item_name: &str,
        module_path: &str,
    ) -> Result<String> {
        let crate_name_underscore = crate_name.replace('-', "_");
        let type_prefixes = [
            "struct", "fn", "trait", "enum", "type", "macro", "constant", "static", "mod", "union",
        ];

        for prefix in &type_prefixes {
            let file_name = format!("{prefix}.{item_name}.html");

            let url = if module_path.is_empty() {
                format!(
                    "{}/{}/{}/{}/{}",
                    self.base_url, crate_name, version, crate_name_underscore, file_name
                )
            } else {
                format!(
                    "{}/{}/{}/{}/{}/{}",
                    self.base_url,
                    crate_name,
                    version,
                    crate_name_underscore,
                    module_path,
                    file_name
                )
            };
            match tokio::time::timeout(Duration::from_secs(5), self.client.head(&url).send()).await
            {
                Ok(Ok(response)) if response.status().is_success() => {
                    debug!("Found valid URL: {}", url);
                    return Ok(url);
                }
                Ok(Ok(_)) => debug!("Non-success status for URL: {}", url),
                Ok(Err(e)) => {
                    debug!("Network error for {}: {}", url, e);
                }
                Err(_) => debug!("Timeout for URL: {}", url),
            }
        }
        let url = if module_path.is_empty() {
            format!(
                "{}/{}/{}/{}/{}.html",
                self.base_url, crate_name, version, crate_name_underscore, item_name
            )
        } else {
            format!(
                "{}/{}/{}/{}/{}/{}.html",
                self.base_url, crate_name, version, crate_name_underscore, module_path, item_name
            )
        };

        match tokio::time::timeout(Duration::from_secs(5), self.client.head(&url).send()).await {
            Ok(Ok(response)) if response.status().is_success() => Ok(url),
            Ok(Ok(response)) => Err(anyhow!(
                "Non-success status {} for fallback URL: {}",
                response.status(),
                url
            )),
            Ok(Err(e)) => Err(anyhow!("Network error for fallback URL {url}: {e}")),
            Err(_) => Err(anyhow!(
                "Timeout checking fallback URL for item: {item_path}"
            )),
        }
    }

    async fn discover_associated_item_url(
        &self,
        crate_root_url: &Url,
        all_items_html: Option<&str>,
        crate_name: &str,
        item_path: &str,
        item_name: &str,
        parent_parts: &[&str],
    ) -> Result<Option<String>> {
        let Some(all_items_html) = all_items_html.filter(|_| !parent_parts.is_empty()) else {
            return Ok(None);
        };
        let parent_path = parent_parts.join("::");
        debug!(%parent_path, "Looking up possible associated-item parent");
        let Some(parent_href) = Self::find_item_href(all_items_html, crate_name, &parent_path)
        else {
            return Ok(None);
        };
        debug!(%parent_href, "Found possible associated-item parent");

        let mut parent_url = crate_root_url
            .join(&parent_href)
            .context("Invalid parent URL in rustdoc all-items catalogue")?;
        self.ensure_docs_rs_url(&parent_url)?;
        let parent_html = self
            .fetch_html(parent_url.as_str())
            .await
            .with_context(|| {
                format!("Failed to inspect parent documentation page for {item_path}")
            })?;
        let parent_document = Html::parse_document(&parent_html);
        let Some(anchor) = Self::find_associated_item_anchor(&parent_document, item_name) else {
            return Ok(None);
        };
        parent_url.set_fragment(Some(&anchor));
        Ok(Some(parent_url.to_string()))
    }

    /// Fetch HTML content from a URL with retries
    async fn fetch_html(&self, url: &str) -> Result<String> {
        self.fetch_text(url).await
    }

    /// Fetch text content from a URL with retries
    async fn fetch_text(&self, url: &str) -> Result<String> {
        let mut last_error = None;

        for attempt in 1_u64..=2 {
            match tokio::time::timeout(Duration::from_secs(10), self.client.get(url).send()).await {
                Ok(Ok(response)) => {
                    if response.status().is_success() {
                        if response.content_length().is_some_and(|length| {
                            length > u64::try_from(MAX_RUSTDOC_RESOURCE_BYTES).unwrap_or(u64::MAX)
                        }) {
                            return Err(anyhow!(
                                "Rustdoc response exceeds {MAX_RUSTDOC_RESOURCE_BYTES} bytes: {url}"
                            ));
                        }
                        match tokio::time::timeout(Duration::from_secs(10), response.bytes()).await
                        {
                            Ok(Ok(content)) if content.len() <= MAX_RUSTDOC_RESOURCE_BYTES => {
                                let content =
                                    String::from_utf8(content.to_vec()).with_context(|| {
                                        format!("Rustdoc response is not UTF-8: {url}")
                                    })?;
                                return Ok(content);
                            }
                            Ok(Ok(_)) => {
                                return Err(anyhow!(
                                    "Rustdoc response exceeds {MAX_RUSTDOC_RESOURCE_BYTES} bytes: {url}"
                                ));
                            }
                            Ok(Err(e)) => {
                                warn!("Failed to read response body on attempt {}: {}", attempt, e);
                                last_error = Some(anyhow!(e));
                            }
                            Err(_) => {
                                warn!("Timeout reading response body on attempt {}", attempt);
                                last_error = Some(anyhow!("Timeout reading response body"));
                            }
                        }
                    } else if response.status().as_u16() == 404 {
                        return Err(anyhow!("Documentation not found: {url}"));
                    } else {
                        last_error = Some(anyhow!("HTTP error: {}", response.status()));
                        warn!("HTTP error on attempt {}: {}", attempt, response.status());
                    }
                }
                Ok(Err(e)) => {
                    warn!("Network error on attempt {}: {}", attempt, e);
                    last_error = Some(anyhow!(e));
                }
                Err(_) => {
                    warn!("Request timeout on attempt {}", attempt);
                    last_error = Some(anyhow!("Request timeout"));
                }
            }

            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(500_u64.saturating_mul(attempt))).await;
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("Failed to fetch from {url}")))
    }

    fn find_item_href(all_items_html: &str, crate_name: &str, item_path: &str) -> Option<String> {
        let requested = item_path
            .strip_prefix(&format!("{crate_name}::"))
            .unwrap_or(item_path);
        let document = Html::parse_document(all_items_html);
        let selector = Selector::parse("ul.all-items li a").ok()?;
        document.select(&selector).find_map(|link| {
            let label = link.text().collect::<String>();
            if label.trim() != requested {
                return None;
            }
            let href = link.value().attr("href")?;
            if href.starts_with('/')
                || href.contains("://")
                || href.split('/').any(|segment| segment == "..")
            {
                return None;
            }
            Some(href.to_string())
        })
    }

    fn find_associated_item_anchor(document: &Html, item_name: &str) -> Option<String> {
        const ASSOCIATED_ITEM_PREFIXES: [&str; 6] = [
            "method",
            "tymethod",
            "associatedtype",
            "associatedconstant",
            "variant",
            "structfield",
        ];

        let selector = Selector::parse("section[id]").ok()?;
        document.select(&selector).find_map(|section| {
            let anchor = section.value().attr("id")?;
            let (prefix, anchored_name) = anchor.split_once('.')?;
            if ASSOCIATED_ITEM_PREFIXES.contains(&prefix)
                && (anchored_name == item_name
                    || anchored_name
                        .strip_prefix(item_name)
                        .is_some_and(|suffix| suffix.starts_with('-')))
            {
                Some(anchor.to_string())
            } else {
                None
            }
        })
    }

    fn associated_item_section<'a>(document: &'a Html, anchor: &str) -> Result<ElementRef<'a>> {
        let selector = Selector::parse("section[id]")
            .map_err(|error| anyhow!("Invalid associated-item selector: {error}"))?;
        document
            .select(&selector)
            .find(|section| section.value().attr("id") == Some(anchor))
            .ok_or_else(|| anyhow!("Rustdoc page has no associated-item section #{anchor}"))
    }

    /// Parse item documentation from HTML document
    #[cfg(test)]
    fn parse_item_documentation(document: &Html, item_path: &str) -> Result<ItemDoc> {
        Self::parse_item_documentation_at(document, item_path, None)
    }

    fn parse_item_documentation_at(
        document: &Html,
        item_path: &str,
        associated_anchor: Option<&str>,
    ) -> Result<ItemDoc> {
        // Define CSS selectors for different parts of the documentation
        let docblock_selector = Selector::parse("main .docblock")
            .map_err(|error| anyhow!("Invalid rustdoc docblock selector: {error}"))?;
        let signature_selector = Selector::parse(".item-decl code, .code-header")
            .map_err(|error| anyhow!("Invalid rustdoc signature selector: {error}"))?;
        let source_link_selector = Selector::parse("a.src, a.src-link")
            .map_err(|error| anyhow!("Invalid rustdoc source-link selector: {error}"))?;

        let (rendered_markdown, signature, source_location, kind, visibility, attributes, examples) =
            if let Some(anchor) = associated_anchor {
                let section = Self::associated_item_section(document, anchor)?;
                let details = section
                    .ancestors()
                    .filter_map(ElementRef::wrap)
                    .find(|ancestor| ancestor.value().name() == "details")
                    .ok_or_else(|| {
                        anyhow!("Rustdoc associated-item section #{anchor} has no details block")
                    })?;
                let rendered_markdown = details.select(&docblock_selector).next().map_or_else(
                    || "No documentation available.".to_string(),
                    |element| element.inner_html(),
                );
                let signature = section
                    .select(&signature_selector)
                    .next()
                    .map(Self::normalized_element_text);
                let source_location = section
                    .select(&source_link_selector)
                    .next()
                    .and_then(|element| element.value().attr("href"))
                    .and_then(|href| Self::parse_source_location(href).ok());
                let kind = Self::associated_item_kind(anchor).to_string();
                let visibility = if signature
                    .as_deref()
                    .is_some_and(|declaration| declaration.contains("pub"))
                {
                    "public"
                } else {
                    "private"
                }
                .to_string();
                let examples = Self::extract_examples_from(details)?;
                (
                    rendered_markdown,
                    signature,
                    source_location,
                    kind,
                    visibility,
                    Vec::new(),
                    examples,
                )
            } else {
                let rendered_markdown = document.select(&docblock_selector).next().map_or_else(
                    || "No documentation available.".to_string(),
                    |element| element.inner_html(),
                );
                let signature = document
                    .select(&signature_selector)
                    .next()
                    .map(Self::normalized_element_text);
                let source_location = document
                    .select(&source_link_selector)
                    .next()
                    .and_then(|element| element.value().attr("href"))
                    .and_then(|href| Self::parse_source_location(href).ok());
                (
                    rendered_markdown,
                    signature,
                    source_location,
                    Self::extract_item_kind(document, item_path)?,
                    Self::extract_visibility(document)?,
                    Self::extract_attributes(document)?,
                    Self::extract_examples(document)?,
                )
            };

        Ok(ItemDoc {
            path: item_path.to_string(),
            kind,
            rendered_markdown,
            source_location,
            visibility,
            attributes,
            signature,
            examples,
            see_also: Vec::new(),
        })
    }

    fn associated_item_kind(anchor: &str) -> &'static str {
        match anchor.split_once('.').map(|(prefix, _)| prefix) {
            Some("method" | "tymethod") => "method",
            Some("associatedtype") => "assoc_type",
            Some("associatedconstant") => "assoc_const",
            Some("variant") => "variant",
            Some("structfield") => "structfield",
            _ => "unknown",
        }
    }

    fn normalized_element_text(element: ElementRef<'_>) -> String {
        element
            .text()
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn extract_examples_from(container: ElementRef<'_>) -> Result<Vec<String>> {
        let example_selector = Selector::parse(".docblock pre code")
            .map_err(|error| anyhow!("Invalid rustdoc example selector: {error}"))?;
        Ok(container
            .select(&example_selector)
            .map(|example| example.text().collect::<String>())
            .filter(|example| !example.trim().is_empty())
            .collect())
    }

    /// Parse search index JavaScript content
    fn parse_search_index(
        js_content: &str,
        crate_name: &str,
        version: &str,
    ) -> Result<SearchIndexData> {
        // Hardened extraction of docs.rs search-index.js content.
        //
        // Historical formats (observed):
        //  1. var searchIndex = {"crate":{"items":[...],"paths":[...]}, ...};
        //  2. searchIndex = {"crate":{"i":[...],"p":[...]}, ...};
        //  3. self.searchIndex = {...};
        //  4. window.searchIndex = {...};
        //
        // Risks:
        //  - Naïve first/last brace slice can include trailing loader code or miss if
        //    braces appear in a banner comment.
        //  - Future minification may rename top variable but internal crate map
        //    stays JSON-like.
        //
        // Strategy:
        //  1. Attempt targeted regex captures around common assignment patterns.
        //  2. If unsuccessful, perform a brace-balanced extraction starting at the
        //     first occurrence of the crate key (crate or crate with '_' instead of '-').
        //  3. Parse as JSON; locate crate entry under either original or sanitized key.
        //
        // NOTE: ETag / backoff integration is handled at the fetch layer; this parser
        // remains stateless but surfaces granular errors to allow upstream retry/
        // classification (e.g. distinguishing "structure changed" vs "crate missing").
        use regex::Regex;
        use serde_json::Value;

        let crate_key_alt = crate_name.replace('-', "_");
        let candidate_keys = [crate_name, crate_key_alt.as_str()];

        // Helper: try parsing a JSON candidate string into Value and fetch crate map.
        let try_parse = |json_str: &str| -> Result<(Value, Value)> {
            let v: Value =
                serde_json::from_str(json_str).context("Failed to parse search index JSON")?;
            for key in candidate_keys {
                if let Some(entry) = v.get(key) {
                    return Ok((v.clone(), entry.clone()));
                }
            }
            Err(anyhow!(
                "Crate data not found in parsed search index object (keys tried: {candidate_keys:?})"
            ))
        };

        // 1. Regex-based captures (non-greedy with manual brace balance after initial '{').
        let regex_patterns = [
            r"(?s)searchIndex\s*=\s*(\{.*\});",
            r"(?s)var\s+searchIndex\s*=\s*(\{.*\});",
            r"(?s)self\.searchIndex\s*=\s*(\{.*\});",
            r"(?s)window\.searchIndex\s*=\s*(\{.*\});",
        ];

        for pat in regex_patterns {
            if let Ok(re) = Regex::new(pat) {
                if let Some(caps) = re.captures(js_content) {
                    let blob = caps.get(1).map_or("", |m| m.as_str());
                    // Perform brace balance to trim trailing over-capture.
                    if let Some(json_balanced) = Self::balanced_brace_slice(blob) {
                        if let Ok((json_data, crate_data)) = try_parse(&json_balanced) {
                            return Self::build_search_index(
                                crate_name,
                                version,
                                &crate_data,
                                &json_data,
                            );
                        }
                    }
                }
            }
        }

        // 2. Fallback: locate crate key and backtrack to opening brace, then balance.
        let mut fallback_extracted: Option<String> = None;
        for key in candidate_keys {
            if let Some(pos) = js_content.find(&format!("\"{key}\"")) {
                // Backtrack to nearest '{'
                if let Some(start) = js_content.get(..pos).and_then(|prefix| prefix.rfind('{')) {
                    if let Some(json_balanced) =
                        js_content.get(start..).and_then(Self::balanced_brace_slice)
                    {
                        fallback_extracted = Some(json_balanced);
                        break;
                    }
                }
            }
        }

        if let Some(json_blob) = fallback_extracted {
            if let Ok((json_data, crate_data)) = try_parse(&json_blob) {
                return Self::build_search_index(crate_name, version, &crate_data, &json_data);
            }
        }

        Err(anyhow!(
            "Unable to extract or parse search index for crate '{crate_name}'"
        ))
    }

    /// Extract a balanced JSON slice from a string starting at the first '{'.
    /// Returns None if braces cannot be balanced.
    fn balanced_brace_slice(input: &str) -> Option<String> {
        let bytes = input.as_bytes();
        let mut depth = 0usize;
        let mut started = false;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'{' {
                depth = depth.saturating_add(1);
                started = true;
            } else if b == b'}' {
                if depth == 0 {
                    return None;
                }
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return bytes
                        .get(..=i)
                        .map(|slice| String::from_utf8_lossy(slice).to_string());
                }
            }
        }
        if started && depth == 0 {
            Some(String::from_utf8_lossy(bytes).to_string())
        } else {
            None
        }
    }

    /// Build the strongly typed `SearchIndexData` from the extracted JSON subtree.
    fn build_search_index(
        crate_name: &str,
        version: &str,
        crate_data: &serde_json::Value,
        root_json: &serde_json::Value,
    ) -> Result<SearchIndexData> {
        let _ = root_json; // reserved for future structure / schema validation
        let items_array = crate_data
            .get("items")
            .or_else(|| crate_data.get("i"))
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("Items array not found in crate data"))?;

        let mut items = Vec::new();
        let mut paths = Vec::new();

        for item_value in items_array {
            if let Some(item_array) = item_value.as_array() {
                if item_array.len() >= 4 {
                    let kind_id = item_array
                        .first()
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|value| usize::try_from(value).ok())
                        .unwrap_or_default();
                    let kind = Self::kind_id_to_string(kind_id);
                    let name = item_array
                        .get(1)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let path = item_array
                        .get(2)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let description = item_array
                        .get(3)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let parent_index = item_array
                        .get(4)
                        .and_then(|v| v.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|value| usize::try_from(value).ok());

                    items.push(SearchIndexItem {
                        name,
                        kind,
                        path,
                        description,
                        parent_index,
                    });
                }
            }
        }

        if let Some(paths_array) = crate_data.get("paths").or_else(|| crate_data.get("p")) {
            if let Some(paths_arr) = paths_array.as_array() {
                for path_value in paths_arr {
                    if let Some(path_str) = path_value.as_str() {
                        paths.push(path_str.to_string());
                    }
                }
            }
        }

        Ok(SearchIndexData {
            crate_name: crate_name.to_string(),
            version: version.to_string(),
            items,
            paths,
        })
    }

    /// Convert kind ID to string representation
    fn kind_id_to_string(kind_id: usize) -> String {
        match kind_id {
            0 => "module".to_string(),
            1 => "extern_crate".to_string(),
            2 => "import".to_string(),
            3 => "struct".to_string(),
            4 => "enum".to_string(),
            5 => "function".to_string(),
            6 => "type_def".to_string(),
            7 => "static".to_string(),
            8 => "trait".to_string(),
            9 => "impl".to_string(),
            10 => "tymethod".to_string(),
            11 => "method".to_string(),
            12 => "structfield".to_string(),
            13 => "variant".to_string(),
            14 => "macro".to_string(),
            15 => "primitive".to_string(),
            16 => "assoc_type".to_string(),
            17 => "constant".to_string(),
            18 => "assoc_const".to_string(),
            19 => "union".to_string(),
            20 => "foreign_type".to_string(),
            21 => "keyword".to_string(),
            22 => "existential".to_string(),
            23 => "attr".to_string(),
            24 => "derive".to_string(),
            25 => "trait_alias".to_string(),
            _ => format!("unknown_{kind_id}"),
        }
    }

    /// Extract item kind from HTML document
    fn extract_item_kind(document: &Html, _item_path: &str) -> Result<String> {
        // Look for indicators in the HTML structure
        let title_selector = Selector::parse(".main-heading h1, h1.main-heading")
            .map_err(|error| anyhow!("Invalid rustdoc title selector: {error}"))?;

        if let Some(title_elem) = document.select(&title_selector).next() {
            let title_text = title_elem.text().collect::<String>();

            if title_text.contains("Struct") {
                return Ok("struct".to_string());
            } else if title_text.contains("Enum") {
                return Ok("enum".to_string());
            } else if title_text.contains("Trait") {
                return Ok("trait".to_string());
            } else if title_text.contains("Function") {
                return Ok("function".to_string());
            } else if title_text.contains("Module") {
                return Ok("module".to_string());
            } else if title_text.contains("Constant") {
                return Ok("constant".to_string());
            } else if title_text.contains("Type") {
                return Ok("type_def".to_string());
            } else if title_text.contains("Macro") {
                return Ok("macro".to_string());
            }
        }

        Ok("unknown".to_string())
    }

    /// Extract visibility information from HTML document
    fn extract_visibility(document: &Html) -> Result<String> {
        let code_header_selector = Selector::parse(".item-decl code, .code-header")
            .map_err(|error| anyhow!("Invalid rustdoc visibility selector: {error}"))?;

        if let Some(header_elem) = document.select(&code_header_selector).next() {
            let header_text = header_elem.text().collect::<String>();

            if header_text.contains("pub") {
                return Ok("public".to_string());
            }
        }

        Ok("private".to_string())
    }

    /// Extract attributes from HTML document
    fn extract_attributes(document: &Html) -> Result<Vec<String>> {
        let mut attributes = Vec::new();

        // Look for attribute annotations in the code header
        let code_header_selector = Selector::parse(".item-decl code, .code-header")
            .map_err(|error| anyhow!("Invalid rustdoc attribute selector: {error}"))?;

        if let Some(header_elem) = document.select(&code_header_selector).next() {
            let header_text = header_elem.inner_html();

            // Look for common attributes
            if header_text.contains("#[derive") {
                attributes.push("derive".to_string());
            }
            if header_text.contains("#[cfg") {
                attributes.push("cfg".to_string());
            }
            if header_text.contains("#[deprecated") {
                attributes.push("deprecated".to_string());
            }
        }

        Ok(attributes)
    }

    /// Extract code examples from documentation
    fn extract_examples(document: &Html) -> Result<Vec<String>> {
        let mut examples = Vec::new();

        let example_selector = Selector::parse(".docblock pre code")
            .map_err(|error| anyhow!("Invalid rustdoc example selector: {error}"))?;

        for example_elem in document.select(&example_selector) {
            let example_text = example_elem.text().collect::<String>();
            if !example_text.trim().is_empty() {
                examples.push(example_text);
            }
        }

        Ok(examples)
    }

    /// Parse source location from source link href
    fn parse_source_location(href: &str) -> Result<SourceLocation> {
        // Source links are typically in format: /src/crate/path/file.rs.html#L123-456

        // Extract the file path
        let file_start = href
            .find("/src/")
            .and_then(|start| start.checked_add("/src/".len()))
            .ok_or_else(|| anyhow!("Rustdoc source link has no /src/ path"))?;
        let file_end = href
            .find(".html")
            .filter(|end| *end >= file_start)
            .ok_or_else(|| anyhow!("Rustdoc source link has no .html suffix"))?;
        let file_path = href
            .get(file_start..file_end)
            .ok_or_else(|| anyhow!("Rustdoc source path has invalid byte boundaries"))?;

        // Extract line numbers from fragment
        let mut line = 1u32;
        let mut end_line = None;

        if let Some((_, fragment)) = href.split_once('#') {
            let line_part = fragment.strip_prefix('L').unwrap_or(fragment);
            if let Some((start_text, end_text)) = line_part.split_once('-') {
                // Ranges appear as either L123-456 or 123-456.
                if let Ok(start) = start_text.parse::<u32>() {
                    line = start;
                    let end = end_text.strip_prefix('L').unwrap_or(end_text);
                    if let Ok(end) = end.parse::<u32>() {
                        end_line = Some(end);
                    }
                }
            } else {
                // Single line like L123 or 123.
                if let Ok(single_line) = line_part.parse::<u32>() {
                    line = single_line;
                }
            }
        }

        Ok(SourceLocation {
            file: file_path.to_string(),
            line,
            column: 1,
            end_line,
            end_column: None,
        })
    }

    fn parse_source_snippet(
        source_html: &str,
        location: &SourceLocation,
        context_lines: u32,
        item_path: &str,
    ) -> Result<SourceSnippet> {
        let document = Html::parse_document(source_html);
        let code_selector = Selector::parse("pre.rust code")
            .map_err(|error| anyhow!("Invalid rustdoc source selector: {error}"))?;
        let code = document
            .select(&code_selector)
            .next()
            .ok_or_else(|| anyhow!("Rustdoc source page contains no source code"))?;
        let lines = Self::extract_numbered_source_lines(code)?;
        let item_end = location.end_line.unwrap_or(location.line);
        let line_start = location.line.saturating_sub(context_lines).max(1);
        let line_end = item_end.saturating_add(context_lines);
        let selected = lines
            .iter()
            .filter(|(number, _)| *number >= line_start && *number <= line_end)
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Err(anyhow!(
                "Rustdoc source range {}-{} for {} was not present in {}",
                line_start,
                line_end,
                item_path,
                location.file
            ));
        }

        let actual_start = selected.first().map_or(line_start, |(number, _)| *number);
        let actual_end = selected.last().map_or(line_end, |(number, _)| *number);
        let code = selected
            .into_iter()
            .map(|(_, source)| source.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if code.trim().is_empty() {
            return Err(anyhow!(
                "Rustdoc source range for {item_path} contains no source text"
            ));
        }

        Ok(SourceSnippet {
            code,
            file: location.file.clone(),
            line_start: actual_start,
            line_end: actual_end,
            context_lines,
            highlighted_line: Some(location.line),
            language: "rust".to_string(),
        })
    }

    fn extract_numbered_source_lines(code: ElementRef<'_>) -> Result<Vec<(u32, String)>> {
        let mut lines = Vec::new();
        let mut current: Option<(u32, String)> = None;

        for node in code.descendants() {
            if let Some(element) = ElementRef::wrap(node) {
                if element.value().name() == "a" && element.value().attr("data-nosnippet").is_some()
                {
                    if let Some(line) = current.take() {
                        lines.push(line);
                    }
                    let number = element
                        .value()
                        .attr("id")
                        .and_then(|id| id.parse::<u32>().ok())
                        .ok_or_else(|| anyhow!("Rustdoc source line has no numeric id"))?;
                    current = Some((number, String::new()));
                }
            } else if let Some(text) = node.value().as_text() {
                let is_line_number = node.parent().is_some_and(|parent| {
                    parent.value().as_element().is_some_and(|element| {
                        element.name() == "a" && element.attr("data-nosnippet").is_some()
                    })
                });
                if is_line_number {
                    continue;
                }
                if let Some((_, source)) = current.as_mut() {
                    source.push_str(text);
                }
            }
        }
        if let Some(line) = current {
            lines.push(line);
        }
        if lines.is_empty() {
            return Err(anyhow!(
                "Rustdoc source page contains no numbered source lines"
            ));
        }
        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        reason = "test assertions intentionally fail fast"
    )]

    use super::*;

    const CURRENT_CRATE_HTML: &str = include_str!("fixtures/rustdoc/current/crate.html");
    const CURRENT_ROOT_JS: &str = include_str!("fixtures/rustdoc/current/root.js");
    const CURRENT_NAME_JS: &str = include_str!("fixtures/rustdoc/current/name.js");
    const CURRENT_PATH_JS: &str = include_str!("fixtures/rustdoc/current/path.js");
    const CURRENT_ENTRY_JS: &str = include_str!("fixtures/rustdoc/current/entry.js");
    const CURRENT_DESC_JS: &str = include_str!("fixtures/rustdoc/current/desc.js");
    const CURRENT_ALL_HTML: &str = include_str!("fixtures/rustdoc/current/all.html");
    const CURRENT_ITEM_HTML: &str = include_str!("fixtures/rustdoc/current/item.html");
    const CURRENT_SOURCE_HTML: &str = include_str!("fixtures/rustdoc/current/source.html");
    const LEGACY_SEARCH_INDEX: &str = include_str!("fixtures/rustdoc/legacy/search-index.js");

    #[test]
    fn test_scraper_creation() {
        let _scraper = DocsRsScraper::new().unwrap();
        // Just verify we can create the scraper without panicking
    }

    #[test]
    fn test_kind_id_conversion() {
        assert_eq!(DocsRsScraper::kind_id_to_string(3), "struct");
        assert_eq!(DocsRsScraper::kind_id_to_string(5), "function");
        assert_eq!(DocsRsScraper::kind_id_to_string(8), "trait");
        assert_eq!(DocsRsScraper::kind_id_to_string(999), "unknown_999");
    }

    #[test]
    fn test_parse_source_location() {
        let href = "/src/serde/lib.rs.html#L123-456";
        let location = DocsRsScraper::parse_source_location(href).unwrap();

        assert_eq!(location.file, "serde/lib.rs");
        assert_eq!(location.line, 123);
        assert_eq!(location.end_line, Some(456));
    }

    #[test]
    fn discovers_current_sharded_rustdoc_assets() {
        let scraper = DocsRsScraper::new().unwrap();
        let crate_root = Url::parse("https://docs.rs/demo-crate/1.2.3/demo_crate/").unwrap();
        let assets = scraper
            .parse_rustdoc_assets(CURRENT_CRATE_HTML, &crate_root)
            .unwrap();

        assert_eq!(assets.crate_root, crate_root);
        assert_eq!(
            assets.search_root.as_str(),
            "https://docs.rs/demo-crate/1.2.3/search.index/root-20260715-test.js"
        );
        assert_eq!(
            assets.all_items.as_str(),
            "https://docs.rs/demo-crate/1.2.3/demo_crate/all.html"
        );
        let columns = DocsRsScraper::parse_stringdex_root(CURRENT_ROOT_JS).unwrap();
        assert_eq!(columns["name"].counts, vec![4]);
        assert_eq!(columns["path"].empty_rows, HashSet::from([2, 3]));
        assert_eq!(columns["desc"].empty_rows, HashSet::from([0, 1]));
    }

    #[test]
    fn rejects_malformed_current_search_root() {
        let error = DocsRsScraper::parse_stringdex_root("rr_('{\")").unwrap_err();
        assert!(error.to_string().contains("rustdoc sharded"), "{error:#}");
    }

    #[test]
    fn decodes_and_normalizes_current_stringdex_shards() {
        let names = DocsRsScraper::decode_stringdex_shard(CURRENT_NAME_JS)
            .unwrap()
            .into_iter()
            .map(Some)
            .collect::<StringdexColumn>();
        let paths = vec![
            Some(
                DocsRsScraper::decode_stringdex_shard(CURRENT_PATH_JS)
                    .unwrap()
                    .remove(0),
            ),
            Some(
                DocsRsScraper::decode_stringdex_shard(CURRENT_PATH_JS)
                    .unwrap()
                    .remove(1),
            ),
            None,
            None,
        ];
        let entries = DocsRsScraper::decode_stringdex_shard(CURRENT_ENTRY_JS)
            .unwrap()
            .into_iter()
            .map(Some)
            .collect::<StringdexColumn>();
        let descriptions = vec![
            None,
            None,
            Some(
                DocsRsScraper::decode_stringdex_shard(CURRENT_DESC_JS)
                    .unwrap()
                    .remove(0),
            ),
            Some(
                DocsRsScraper::decode_stringdex_shard(CURRENT_DESC_JS)
                    .unwrap()
                    .remove(1),
            ),
        ];

        let index = DocsRsScraper::normalize_stringdex_columns(
            "demo_crate",
            "1.2.3",
            &names,
            &paths,
            &entries,
            &descriptions,
        )
        .unwrap();

        assert_eq!(index.items.len(), 4);
        let join_set = index
            .items
            .iter()
            .find(|item| item.name == "JoinSet")
            .unwrap();
        assert_eq!(join_set.kind, "struct");
        assert_eq!(join_set.path, "demo_crate::task::JoinSet");
        assert_eq!(join_set.description, "A fixture task collection.");
        let spawn = index
            .items
            .iter()
            .find(|item| item.name == "spawn")
            .unwrap();
        assert_eq!(spawn.kind, "function");
        assert_eq!(spawn.path, "demo_crate::task::spawn");
        assert_eq!(spawn.description, "Spawns a fixture task.");
    }

    #[test]
    fn preserves_parent_types_in_associated_item_paths() {
        let names = ["demo_crate", "sync", "Alpha", "Beta", "new", "new"]
            .into_iter()
            .map(|name| Some(name.as_bytes().to_vec()))
            .collect::<StringdexColumn>();
        let paths = vec![
            Some(br#"[3,""]"#.to_vec()),
            Some(br#"[2,"demo_crate"]"#.to_vec()),
            Some(br#"[5,"demo_crate::sync"]"#.to_vec()),
            Some(br#"[5,"demo_crate::sync"]"#.to_vec()),
            None,
            None,
        ];
        let entries = [
            "[0,3,0,0,0,0,0]",
            "[0,2,1,0,0,0,0]",
            "[0,5,2,0,0,0,0]",
            "[0,5,2,0,0,0,0]",
            "[0,13,2,0,3,0,0]",
            "[0,13,2,0,4,0,0]",
        ]
        .into_iter()
        .map(|entry| Some(entry.as_bytes().to_vec()))
        .collect::<StringdexColumn>();
        let descriptions = vec![None; names.len()];

        let index = DocsRsScraper::normalize_stringdex_columns(
            "demo_crate",
            "1.2.3",
            &names,
            &paths,
            &entries,
            &descriptions,
        )
        .unwrap();

        assert!(index.items.iter().any(|item| {
            item.kind == "method"
                && item.path == "demo_crate::sync::Alpha::new"
                && item.parent_index == Some(2)
        }));
        assert!(index.items.iter().any(|item| {
            item.kind == "method"
                && item.path == "demo_crate::sync::Beta::new"
                && item.parent_index == Some(3)
        }));
    }

    #[test]
    fn rejects_out_of_bounds_associated_item_parent() {
        let names = ["demo_crate", "new"]
            .into_iter()
            .map(|name| Some(name.as_bytes().to_vec()))
            .collect::<StringdexColumn>();
        let paths = vec![Some(br#"[3,""]"#.to_vec()), None];
        let entries = ["[0,3,0,0,0,0,0]", "[0,13,1,0,99,0,0]"]
            .into_iter()
            .map(|entry| Some(entry.as_bytes().to_vec()))
            .collect::<StringdexColumn>();
        let descriptions = vec![None; names.len()];

        let error = DocsRsScraper::normalize_stringdex_columns(
            "demo_crate",
            "1.2.3",
            &names,
            &paths,
            &entries,
            &descriptions,
        )
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("row reference 98 is out of bounds"));
    }

    #[test]
    fn decodes_stringdex_javascript_escapes_and_back_references() {
        let values = DocsRsScraper::decode_stringdex_shard(r#"rd_("a\"0")"#).unwrap();
        assert_eq!(values, vec![vec![b'"'], vec![b'"']]);
    }

    #[test]
    fn rejects_stringdex_empty_rows_beyond_item_bound() {
        let error =
            DocsRsScraper::decode_roaring_rows(&[0xf1, 0x90, 0xd0, 0x03, 0x00]).unwrap_err();
        assert!(error.to_string().contains("250000-item bound"), "{error:#}");
    }

    #[test]
    fn normalizes_current_all_items_catalogue() {
        let index =
            DocsRsScraper::parse_all_items(CURRENT_ALL_HTML, "demo-crate", "1.2.3").unwrap();

        assert_eq!(index.items.len(), 4);
        assert!(index.items.iter().any(|item| {
            item.name == "JoinSet"
                && item.kind == "struct"
                && item.path == "demo-crate::task::JoinSet"
        }));
        assert!(index.items.iter().any(|item| {
            item.name == "spawn"
                && item.kind == "function"
                && item.path == "demo-crate::task::spawn"
        }));
        assert_eq!(
            DocsRsScraper::find_item_href(
                CURRENT_ALL_HTML,
                "demo-crate",
                "demo-crate::task::JoinSet"
            ),
            Some("task/struct.JoinSet.html".to_string())
        );
    }

    #[test]
    fn retains_legacy_search_index_parsing() {
        let index =
            DocsRsScraper::parse_search_index(LEGACY_SEARCH_INDEX, "demo_crate", "1.2.3").unwrap();

        assert_eq!(index.items.len(), 2);
        assert_eq!(index.items[0].name, "JoinSet");
        assert_eq!(index.items[1].name, "spawn");
    }

    #[test]
    fn parses_current_item_source_link() {
        let document = Html::parse_document(CURRENT_ITEM_HTML);
        let item = DocsRsScraper::parse_item_documentation(&document, "task::JoinSet").unwrap();
        let source = item.source_location.unwrap();

        assert_eq!(item.kind, "struct");
        assert_eq!(item.visibility, "public");
        assert_eq!(item.signature.as_deref(), Some("pub struct JoinSet<T>"));
        assert_eq!(source.file, "demo_crate/task/join_set.rs");
        assert_eq!(source.line, 3);
        assert_eq!(source.end_line, Some(5));
    }

    #[test]
    fn finds_and_parses_associated_item_sections() {
        let document = Html::parse_document(CURRENT_ITEM_HTML);
        let anchor = DocsRsScraper::find_associated_item_anchor(&document, "new").unwrap();
        let item = DocsRsScraper::parse_item_documentation_at(
            &document,
            "task::JoinSet::new",
            Some(&anchor),
        )
        .unwrap();

        assert_eq!(anchor, "method.new");
        assert_eq!(item.kind, "method");
        assert_eq!(
            item.signature.as_deref(),
            Some("pub fn new() -> JoinSet<T>")
        );
        assert!(item.rendered_markdown.contains("Creates an empty fixture"));
        assert_eq!(item.source_location.unwrap().line, 10);
    }

    #[test]
    fn extracts_real_source_snippet_from_current_rustdoc() {
        let location = SourceLocation {
            file: "demo_crate/task/join_set.rs".to_string(),
            line: 3,
            column: 1,
            end_line: Some(5),
            end_column: None,
        };
        let snippet =
            DocsRsScraper::parse_source_snippet(CURRENT_SOURCE_HTML, &location, 1, "task::JoinSet")
                .unwrap();

        assert_eq!(snippet.line_start, 2);
        assert_eq!(snippet.line_end, 6);
        assert_eq!(snippet.highlighted_line, Some(3));
        assert!(snippet.code.contains("pub struct JoinSet<T>"));
        assert!(snippet.code.contains("inner: Vec<T>"));
        assert!(!snippet.code.contains("not yet implemented"));
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_discover_item_url() {
        let scraper = DocsRsScraper::new().unwrap();

        // Test with a real struct that should exist
        match scraper
            .discover_item_url("tokio", "latest", "sync::Mutex")
            .await
        {
            Ok(url) => {
                assert!(url.contains("docs.rs/tokio"));
                assert!(url.contains("sync"));
                assert!(url.contains("Mutex"));
            }
            Err(e) => {
                // This might fail due to network issues or docs.rs structure changes
                println!("URL discovery test failed (expected in some environments): {e}");
            }
        }
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_fetch_search_index() {
        let scraper = DocsRsScraper::new().unwrap();
        let search_data = scraper
            .fetch_search_index("tokio", "latest")
            .await
            .expect("current docs.rs search index must remain compatible");
        assert_eq!(search_data.crate_name, "tokio");
        let join_set = search_data
            .items
            .iter()
            .find(|item| item.path == "tokio::task::JoinSet")
            .expect("Stringdex must expose the public JoinSet re-export");
        assert_eq!(join_set.kind, "struct");
        assert!(
            join_set.description.contains("collection of tasks"),
            "Stringdex description was not retained: {:?}",
            join_set.description
        );
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_fetch_current_source_snippet() {
        let scraper = DocsRsScraper::new().unwrap();
        let snippet = scraper
            .fetch_source_snippet("tokio", "latest", "task::JoinSet", 1)
            .await
            .expect("current docs.rs source links must remain compatible");

        assert!(
            snippet.code.contains("pub struct JoinSet"),
            "unexpected source snippet:\n{}",
            snippet.code
        );
        assert!(!snippet.code.contains("not yet implemented"));
        assert!(snippet.line_start <= snippet.highlighted_line.unwrap());
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_fetch_current_item_doc() {
        let scraper = DocsRsScraper::new().unwrap();
        let item = scraper
            .fetch_item_doc("tokio", "latest", "task::JoinSet")
            .await
            .expect("current docs.rs item pages must remain compatible");

        assert_eq!(item.kind, "struct");
        assert_eq!(item.visibility, "public");
        assert!(item
            .signature
            .as_deref()
            .is_some_and(|signature| signature.contains("pub struct JoinSet")));
        assert_eq!(
            item.source_location.as_ref().map(|source| source.line),
            Some(64)
        );
    }

    #[tokio::test]
    #[cfg(feature = "network-tests")]
    async fn test_fetch_current_associated_item_doc() {
        let scraper = DocsRsScraper::new().unwrap();
        let item = scraper
            .fetch_item_doc("tokio", "latest", "runtime::Runtime::new")
            .await
            .expect("associated-item paths must resolve through their parent pages");

        assert_eq!(item.kind, "method");
        assert_eq!(item.visibility, "public");
        assert!(item
            .signature
            .as_deref()
            .is_some_and(|signature| signature.contains("pub fn new")));
        assert!(item.source_location.is_some());
    }
}
