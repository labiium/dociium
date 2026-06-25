//! Rust Documentation MCP Server
//!
//! A Model Context Protocol server that provides comprehensive access to Rust crate documentation,
//! trait implementations, and source code exploration.

use crate::doc_engine::DocEngine;
use anyhow::Result;
use rmcp::{
    handler::server::router::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ErrorData, Implementation, ServerCapabilities, ServerInfo},
    service::RequestContext,
    tool, tool_router, RoleServer, ServerHandler,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The complete MCP tool surface exposed to agents.
const DEFAULT_ADVERTISED_TOOLS: &[&str] = &["search", "read"];

/// Configuration for selective tool enablement
#[derive(Debug, Clone)]
pub struct ToolConfig {
    /// Enable Rust-specific tools
    pub rust_enabled: bool,
    /// Enable Python-specific tools
    pub python_enabled: bool,
    /// Enable Node.js-specific tools
    pub node_enabled: bool,
    /// Enable cache management tools
    pub cache_enabled: bool,
}

impl ToolConfig {
    /// Create a config with all tools enabled
    pub fn all() -> Self {
        Self {
            rust_enabled: true,
            python_enabled: true,
            node_enabled: true,
            cache_enabled: true,
        }
    }

    /// Create a config with only Rust tools enabled
    pub fn rust_only() -> Self {
        Self {
            rust_enabled: true,
            python_enabled: false,
            node_enabled: false,
            cache_enabled: false, // cache tools disabled by default in language-only modes
        }
    }

    /// Create a config with only Python tools enabled
    pub fn python_only() -> Self {
        Self {
            rust_enabled: false,
            python_enabled: true,
            node_enabled: false,
            cache_enabled: false, // cache tools disabled by default in language-only modes
        }
    }

    /// Create a config with only Node.js tools enabled
    pub fn node_only() -> Self {
        Self {
            rust_enabled: false,
            python_enabled: false,
            node_enabled: true,
            cache_enabled: false, // cache tools disabled by default in language-only modes
        }
    }

    /// Apply disablement flags to the config
    pub fn apply_disables(
        mut self,
        no_rust: bool,
        no_python: bool,
        no_node: bool,
        no_cache: bool,
    ) -> Self {
        if no_rust {
            self.rust_enabled = false;
        }
        if no_python {
            self.python_enabled = false;
        }
        if no_node {
            self.node_enabled = false;
        }
        if no_cache {
            self.cache_enabled = false;
        }
        self
    }

    /// Validate that at least one category is enabled
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.rust_enabled && !self.python_enabled && !self.node_enabled {
            return Err(anyhow::anyhow!(
                "At least one language tool category must be enabled"
            ));
        }
        Ok(())
    }

    fn is_advertised(&self, tool_name: &str) -> bool {
        DEFAULT_ADVERTISED_TOOLS.contains(&tool_name)
    }

    fn allows_language(&self, language: &str) -> bool {
        match language.trim().to_lowercase().as_str() {
            "rust" => self.rust_enabled,
            "python" => self.python_enabled,
            "node" | "nodejs" | "javascript" | "typescript" => self.node_enabled,
            _ => self.rust_enabled || self.python_enabled || self.node_enabled,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RustDocsMcpServer {
    engine: Arc<DocEngine>,
    tool_router: ToolRouter<Self>,
    config: ToolConfig,
}

impl RustDocsMcpServer {
    pub async fn new(cache_dir: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::new_with_config(cache_dir, ToolConfig::all()).await
    }

    pub async fn new_with_config(
        cache_dir: impl AsRef<std::path::Path>,
        config: ToolConfig,
    ) -> Result<Self> {
        let engine = Arc::new(DocEngine::new(cache_dir).await?);
        Ok(Self::from_engine_with_config(engine, config))
    }

    pub fn from_engine(engine: Arc<DocEngine>) -> Self {
        Self::from_engine_with_config(engine, ToolConfig::all())
    }

    pub fn from_engine_with_config(engine: Arc<DocEngine>, config: ToolConfig) -> Self {
        Self {
            engine,
            tool_router: Self::tool_router(),
            config,
        }
    }
}

// Parameter structures for each tool
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchLanguage {
    Rust,
    Python,
}

impl SearchLanguage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadLanguage {
    Rust,
    Python,
    Node,
}

impl ReadLanguage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::Node => "node",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchTarget {
    Crates,
    Symbols,
    Code,
    TraitImpls,
    ImplsForType,
}

impl SearchTarget {
    fn as_str(self) -> &'static str {
        match self {
            Self::Crates => "crates",
            Self::Symbols => "symbols",
            Self::Code => "code",
            Self::TraitImpls => "trait_impls",
            Self::ImplsForType => "impls_for_type",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadTarget {
    ItemDoc,
    Source,
    Implementation,
    Imports,
    ClassMethods,
    ClassMethod,
    CrateInfo,
}

impl ReadTarget {
    fn as_str(self) -> &'static str {
        match self {
            Self::ItemDoc => "item_doc",
            Self::Source => "source",
            Self::Implementation => "implementation",
            Self::Imports => "imports",
            Self::ClassMethods => "class_methods",
            Self::ClassMethod => "class_method",
            Self::CrateInfo => "crate_info",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchParams {
    /// Search text. For trait_impls this is the trait path; for impls_for_type this is the type path.
    pub query: String,
    /// Optional language hint: rust or python. Node currently supports read targets, not search targets.
    pub language: Option<SearchLanguage>,
    /// Search mode: crates, symbols, code, trait_impls, or impls_for_type. Defaults to crates unless language=python or package is set.
    pub target: Option<SearchTarget>,
    /// Optional crate/package scope. Required for symbols, code, trait_impls, and impls_for_type.
    pub package: Option<String>,
    /// Optional Rust symbol kind filters for target=symbols.
    pub kinds: Option<Vec<String>>,
    /// Optional Rust crate version for Rust scoped searches.
    pub version: Option<String>,
    /// Maximum results. Defaults are target-specific.
    pub limit: Option<u32>,
    /// Optional project root for local Python package indexing.
    pub context_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadParams {
    /// Read mode: item_doc, source, implementation, imports, class_methods, class_method, or crate_info.
    pub target: ReadTarget,
    /// Item path, import line, class path, or crate name for crate_info.
    pub path: String,
    /// Optional language hint: rust, python, or node.
    pub language: Option<ReadLanguage>,
    /// Optional crate/package scope. Required for item/source/implementation/import/class targets.
    pub package: Option<String>,
    /// Optional Rust crate version for Rust documentation/source targets.
    pub version: Option<String>,
    /// Method name for target=class_method.
    pub method: Option<String>,
    /// Optional project root for local Python/Node package resolution.
    pub context_path: Option<String>,
    /// Rust source snippet context lines for target=source.
    pub context_lines: Option<u32>,
    /// Optional import line for target=imports; defaults to path when code_block is absent.
    pub import_line: Option<String>,
    /// Optional code block for target=imports.
    pub code_block: Option<String>,
    /// Include private Python class methods for target=class_methods.
    pub include_private: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchCratesParams {
    pub query: String,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CrateInfoParams {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GetItemDocParams {
    pub crate_name: String,
    pub path: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListTraitImplsParams {
    pub crate_name: String,
    pub trait_path: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListImplsForTypeParams {
    pub crate_name: String,
    pub type_path: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SourceSnippetParams {
    pub crate_name: String,
    pub item_path: String,
    pub context_lines: Option<u32>,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GetImplementationParams {
    /// Language of the package: "python" or "node".
    pub language: String,
    /// Package name as known to its package manager.
    pub package_name: String,
    /// Item path relative to package root: "path/to/file#item_name".
    pub item_path: String,
    /// Optional project/environment path; defaults to current dir.
    pub context_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchSymbolsParams {
    pub crate_name: String,
    pub query: String,
    pub kinds: Option<Vec<String>>,
    pub limit: Option<u32>,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SemanticSearchParams {
    /// Language to search; currently "python".
    pub language: String,
    /// Package or module name to search.
    pub package_name: String,
    /// Natural-language query.
    pub query: String,
    /// Maximum results; defaults to 10, max 50.
    pub limit: Option<u32>,
    /// Optional project root for local package resolution.
    pub context_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListClassMethodsParams {
    /// The language of the package (currently only "python" is supported)
    pub language: String,
    /// The name of the package
    pub package_name: String,
    /// Path to the class RELATIVE TO PACKAGE ROOT, format: "path/to/file#ClassName"
    ///
    /// IMPORTANT: Do NOT include the package name as a prefix.
    ///
    /// Examples (assuming package "requests"):
    /// - ✅ CORRECT: "sessions.py#Session"
    /// - ✅ CORRECT: "adapters.py#HTTPAdapter"
    /// - ❌ WRONG: "requests/sessions.py#Session"
    /// - ❌ WRONG: "requests/adapters.py#HTTPAdapter"
    pub item_path: String,
    /// Include private methods (starting with _)
    pub include_private: Option<bool>,
    /// Include inherited methods
    pub include_inherited: Option<bool>,
    /// Optional project context path
    pub context_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GetClassMethodParams {
    /// The language of the package (currently only "python" is supported)
    pub language: String,
    /// The name of the package
    pub package_name: String,
    /// Path to the class RELATIVE TO PACKAGE ROOT, format: "path/to/file#ClassName"
    ///
    /// IMPORTANT: Do NOT include the package name as a prefix.
    ///
    /// Examples (assuming package "requests"):
    /// - ✅ CORRECT: "sessions.py#Session"
    /// - ✅ CORRECT: "adapters.py#HTTPAdapter"
    /// - ❌ WRONG: "requests/sessions.py#Session"
    /// - ❌ WRONG: "requests/adapters.py#HTTPAdapter"
    pub item_path: String,
    /// The name of the method to retrieve
    pub method_name: String,
    /// Optional project context path
    pub context_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchPackageCodeParams {
    /// The language of the package (currently only "python" is supported)
    pub language: String,
    /// The name of the package to search
    pub package_name: String,
    /// Regex pattern to search for
    pub pattern: String,
    /// Search mode: "name", "signature", "docstring", or "fulltext"
    pub search_mode: String,
    /// Maximum number of results to return
    pub limit: Option<u32>,
    /// Optional project context path
    pub context_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ClearCacheParams {
    pub crate_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CacheStatsParams {}

/// Utility to validate crate names
fn validate_crate_name(name: &str) -> Result<(), ErrorData> {
    if name.is_empty() {
        return Err(ErrorData::invalid_params(
            "Crate name cannot be empty",
            None,
        ));
    }

    if name.len() > 64 {
        return Err(ErrorData::invalid_params(
            "Crate name too long (max 64 characters)",
            None,
        ));
    }

    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(ErrorData::invalid_params(
            "Crate name contains invalid characters",
            None,
        ));
    }

    if name.starts_with('-') || name.ends_with('-') {
        return Err(ErrorData::invalid_params(
            "Crate name cannot start or end with hyphen",
            None,
        ));
    }

    Ok(())
}

/// Utility to validate item paths
fn validate_item_path(path: &str) -> Result<(), ErrorData> {
    if path.is_empty() {
        return Err(ErrorData::invalid_params("Item path cannot be empty", None));
    }

    if path.len() > 512 {
        return Err(ErrorData::invalid_params(
            "Item path too long (max 512 characters)",
            None,
        ));
    }

    // Basic validation - should contain valid Rust identifiers separated by ::
    let parts: Vec<&str> = path.split("::").collect();
    for part in parts {
        if part.is_empty() {
            return Err(ErrorData::invalid_params(
                "Item path contains empty segments",
                None,
            ));
        }

        // Allow generics in the path
        let clean_part = part.split('<').next().unwrap_or(part);
        if !clean_part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(ErrorData::invalid_params(
                format!("Invalid identifier in path: {part}"),
                None,
            ));
        }
    }

    Ok(())
}

/// Validates Python/Node.js item_path to ensure it doesn't include the package name prefix
fn validate_python_item_path(item_path: &str, package_name: &str) -> Result<(), ErrorData> {
    // Check if the path starts with the package name followed by a path separator
    let normalized_package = package_name.trim().to_lowercase().replace(['-', '_'], "");

    if let Some(hash_pos) = item_path.find('#') {
        let file_path = &item_path[..hash_pos];
        let path_parts: Vec<&str> = file_path.split('/').collect();

        if !path_parts.is_empty() {
            let first_part = path_parts[0].to_lowercase().replace(['-', '_'], "");

            // Check if first part matches package name
            if first_part == normalized_package {
                // Suggest the correct path
                let suggested_path = if path_parts.len() > 1 {
                    path_parts[1..].join("/") + &item_path[hash_pos..]
                } else {
                    item_path[hash_pos..].to_string()
                };

                return Err(ErrorData::invalid_params(
                    format!(
                        "item_path should not include the package name '{}' as a prefix. \
                         The path is relative to the package root. \
                         Try using '{}' instead of '{}'",
                        package_name, suggested_path, item_path
                    ),
                    None,
                ));
            }
        }
    }

    // Also validate the format
    if !item_path.contains('#') {
        return Err(ErrorData::invalid_params(
            "item_path must contain '#' to separate file path from item name (e.g., 'file.py#ClassName')",
            None,
        ));
    }

    Ok(())
}

fn category_disabled_error(category: &str, enable_hint: &str) -> ErrorData {
    ErrorData::invalid_request(
        format!("{category} tools are disabled. To enable, start the server {enable_hint}."),
        None,
    )
}

fn to_tool_result<T: Serialize>(value: &T, label: &str) -> Result<CallToolResult, ErrorData> {
    let json_value = serde_json::to_value(value).map_err(|e| {
        ErrorData::internal_error(format!("Failed to serialize {label}: {e}"), None)
    })?;
    Ok(CallToolResult::structured(json_value))
}

fn parse_python_item_path(item_path: &str) -> Result<(&str, &str), ErrorData> {
    item_path.split_once('#').ok_or_else(|| {
        ErrorData::invalid_params("item_path must be in format 'path/to/file#ClassName'", None)
    })
}

fn required_param<'a>(
    value: &'a Option<String>,
    name: &str,
    target: &str,
) -> Result<&'a str, ErrorData> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ErrorData::invalid_params(
                format!("docs target '{target}' requires parameter '{name}'"),
                None,
            )
        })
}

#[tool_router]
impl RustDocsMcpServer {
    fn ensure_rust_enabled(&self) -> Result<(), ErrorData> {
        if self.config.rust_enabled {
            Ok(())
        } else {
            Err(category_disabled_error(
                "Rust",
                "without the --no-rust flag (or use --rust-only for Rust-only mode)",
            ))
        }
    }

    fn ensure_python_enabled(&self) -> Result<(), ErrorData> {
        if self.config.python_enabled {
            Ok(())
        } else {
            Err(category_disabled_error(
                "Python",
                "without the --no-python flag (or use --python-only for Python-only mode)",
            ))
        }
    }

    fn ensure_cache_enabled(&self) -> Result<(), ErrorData> {
        if self.config.cache_enabled {
            Ok(())
        } else {
            Err(category_disabled_error(
                "Cache management",
                "without the --no-cache flag",
            ))
        }
    }

    fn ensure_language_enabled(&self, language: &str) -> Result<(), ErrorData> {
        if self.config.allows_language(language) {
            Ok(())
        } else {
            Err(category_disabled_error(
                language.trim(),
                "with that language category enabled",
            ))
        }
    }

    /// Search documentation/code across languages.
    #[tool(
        description = "Search documentation and code. Targets: crates (Rust crate discovery), symbols (Rust item search within package), code (Python semantic code search), trait_impls (Rust implementors of a trait), impls_for_type (Rust traits implemented for a type). Node packages are currently read-only; use read when you already know the item path."
    )]
    pub async fn search(
        &self,
        params: Parameters<SearchParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let SearchParams {
            query,
            language,
            target,
            package,
            kinds,
            version,
            limit,
            context_path,
        } = params.0;

        let has_package = package
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some();
        let default_target = match language {
            Some(SearchLanguage::Python) => SearchTarget::Code,
            Some(SearchLanguage::Rust) | None => {
                if has_package {
                    SearchTarget::Symbols
                } else {
                    SearchTarget::Crates
                }
            }
        };
        let target = target.unwrap_or(default_target);

        match target {
            SearchTarget::Crates => {
                self.search_crates(Parameters(SearchCratesParams { query, limit }))
                    .await
            }
            SearchTarget::Symbols => {
                let crate_name = required_param(&package, "package", target.as_str())?.to_string();
                self.search_symbols(Parameters(SearchSymbolsParams {
                    crate_name,
                    query,
                    kinds,
                    limit,
                    version,
                }))
                .await
            }
            SearchTarget::Code => {
                let package_name =
                    required_param(&package, "package", target.as_str())?.to_string();
                if language.is_some_and(|language| language != SearchLanguage::Python) {
                    return Err(ErrorData::invalid_params(
                        "search target 'code' currently supports language 'python'; use read target 'implementation' for known Node paths",
                        None,
                    ));
                }
                self.semantic_search(Parameters(SemanticSearchParams {
                    language: SearchLanguage::Python.as_str().to_string(),
                    package_name,
                    query,
                    limit,
                    context_path,
                }))
                .await
            }
            SearchTarget::TraitImpls => {
                let crate_name = required_param(&package, "package", target.as_str())?.to_string();
                self.list_trait_impls(Parameters(ListTraitImplsParams {
                    crate_name,
                    trait_path: query,
                    version,
                }))
                .await
            }
            SearchTarget::ImplsForType => {
                let crate_name = required_param(&package, "package", target.as_str())?.to_string();
                self.list_impls_for_type(Parameters(ListImplsForTypeParams {
                    crate_name,
                    type_path: query,
                    version,
                }))
                .await
            }
        }
    }

    /// Fetch documentation/source or resolve a specific item.
    #[tool(
        description = "Read a known documentation or source target. Targets: item_doc (Rust docs for an item), source (Rust source or Python/Node implementation), implementation (Python/Node source for a known item), imports (resolve use/import/from statements), class_methods (list Python class methods), class_method (read one Python method), crate_info (Rust crate metadata)."
    )]
    pub async fn read(&self, params: Parameters<ReadParams>) -> Result<CallToolResult, ErrorData> {
        let ReadParams {
            target,
            path,
            language,
            package,
            version,
            method,
            context_path,
            context_lines,
            import_line,
            code_block,
            include_private,
        } = params.0;

        match target {
            ReadTarget::ItemDoc => {
                let crate_name = required_param(&package, "package", target.as_str())?.to_string();
                self.get_item_doc(Parameters(GetItemDocParams {
                    crate_name,
                    path,
                    version,
                }))
                .await
            }
            ReadTarget::Source => {
                let package_name =
                    required_param(&package, "package", target.as_str())?.to_string();
                let language = language.unwrap_or(ReadLanguage::Rust);
                match language {
                    ReadLanguage::Python | ReadLanguage::Node => {
                        self.get_implementation(Parameters(GetImplementationParams {
                            language: language.as_str().to_string(),
                            package_name,
                            item_path: path,
                            context_path,
                        }))
                        .await
                    }
                    ReadLanguage::Rust => {
                        self.source_snippet(Parameters(SourceSnippetParams {
                            crate_name: package_name,
                            item_path: path,
                            context_lines,
                            version,
                        }))
                        .await
                    }
                }
            }
            ReadTarget::Implementation => {
                let package_name =
                    required_param(&package, "package", target.as_str())?.to_string();
                let language = language.unwrap_or(ReadLanguage::Python);
                if language == ReadLanguage::Rust {
                    return Err(ErrorData::invalid_params(
                        "read target 'implementation' supports python/node; use item_doc or source for Rust",
                        None,
                    ));
                }
                self.get_implementation(Parameters(GetImplementationParams {
                    language: language.as_str().to_string(),
                    package_name,
                    item_path: path,
                    context_path,
                }))
                .await
            }
            ReadTarget::Imports => {
                let package_name =
                    required_param(&package, "package", target.as_str())?.to_string();
                let language = language.ok_or_else(|| {
                    ErrorData::invalid_params(
                        "read target 'imports' requires parameter 'language'",
                        None,
                    )
                })?;
                let import_line = import_line.or_else(|| {
                    if code_block.is_none() {
                        Some(path)
                    } else {
                        None
                    }
                });
                self.resolve_imports(Parameters(
                    crate::doc_engine::types::ImportResolutionParams {
                        language: language.as_str().to_string(),
                        package: package_name,
                        version,
                        import_line,
                        code_block,
                        context_path,
                    },
                ))
                .await
            }
            ReadTarget::ClassMethods => {
                let package_name =
                    required_param(&package, "package", target.as_str())?.to_string();
                self.list_class_methods(Parameters(ListClassMethodsParams {
                    language: language
                        .unwrap_or(ReadLanguage::Python)
                        .as_str()
                        .to_string(),
                    package_name,
                    item_path: path,
                    include_private,
                    include_inherited: None,
                    context_path,
                }))
                .await
            }
            ReadTarget::ClassMethod => {
                let package_name =
                    required_param(&package, "package", target.as_str())?.to_string();
                let method_name = required_param(&method, "method", target.as_str())?.to_string();
                self.get_class_method(Parameters(GetClassMethodParams {
                    language: language
                        .unwrap_or(ReadLanguage::Python)
                        .as_str()
                        .to_string(),
                    package_name,
                    item_path: path,
                    method_name,
                    context_path,
                }))
                .await
            }
            ReadTarget::CrateInfo => {
                let name = package
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(path.trim())
                    .to_string();
                self.crate_info(Parameters(CrateInfoParams { name })).await
            }
        }
    }
}

impl RustDocsMcpServer {
    /// Search for crates on crates.io
    pub async fn search_crates(
        &self,
        params: Parameters<SearchCratesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_rust_enabled()?;

        let SearchCratesParams { query, limit } = params.0;

        // Validate query
        if query.trim().is_empty() {
            return Err(ErrorData::invalid_params(
                "Search query cannot be empty",
                None,
            ));
        }

        if query.len() > 256 {
            return Err(ErrorData::invalid_params(
                "Search query too long (max 256 characters)",
                None,
            ));
        }

        let results = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.engine.search_crates(&query, limit.unwrap_or(10)),
        )
        .await
        .map_err(|_| {
            ErrorData::internal_error(
                format!("Timeout searching crates with query: {query}"),
                None,
            )
        })?
        .map_err(|e| ErrorData::internal_error(format!("Failed to search crates.io for '{query}': {e}. Ensure you have internet connectivity and the query is valid."), None))?;

        to_tool_result(&results, "crate search results")
    }

    /// Get detailed information about a specific crate
    pub async fn crate_info(
        &self,
        params: Parameters<CrateInfoParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_rust_enabled()?;

        let CrateInfoParams { name } = params.0;

        // Validate crate name
        validate_crate_name(&name)?;

        let info = self.engine.crate_info(&name).await.map_err(|e| {
            ErrorData::internal_error(format!("Failed to fetch metadata for crate '{name}': {e}. Verify the crate name is spelled correctly and exists on crates.io."), None)
        })?;

        to_tool_result(&info, "crate metadata")
    }

    /// Get documentation for a specific item in a crate
    pub async fn get_item_doc(
        &self,
        params: Parameters<GetItemDocParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_rust_enabled()?;

        let GetItemDocParams {
            crate_name,
            path,
            version,
        } = params.0;

        // Validate inputs
        validate_crate_name(&crate_name)?;
        validate_item_path(&path)?;

        tracing::info!(
            "MCP get_item_doc: crate={}, path={}, version={:?}",
            crate_name,
            path,
            version
        );

        // Add timeout to the entire operation
        let doc = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            self.engine
                .get_item_doc(&crate_name, &path, version.as_deref()),
        )
        .await
        .map_err(|_| {
            tracing::warn!("Timeout in get_item_doc for {}::{}", crate_name, path);
            ErrorData::internal_error(
                format!("Timeout getting documentation for {crate_name}::{path}"),
                None,
            )
        })?
        .map_err(|e| {
            tracing::error!("Error in get_item_doc for {}::{}: {}", crate_name, path, e);
            ErrorData::internal_error(format!("Failed to retrieve documentation for '{crate_name}::{path}': {e}. The item may not exist or the rustdoc format may be incompatible."), None)
        })?;

        to_tool_result(&doc, "documentation data")
    }

    /// List all implementations of a trait
    pub async fn list_trait_impls(
        &self,
        params: Parameters<ListTraitImplsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_rust_enabled()?;

        let ListTraitImplsParams {
            crate_name,
            trait_path,
            version,
        } = params.0;

        // Validate inputs
        validate_crate_name(&crate_name)?;
        validate_item_path(&trait_path)?;

        let impls = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.engine
                .list_trait_impls(&crate_name, &trait_path, version.as_deref()),
        )
        .await
        .map_err(|_| {
            ErrorData::internal_error(
                format!("Timeout listing trait implementations for {crate_name}::{trait_path}"),
                None,
            )
        })?
        .map_err(|e| {
            ErrorData::internal_error(format!("Failed to list implementations for trait '{crate_name}::{trait_path}': {e}. Verify the trait exists and is accessible."), None)
        })?;

        to_tool_result(&impls, "trait implementation list")
    }

    /// List all trait implementations for a specific type
    pub async fn list_impls_for_type(
        &self,
        params: Parameters<ListImplsForTypeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_rust_enabled()?;

        let ListImplsForTypeParams {
            crate_name,
            type_path,
            version,
        } = params.0;

        // Validate inputs
        validate_crate_name(&crate_name)?;
        validate_item_path(&type_path)?;

        let impls = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.engine
                .list_impls_for_type(&crate_name, &type_path, version.as_deref()),
        )
        .await
        .map_err(|_| {
            ErrorData::internal_error(
                format!("Timeout listing type implementations for {crate_name}::{type_path}"),
                None,
            )
        })?
        .map_err(|e| {
            ErrorData::internal_error(format!("Failed to list trait implementations for type '{crate_name}::{type_path}': {e}. Verify the type exists."), None)
        })?;

        to_tool_result(&impls, "type implementation list")
    }

    /// Get source code snippet for an item
    pub async fn source_snippet(
        &self,
        params: Parameters<SourceSnippetParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_rust_enabled()?;

        let SourceSnippetParams {
            crate_name,
            item_path,
            context_lines,
            version,
        } = params.0;

        // Validate inputs
        validate_crate_name(&crate_name)?;
        validate_item_path(&item_path)?;

        // Default context lines if not provided
        let context = context_lines.unwrap_or(5);
        if context > 100 {
            return Err(ErrorData::invalid_params(
                "context_lines too large (max 100)",
                None,
            ));
        }

        let snippet = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.engine
                .source_snippet(&crate_name, &item_path, context, version.as_deref()),
        )
        .await
        .map_err(|_| {
            ErrorData::internal_error(
                format!("Timeout getting source snippet for {crate_name}::{item_path}"),
                None,
            )
        })?
        .map_err(|e| {
            ErrorData::internal_error(format!("Failed to retrieve source code for '{crate_name}::{item_path}': {e}. The source may not be available or the item path may be incorrect."), None)
        })?;

        to_tool_result(&snippet, "source snippet")
    }

    /// Get the implementation and documentation for a code item from a local environment
    pub async fn get_implementation(
        &self,
        params: Parameters<GetImplementationParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let GetImplementationParams {
            language,
            package_name,
            item_path,
            context_path,
        } = params.0;

        let lang_lower = language.trim().to_lowercase();
        self.ensure_language_enabled(&lang_lower)?;

        if package_name.trim().is_empty() {
            return Err(ErrorData::invalid_params(
                "A valid package_name is required.",
                None,
            ));
        }
        if item_path.trim().is_empty() || !item_path.contains('#') {
            return Err(ErrorData::invalid_params(
                "item_path must be in the format 'path/to/file#item_name'.",
                None,
            ));
        }

        // Validate that item_path doesn't include package name prefix for Python/Node
        if lang_lower == "python" || lang_lower == "node" {
            validate_python_item_path(&item_path, &package_name)?;
        }

        let context = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            self.engine.get_implementation_context(
                &language,
                &package_name,
                &item_path,
                context_path.as_deref(),
            ),
        )
        .await
        .map_err(|_| {
            ErrorData::internal_error(
                format!("Timeout getting implementation context for {item_path} in {package_name}"),
                None,
            )
        })?
        .map_err(|e| {
            ErrorData::internal_error(format!("Failed to get implementation for '{item_path}' in package '{package_name}': {e}. Check that the package is installed and the path format is correct (e.g., 'module.py#ClassName')."), None)
        })?;

        to_tool_result(&context, "implementation context")
    }

    /// Resolve import statements to concrete symbol source locations (best-effort).
    pub async fn resolve_imports(
        &self,
        params: Parameters<crate::doc_engine::types::ImportResolutionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let p = params.0;
        self.ensure_language_enabled(&p.language)?;

        // Basic validation
        if p.language.trim().is_empty() {
            return Err(ErrorData::invalid_params("language cannot be empty", None));
        }
        if p.package.trim().is_empty() {
            return Err(ErrorData::invalid_params("package cannot be empty", None));
        }
        if p.import_line.is_none() && p.code_block.is_none() {
            return Err(ErrorData::invalid_params(
                "Either import_line or code_block must be provided",
                None,
            ));
        }

        let fut = self.engine.resolve_imports(&p);

        let response = tokio::time::timeout(std::time::Duration::from_secs(30), fut)
            .await
            .map_err(|_| {
                ErrorData::internal_error(
                    "Timeout resolving imports (exceeded 30s)".to_string(),
                    None,
                )
            })?
            .map_err(|e| {
                ErrorData::internal_error(format!("Failed to resolve imports for package '{}': {e}. Ensure the package is installed and the import statement is valid.", p.package), None)
            })?;

        to_tool_result(&response, "import resolution results")
    }

    /// Search for symbols within a crate
    pub async fn search_symbols(
        &self,
        params: Parameters<SearchSymbolsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_rust_enabled()?;

        let SearchSymbolsParams {
            crate_name,
            query,
            kinds,
            limit,
            version,
        } = params.0;

        // Validate inputs
        validate_crate_name(&crate_name)?;

        if query.trim().is_empty() {
            return Err(ErrorData::invalid_params(
                "Search query cannot be empty",
                None,
            ));
        }

        if query.len() > 256 {
            return Err(ErrorData::invalid_params(
                "Search query too long (max 256 characters)",
                None,
            ));
        }

        // Validate limit
        let search_limit = limit.unwrap_or(20);
        if search_limit > 100 {
            return Err(ErrorData::invalid_params(
                "Search limit too large (max 100)",
                None,
            ));
        }

        let results = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.engine.search_symbols(
                &crate_name,
                &query,
                kinds.as_deref(),
                search_limit,
                version.as_deref(),
            ),
        )
        .await
        .map_err(|_| {
            ErrorData::internal_error(
                format!("Timeout searching symbols in {crate_name} for query: {query}"),
                None,
            )
        })?
        .map_err(|e| ErrorData::internal_error(format!("Failed to search symbols in crate '{crate_name}' for '{query}': {e}. The crate may not be indexed or the query may be malformed."), None))?;

        // Convert engine (legacy) SymbolSearchResult into shared_types canonical form
        let shared_results: Vec<crate::shared_types::SymbolSearchResult> = results
            .into_iter()
            .map(|r| crate::shared_types::SymbolSearchResult {
                path: r.path,
                kind: r.kind,
                score: r.score,
                doc_summary: r.doc_summary,
                source_location: r
                    .source_location
                    .map(|sl| crate::shared_types::SourceLocation {
                        file: sl.file,
                        line: sl.line,
                        column: sl.column,
                        end_line: sl.end_line,
                        end_column: sl.end_column,
                    }),
                visibility: r.visibility,
                signature: r.signature,
                module_path: r.module_path,
            })
            .collect();

        to_tool_result(&shared_results, "symbol search results")
    }

    /// Perform semantic semantic search across local language packages (Python support).
    pub async fn semantic_search(
        &self,
        params: Parameters<SemanticSearchParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_python_enabled()?;

        let SemanticSearchParams {
            language,
            package_name,
            query,
            limit,
            context_path,
        } = params.0;

        if language.trim().is_empty() {
            return Err(ErrorData::invalid_params("language cannot be empty", None));
        }

        let normalized_language = language.trim().to_lowercase();
        if normalized_language != "python" {
            return Err(ErrorData::invalid_params(
                "semantic search currently supports language 'python' only",
                None,
            ));
        }

        if package_name.trim().is_empty() {
            return Err(ErrorData::invalid_params(
                "package_name cannot be empty",
                None,
            ));
        }

        if query.trim().is_empty() {
            return Err(ErrorData::invalid_params("query cannot be empty", None));
        }

        if query.len() > 512 {
            return Err(ErrorData::invalid_params(
                "query too long (max 512 characters)",
                None,
            ));
        }

        let search_limit = limit.unwrap_or(10);
        if search_limit == 0 {
            return Err(ErrorData::invalid_params(
                "limit must be greater than zero",
                None,
            ));
        }
        if search_limit > 50 {
            return Err(ErrorData::invalid_params("limit too large (max 50)", None));
        }

        let results = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.engine.semantic_search(
                &normalized_language,
                package_name.trim(),
                query.trim(),
                search_limit as usize,
                context_path
                    .as_deref()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty()),
            ),
        )
        .await
        .map_err(|_| {
            ErrorData::internal_error(
                format!(
                    "Timeout performing semantic search in package '{}' for query '{}'",
                    package_name, query
                ),
                None,
            )
        })?
        .map_err(|e| {
            ErrorData::internal_error(
                format!("Failed semantic search in package '{package_name}' for '{query}': {e}. Ensure the package is installed in the specified context path."),
                None,
            )
        })?;

        to_tool_result(&results, "semantic search results")
    }

    /// List all methods of a class
    pub async fn list_class_methods(
        &self,
        params: Parameters<ListClassMethodsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_python_enabled()?;

        let ListClassMethodsParams {
            language,
            package_name,
            item_path,
            include_private,
            include_inherited: _,
            context_path,
        } = params.0;

        if language.trim().to_lowercase() != "python" {
            return Err(ErrorData::invalid_params(
                "Currently only 'python' is supported",
                None,
            ));
        }

        // Validate that item_path doesn't include package name prefix
        validate_python_item_path(&item_path, &package_name)?;

        let (relative_path, class_name) = parse_python_item_path(&item_path)?;

        let context = std::path::PathBuf::from(context_path.as_deref().unwrap_or("."));

        let methods = self
            .engine
            .python_processor
            .list_class_methods(
                &package_name,
                &context,
                relative_path,
                class_name,
                include_private.unwrap_or(false),
            )
            .await
            .map_err(|e| {
                ErrorData::internal_error(format!("Failed to list methods for class '{class_name}' in '{package_name}': {e}. Verify the class exists at '{relative_path}'."), None)
            })?;

        to_tool_result(&methods, "class methods")
    }

    /// Get a specific method from a class
    pub async fn get_class_method(
        &self,
        params: Parameters<GetClassMethodParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_python_enabled()?;

        let GetClassMethodParams {
            language,
            package_name,
            item_path,
            method_name,
            context_path,
        } = params.0;

        if language.trim().to_lowercase() != "python" {
            return Err(ErrorData::invalid_params(
                "Currently only 'python' is supported",
                None,
            ));
        }

        // Validate that item_path doesn't include package name prefix
        validate_python_item_path(&item_path, &package_name)?;

        let (relative_path, class_name) = parse_python_item_path(&item_path)?;

        let context = std::path::PathBuf::from(context_path.as_deref().unwrap_or("."));

        let method = self
            .engine
            .python_processor
            .get_class_method(
                &package_name,
                &context,
                relative_path,
                class_name,
                &method_name,
            )
            .await
            .map_err(|e| {
                ErrorData::internal_error(format!("Failed to get method '{method_name}' from class '{class_name}': {e}. Verify the method exists and is accessible."), None)
            })?;

        to_tool_result(&method, "class method data")
    }

    /// Search code across a package
    pub async fn search_package_code(
        &self,
        params: Parameters<SearchPackageCodeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_python_enabled()?;

        let SearchPackageCodeParams {
            language,
            package_name,
            pattern,
            search_mode,
            limit,
            context_path,
        } = params.0;

        if language.trim().to_lowercase() != "python" {
            return Err(ErrorData::invalid_params(
                "Currently only 'python' is supported",
                None,
            ));
        }

        let mode = match search_mode.to_lowercase().as_str() {
            "name" => crate::doc_engine::python_analyzer::SearchMode::Name,
            "signature" => crate::doc_engine::python_analyzer::SearchMode::Signature,
            "docstring" => crate::doc_engine::python_analyzer::SearchMode::Docstring,
            "fulltext" => crate::doc_engine::python_analyzer::SearchMode::FullText,
            _ => {
                return Err(ErrorData::invalid_params(
                    "search_mode must be 'name', 'signature', 'docstring', or 'fulltext'",
                    None,
                ));
            }
        };

        let context = std::path::PathBuf::from(context_path.as_deref().unwrap_or("."));

        let search_limit = limit.unwrap_or(10) as usize;
        if search_limit > 100 {
            return Err(ErrorData::invalid_params("limit too large (max 100)", None));
        }

        let results = self
            .engine
            .python_processor
            .search_package(&package_name, &context, &pattern, mode, search_limit)
            .await
            .map_err(|e| {
                ErrorData::internal_error(format!("Failed to search package '{package_name}' for pattern '{pattern}': {e}. Check that the package is installed and the regex pattern is valid."), None)
            })?;

        to_tool_result(&results, "package search results")
    }

    /// Get cache statistics
    pub async fn get_cache_stats(
        &self,
        _params: Parameters<CacheStatsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_cache_enabled()?;

        let stats = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.engine.get_cache_stats(),
        )
        .await
        .map_err(|_| ErrorData::internal_error("Timeout getting cache stats".to_string(), None))?
        .map_err(|e| ErrorData::internal_error(format!("Failed to retrieve cache statistics: {e}. The cache directory may be inaccessible."), None))?;

        to_tool_result(&stats, "cache statistics")
    }

    /// Clear cache entries
    pub async fn clear_cache(
        &self,
        params: Parameters<ClearCacheParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_cache_enabled()?;

        let result = if let Some(ref crate_name) = params.0.crate_name {
            // Clear cache for specific crate
            validate_crate_name(crate_name)?;
            self.engine
                .clear_crate_cache(crate_name)
                .await
                .map_err(|e| {
                ErrorData::internal_error(format!("Failed to clear cache for crate '{crate_name}': {e}. The crate may not be cached or the cache directory may be locked."), None)
            })?
        } else {
            // Clear all cache
            self.engine.clear_all_cache().await.map_err(|e| {
                ErrorData::internal_error(format!("Failed to clear all cache entries: {e}. Some cache files may be in use by another process."), None)
            })?
        };

        to_tool_result(&result, "cache clear result")
    }

    /// Cleanup expired cache entries
    pub async fn cleanup_cache(
        &self,
        _params: Parameters<CacheStatsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.ensure_cache_enabled()?;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            self.engine.cleanup_expired_cache(),
        )
        .await
        .map_err(|_| ErrorData::internal_error("Timeout cleaning up cache".to_string(), None))?
        .map_err(|e| ErrorData::internal_error(format!("Failed to clean up expired cache entries: {e}. Some entries may be locked or the cache directory may be inaccessible."), None))?;

        to_tool_result(&result, "cache cleanup result")
    }
}

impl ServerHandler for RustDocsMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            protocol_version: Default::default(),
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            server_info: Implementation {
                name: "dociium".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                title: Some("Dociium Docs MCP".to_string()),
                website_url: Some("https://github.com/labiium/dociium".to_string()),
                icons: Some(vec![]),
            },
            instructions: Some(
                "Code documentation and source search for Rust, Python, and Node. Use search to find crates, symbols, code, or trait/type implementations. Use read to fetch docs, source, implementations, import resolutions, class methods, or crate metadata."
                    .to_string(),
            ),
        }
    }

    async fn initialize(
        &self,
        _request: rmcp::model::InitializeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, ErrorData> {
        Ok(self.get_info())
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, ErrorData> {
        let all_tools = self.tool_router.list_all();
        let filtered_tools: Vec<rmcp::model::Tool> = all_tools
            .into_iter()
            .filter(|tool| self.config.is_advertised(tool.name.as_ref()))
            .collect();

        Ok(rmcp::model::ListToolsResult {
            tools: filtered_tools,
            next_cursor: None,
            meta: None,
        })
    }

    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResult, ErrorData> {
        use rmcp::handler::server::tool::ToolCallContext;

        let tool_context = ToolCallContext::new(self, request, context);
        self.tool_router.call(tool_context).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ===== ToolConfig Tests =====
    #[test]
    fn test_tool_config_rust_only() {
        let config = ToolConfig::rust_only();
        assert!(config.rust_enabled);
        assert!(!config.python_enabled);
        assert!(!config.node_enabled);
        assert!(!config.cache_enabled); // cache disabled by default in language-only modes
    }

    #[test]
    fn test_tool_config_python_only() {
        let config = ToolConfig::python_only();
        assert!(!config.rust_enabled);
        assert!(config.python_enabled);
        assert!(!config.node_enabled);
        assert!(!config.cache_enabled); // cache disabled by default in language-only modes
    }

    #[test]
    fn test_tool_config_node_only() {
        let config = ToolConfig::node_only();
        assert!(!config.rust_enabled);
        assert!(!config.python_enabled);
        assert!(config.node_enabled);
        assert!(!config.cache_enabled); // cache disabled by default in language-only modes
    }

    #[test]
    fn test_tool_config_all() {
        let config = ToolConfig::all();
        assert!(config.rust_enabled);
        assert!(config.python_enabled);
        assert!(config.node_enabled);
        assert!(config.cache_enabled);
    }

    #[test]
    fn test_tool_config_apply_disables() {
        let config = ToolConfig::all().apply_disables(true, false, false, false); // disable rust only

        assert!(!config.rust_enabled);
        assert!(config.python_enabled);
        assert!(config.node_enabled);
        assert!(config.cache_enabled);
    }

    #[test]
    fn test_tool_config_validate_empty() {
        let config = ToolConfig {
            rust_enabled: false,
            python_enabled: false,
            node_enabled: false,
            cache_enabled: false,
        };

        assert!(config.validate().is_err());
    }

    #[test]
    fn test_tool_config_validate_rejects_cache_only_mcp_server() {
        let config = ToolConfig {
            rust_enabled: false,
            python_enabled: false,
            node_enabled: false,
            cache_enabled: true,
        };

        assert!(config.validate().is_err());
    }

    #[test]
    fn test_tool_config_advertises_thin_language_tools() {
        let rust = ToolConfig::rust_only();
        assert!(rust.is_advertised("search"));
        assert!(rust.is_advertised("read"));
        assert!(!rust.is_advertised("search_crates"));
        assert!(!rust.is_advertised("resolve_imports"));
        assert!(!rust.is_advertised("crate_info"));
        assert!(!rust.is_advertised("semantic_search"));
        assert!(!rust.is_advertised("get_implementation"));
        assert!(!rust.is_advertised("get_cache_stats"));

        let python = ToolConfig::python_only();
        assert!(python.is_advertised("search"));
        assert!(python.is_advertised("read"));
        assert!(!python.is_advertised("search_crates"));
        assert!(!python.is_advertised("semantic_search"));
        assert!(!python.is_advertised("get_implementation"));
        assert!(!python.is_advertised("resolve_imports"));
        assert!(!python.is_advertised("list_class_methods"));
        assert!(!python.is_advertised("get_class_method"));
        assert!(!python.is_advertised("search_package_code"));
        assert!(!python.is_advertised("get_cache_stats"));

        let node = ToolConfig::node_only();
        assert!(node.is_advertised("search"));
        assert!(node.is_advertised("read"));
        assert!(!node.is_advertised("search_crates"));
        assert!(!node.is_advertised("semantic_search"));
        assert!(!node.is_advertised("get_implementation"));
        assert!(!node.is_advertised("resolve_imports"));
        assert!(!node.is_advertised("get_cache_stats"));
    }

    #[test]
    fn test_default_advertisement_contains_only_thin_tools() {
        let config = ToolConfig::all();
        for tool in DEFAULT_ADVERTISED_TOOLS {
            assert!(config.is_advertised(tool), "{tool} should be advertised");
        }

        for hidden in [
            "search_crates",
            "crate_info",
            "get_item_doc",
            "list_trait_impls",
            "list_impls_for_type",
            "source_snippet",
            "search_symbols",
            "semantic_search",
            "get_implementation",
            "resolve_imports",
            "get_cache_stats",
            "clear_cache",
            "cleanup_cache",
            "list_class_methods",
            "get_class_method",
            "search_package_code",
        ] {
            assert!(!config.is_advertised(hidden), "{hidden} should be hidden");
        }
    }

    #[test]
    fn test_advertised_tool_counts_stay_small() {
        let known_tools = [
            "search_crates",
            "search",
            "read",
            "crate_info",
            "get_item_doc",
            "list_trait_impls",
            "list_impls_for_type",
            "source_snippet",
            "get_implementation",
            "resolve_imports",
            "search_symbols",
            "semantic_search",
            "list_class_methods",
            "get_class_method",
            "search_package_code",
            "get_cache_stats",
            "clear_cache",
            "cleanup_cache",
        ];

        let count = |config: ToolConfig| {
            known_tools
                .iter()
                .filter(|tool| config.is_advertised(tool))
                .count()
        };

        assert_eq!(count(ToolConfig::all()), 2);
        assert_eq!(count(ToolConfig::rust_only()), 2);
        assert_eq!(count(ToolConfig::python_only()), 2);
        assert_eq!(count(ToolConfig::node_only()), 2);
    }

    #[test]
    fn test_registered_mcp_router_contains_only_search_and_read() {
        let mut names: Vec<String> = RustDocsMcpServer::tool_router()
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();

        assert_eq!(names, ["read", "search"]);
    }

    #[test]
    fn test_search_read_schemas_advertise_only_canonical_targets() {
        let search_schema = serde_json::to_string(&schemars::schema_for!(SearchParams)).unwrap();
        assert!(search_schema.contains("trait_impls"));
        assert!(search_schema.contains("impls_for_type"));
        assert!(!search_schema.contains("semantic_search"));

        let read_schema = serde_json::to_string(&schemars::schema_for!(ReadParams)).unwrap();
        assert!(read_schema.contains("class_methods"));
        assert!(read_schema.contains("crate_info"));
        assert!(!read_schema.contains("source_snippet"));
        assert!(!read_schema.contains("resolve_imports"));
    }

    #[test]
    fn test_tool_config_filters_language_calls() {
        let python = ToolConfig::python_only();
        assert!(python.allows_language("python"));
        assert!(!python.allows_language("rust"));
        assert!(!python.allows_language("node"));

        let node = ToolConfig::node_only();
        assert!(node.allows_language("javascript"));
        assert!(node.allows_language("typescript"));
        assert!(!node.allows_language("python"));
    }

    // ===== Input Validation Tests =====
    #[test]
    fn test_validate_crate_name() {
        assert!(validate_crate_name("serde").is_ok());
        assert!(validate_crate_name("serde_json").is_ok());
        assert!(validate_crate_name("serde-json").is_ok());
        assert!(validate_crate_name("").is_err());
        assert!(validate_crate_name("-serde").is_err());
        assert!(validate_crate_name("serde-").is_err());
        assert!(validate_crate_name("serde@json").is_err());
        assert!(validate_crate_name(&"a".repeat(100)).is_err());
    }

    #[test]
    fn test_validate_item_path() {
        assert!(validate_item_path("std::collections::HashMap").is_ok());
        assert!(validate_item_path("HashMap").is_ok());
        assert!(validate_item_path("std::collections::HashMap<K, V>").is_ok());
        assert!(validate_item_path("").is_err());
        assert!(validate_item_path("std::").is_err());
        assert!(validate_item_path("std::::HashMap").is_err());
        assert!(validate_item_path(&"a".repeat(1000)).is_err());
    }
}
