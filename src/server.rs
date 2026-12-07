//! Rust Documentation MCP Server
//!
//! A Model Context Protocol server that provides comprehensive access to Rust crate documentation,
//! trait implementations, and source code exploration.

use crate::doc_engine::DocEngine;
use anyhow::Result;
use rmcp::{
    handler::server::router::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::{
        CacheScope, CallToolResponse, CallToolResult, ErrorData, Implementation, ProtocolVersion,
        ServerCapabilities, ServerInfo,
    },
    service::RequestContext,
    tool, tool_router, RoleServer, ServerHandler,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{borrow::Cow, path::Path, sync::Arc};
use tokio::fs;

/// The complete MCP tool surface exposed to agents.
const DEFAULT_ADVERTISED_TOOLS: &[&str] = &["search", "read", "component_profile"];
static IMPORT_WORKERS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
    std::sync::OnceLock::new();

/// Sent once during MCP `initialize`. Encodes the per-target required-field
/// rules so the model has them in context even if it doesn't parse every
/// per-property description.
const DOCIIUM_INSTRUCTIONS: &str = "\
Dociium gives you read-only access to Rust, Python, and Node package documentation and source code. \
You have three tools: `search`, `read`, and `component_profile`. Each search/read tool's `target` field selects one variant; \
each variant has its own REQUIRED fields. Send exactly the fields the variant requires — extras are rejected.

## search
- target=crates         -> {target, query, [limit]}                search crates.io
- target=symbols        -> {target, package, query, [kinds], [limit], [version]}    search Rust symbols in a crate
- target=code           -> {target, package, query, [limit], [context_path]}        Python semantic search
- target=trait_impls    -> {target, package, trait_path, [version]}                  Rust types implementing a trait
- target=impls_for_type -> {target, package, type_path, [version]}                   Rust traits for a type

## read
- target=item_doc       -> {target, package, path, [version]}                       rustdoc for a Rust item
- target=source         -> {target, package, path, [language], [version], [context_lines], [context_path]}  source (rust default; language-only modes infer their language)
- target=implementation -> {target, package, path, [language], [context_path]}      Python/Node implementation (python default)
- target=imports        -> {target, package, language, import_line OR code_block, [version], [context_path]}
- target=class_methods  -> {target, package, path, [language], [include_private], [limit], [context_path]}
- target=class_method   -> {target, package, path, method, [language], [context_path]}
- target=crate_info     -> {target, package}                                         crate metadata
- target=cache_status   -> {target}                                                  cache counters and occupancy

## Common mistakes to avoid
- `search target=symbols` REQUIRES `package`. There is no default — supply the crate name.
- `read target=item_doc` REQUIRES both `package` and `path`.
- `read target=imports` REQUIRES `language` and exactly one of `import_line` or `code_block`.
- Python paths are RELATIVE TO PACKAGE ROOT: `sessions.py#Session`, NOT `requests/sessions.py#Session`.
- For Rust, paths use `::`: `tokio::sync::Mutex`.";

/// Configuration for selective tool enablement
#[expect(
    clippy::struct_excessive_bools,
    reason = "public configuration preserves independent language feature flags"
)]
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

/// Machine-readable capability declaration consumed by Mesurii Bench.
///
/// This is a description of the handlers that are available in the running
/// process, not an authorization list.  Bench uses it to make the runtime
/// self-describing while the agent remains free to select any advertised
/// language handler.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LanguageProfileManifest {
    pub profile: String,
    pub effective_mode: String,
    pub supported_languages: Vec<String>,
    pub indexing_handlers: Vec<String>,
    pub approval_required: bool,
}

/// The live, versioned capability contract exposed by the Archive component.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComponentProfile {
    pub schema: String,
    pub component: String,
    pub profile: String,
    pub ready: bool,
    pub gates: Vec<String>,
    pub effective_mode: String,
    pub supported_languages: Vec<String>,
    pub indexing_handlers: Vec<String>,
    pub approval_required: bool,
    /// Exact source revision supplied by the outer Mesurii launcher. This is
    /// attestation metadata, not an authorization gate for handlers.
    pub source_revision: Option<String>,
}

fn is_exact_source_revision(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the value mirrors independent command-line feature flags"
)]
pub struct ToolConfigFlags {
    pub rust_only: bool,
    pub python_only: bool,
    pub node_only: bool,
    pub no_rust: bool,
    pub no_python: bool,
    pub no_node: bool,
    pub no_cache: bool,
}

impl ToolConfig {
    /// Create a config with all tools enabled
    #[must_use]
    pub const fn all() -> Self {
        Self {
            rust_enabled: true,
            python_enabled: true,
            node_enabled: true,
            cache_enabled: true,
        }
    }

    /// The Mesurii Bench profile: every language and index handler is active.
    #[must_use]
    pub const fn bench() -> Self {
        Self::all()
    }

    /// Resolve the optional Bench language profile environment variable.
    ///
    /// An unset variable retains the historical all-language default.  The
    /// named single-language values are kept for backwards-compatible local
    /// deployments; `all` is the production Bench profile.
    ///
    /// # Errors
    /// Returns an error when `DOCIIUM_LANGUAGE_MODE` contains an unknown mode.
    pub fn from_environment() -> anyhow::Result<Self> {
        let Ok(raw) = std::env::var("DOCIIUM_LANGUAGE_MODE") else {
            return Ok(Self::all());
        };
        Self::from_mode(&raw)
    }

    fn from_mode(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "all" | "bench" => Ok(Self::bench()),
            "rust" | "rust-only" => Ok(Self::rust_only()),
            "python" | "python-only" => Ok(Self::python_only()),
            "node" | "node-only" | "nodejs" => Ok(Self::node_only()),
            other => Err(anyhow::anyhow!(
                "DOCIIUM_LANGUAGE_MODE must be one of all, rust, python, or node (got '{other}')"
            )),
        }
    }

    /// Return the effective mode name for a machine-readable Bench manifest.
    #[must_use]
    pub fn effective_mode(&self) -> String {
        match (self.rust_enabled, self.python_enabled, self.node_enabled) {
            (true, true, true) => "all".to_string(),
            (true, false, false) => "rust".to_string(),
            (false, true, false) => "python".to_string(),
            (false, false, true) => "node".to_string(),
            (rust, python, node) => {
                let mut enabled = Vec::new();
                if rust {
                    enabled.push("rust");
                }
                if python {
                    enabled.push("python");
                }
                if node {
                    enabled.push("node");
                }
                enabled.join(",")
            }
        }
    }

    /// Produce the runtime capability manifest expected by Bench.
    #[must_use]
    pub fn profile_manifest(&self) -> LanguageProfileManifest {
        let languages = [
            (self.rust_enabled, "rust"),
            (self.python_enabled, "python"),
            (self.node_enabled, "node"),
        ];
        let supported_languages = languages
            .into_iter()
            .filter(|(enabled, _)| *enabled)
            .map(|(_, name)| name.to_string())
            .collect();
        let indexing_handlers = [
            (self.rust_enabled, "rustdoc"),
            (self.python_enabled, "python-semantic"),
            (self.node_enabled, "node-source"),
        ]
        .into_iter()
        .filter(|(enabled, _)| *enabled)
        .map(|(_, name)| name.to_string())
        .collect();
        LanguageProfileManifest {
            profile: if self.effective_mode() == "all" {
                "mesurii-bench"
            } else {
                "dociium-language"
            }
            .to_string(),
            effective_mode: self.effective_mode(),
            supported_languages,
            indexing_handlers,
            approval_required: false,
        }
    }

    /// Build the versioned Archive component profile from this exact config.
    #[must_use]
    pub fn component_profile(&self) -> ComponentProfile {
        let manifest = self.profile_manifest();
        let source_revision = if manifest.profile == "mesurii-bench" {
            std::env::var("MESURII_DOCIIUM_SOURCE_REVISION").ok()
        } else {
            None
        };
        self.component_profile_with_source_revision(source_revision.as_deref())
    }

    fn component_profile_with_source_revision(
        &self,
        source_revision: Option<&str>,
    ) -> ComponentProfile {
        let manifest = self.profile_manifest();
        let is_bench = manifest.profile == "mesurii-bench";
        let source_revision = if is_bench {
            source_revision
                .filter(|value| is_exact_source_revision(value))
                .map(str::to_owned)
        } else {
            None
        };
        ComponentProfile {
            schema: "mesurii.component-profile.v1".to_string(),
            component: "archive".to_string(),
            profile: manifest.profile,
            ready: !manifest.supported_languages.is_empty()
                && (!is_bench || source_revision.is_some()),
            gates: if is_bench && source_revision.is_none() {
                vec!["source_revision".to_string()]
            } else {
                Vec::new()
            },
            effective_mode: manifest.effective_mode,
            supported_languages: manifest.supported_languages,
            indexing_handlers: manifest.indexing_handlers,
            approval_required: false,
            source_revision,
        }
    }

    /// Create a config with only Rust tools enabled
    #[must_use]
    pub const fn rust_only() -> Self {
        Self {
            rust_enabled: true,
            python_enabled: false,
            node_enabled: false,
            cache_enabled: false, // cache tools disabled by default in language-only modes
        }
    }

    /// Create a config with only Python tools enabled
    #[must_use]
    pub const fn python_only() -> Self {
        Self {
            rust_enabled: false,
            python_enabled: true,
            node_enabled: false,
            cache_enabled: false, // cache tools disabled by default in language-only modes
        }
    }

    /// Create a config with only Node.js tools enabled
    #[must_use]
    pub const fn node_only() -> Self {
        Self {
            rust_enabled: false,
            python_enabled: false,
            node_enabled: true,
            cache_enabled: false, // cache tools disabled by default in language-only modes
        }
    }

    /// Apply disablement flags to the config
    #[must_use]
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "mirrors the four independent CLI disable flags"
    )]
    pub const fn apply_disables(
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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.rust_enabled && !self.python_enabled && !self.node_enabled {
            return Err(anyhow::anyhow!(
                "At least one language tool category must be enabled"
            ));
        }
        Ok(())
    }

    #[expect(
        clippy::unused_self,
        reason = "keeps tool advertisement as part of the configuration API"
    )]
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

/// Resolve the effective tool configuration once for CLI, profile reporting,
/// and server construction.
///
/// Explicit `*-only` flags take precedence over the
/// environment. Legacy negative flags describe a complete language surface,
/// so they start from all languages even when a stale single-language env mode
/// is present; this prevents `--no-rust`-style deployments from collapsing to
/// an invalid empty configuration.
///
/// # Errors
/// Returns an error for conflicting flags, unknown environment modes, or an
/// empty resulting language surface.
pub fn resolve_tool_config(flags: ToolConfigFlags) -> anyhow::Result<ToolConfig> {
    let mode = std::env::var("DOCIIUM_LANGUAGE_MODE").ok();
    resolve_tool_config_with_mode(flags, mode.as_deref())
}

fn resolve_tool_config_with_mode(
    flags: ToolConfigFlags,
    mode: Option<&str>,
) -> anyhow::Result<ToolConfig> {
    let exclusive_count = [flags.rust_only, flags.python_only, flags.node_only]
        .into_iter()
        .filter(|enabled| *enabled)
        .count();
    if exclusive_count > 1 {
        return Err(anyhow::anyhow!(
            "Cannot use multiple --*-only flags simultaneously (use at most one of --rust-only, --python-only, --node-only)"
        ));
    }

    let has_negative_flags = flags.no_rust || flags.no_python || flags.no_node;
    let mut config = if flags.rust_only {
        ToolConfig::rust_only()
    } else if flags.python_only {
        ToolConfig::python_only()
    } else if flags.node_only {
        ToolConfig::node_only()
    } else if has_negative_flags {
        ToolConfig::all()
    } else if mode.is_some() {
        ToolConfig::from_mode(mode.unwrap_or_default())?
    } else {
        ToolConfig::all()
    };

    config = config.apply_disables(
        flags.no_rust,
        flags.no_python,
        flags.no_node,
        flags.no_cache,
    );
    config.validate()?;
    Ok(config)
}

#[derive(Debug, Clone)]
pub struct RustDocsMcpServer {
    engine: Arc<DocEngine>,
    tool_router: ToolRouter<Self>,
    config: ToolConfig,
}

impl RustDocsMcpServer {
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn new(cache_dir: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::new_with_config(cache_dir, ToolConfig::all()).await
    }

    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    pub async fn new_with_config(
        cache_dir: impl AsRef<std::path::Path>,
        config: ToolConfig,
    ) -> Result<Self> {
        let engine = Arc::new(DocEngine::new(cache_dir).await?);
        Ok(Self::from_engine_with_config(engine, config))
    }

    #[must_use]
    pub fn from_engine(engine: Arc<DocEngine>) -> Self {
        Self::from_engine_with_config(engine, ToolConfig::all())
    }

    #[must_use]
    pub fn from_engine_with_config(engine: Arc<DocEngine>, config: ToolConfig) -> Self {
        Self {
            engine,
            tool_router: Self::tool_router(),
            config,
        }
    }

    /// Return the live component profile derived from the server's resolved
    /// configuration, rather than reconstructing it from process environment.
    #[must_use]
    pub fn live_component_profile(&self) -> ComponentProfile {
        self.config.component_profile()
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
    const fn as_str(self) -> &'static str {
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
    const fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::Node => "node",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ImplementationLanguage {
    Python,
    Node,
}

impl ImplementationLanguage {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Node => "node",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PythonLanguage {
    Python,
}

impl PythonLanguage {
    #[expect(
        clippy::unused_self,
        reason = "the one-value language enum intentionally shares the enum conversion API"
    )]
    const fn as_str(self) -> &'static str {
        "python"
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum ImportInput {
    /// Resolve one import statement.
    Line {
        /// The single import line to resolve.
        import_line: String,
    },
    /// Resolve import statements found in a code block.
    Block {
        /// A code block containing one or more import lines.
        code_block: String,
    },
}

#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum ImportInputSchema {
    Line { import_line: String },
    Block { code_block: String },
}

impl JsonSchema for ImportInput {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ImportInput".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut schema = ImportInputSchema::json_schema(generator);
        if let Some(object) = schema.as_object_mut() {
            if let Some(alternatives) = object.remove("anyOf") {
                object.insert("oneOf".to_string(), alternatives);
            }
        }
        schema
    }
}

impl<'de> Deserialize<'de> for ImportInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ImportInputFields {
            target: Option<serde::de::IgnoredAny>,
            package: Option<serde::de::IgnoredAny>,
            language: Option<serde::de::IgnoredAny>,
            import_line: Option<String>,
            code_block: Option<String>,
            version: Option<serde::de::IgnoredAny>,
            context_path: Option<serde::de::IgnoredAny>,
        }

        let fields = ImportInputFields::deserialize(deserializer)?;
        let _ = (
            fields.target,
            fields.package,
            fields.language,
            fields.version,
            fields.context_path,
        );
        match (fields.import_line, fields.code_block) {
            (Some(import_line), None) => Ok(Self::Line { import_line }),
            (None, Some(code_block)) => Ok(Self::Block { code_block }),
            _ => Err(serde::de::Error::custom(
                "exactly one of import_line or code_block is required",
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "target", rename_all = "snake_case", deny_unknown_fields)]
pub enum SearchParams {
    /// Search Rust crates on crates.io. Example: `{"target":"crates","query":"async http"}`.
    Crates {
        /// crates.io search text, e.g. "async http".
        query: String,
        /// Maximum results; defaults to 10.
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Search Rust symbols by name inside a crate. Example: `{"target":"symbols","package":"tokio","query":"spawn"}`.
    Symbols {
        /// Crate name, e.g. "tokio".
        package: String,
        /// Symbol name substring, e.g. "spawn".
        query: String,
        /// Optional kind filters: fn, struct, trait, enum, method, type, const, macro, mod.
        kinds: Option<Vec<String>>,
        /// Maximum results; defaults to 20.
        #[serde(default)]
        limit: Option<u32>,
        /// Optional crate version, e.g. "1.40.0".
        version: Option<String>,
    },
    /// Semantic code search inside a Python package. Example: `{"target":"code","package":"requests","query":"send http post with json"}`.
    Code {
        /// Python package name as installed, e.g. "requests".
        package: String,
        /// Natural-language intent, e.g. "send http post with json".
        query: String,
        /// Maximum results; defaults to 10, max 50.
        #[serde(default)]
        limit: Option<u32>,
        /// Optional project root so Dociium can resolve the project's virtualenv or Node workspace.
        context_path: Option<String>,
    },
    /// List Rust types implementing a trait. Example: `{"target":"trait_impls","package":"serde","trait_path":"Serialize"}`.
    TraitImpls {
        /// Crate name, e.g. "serde".
        package: String,
        /// Fully-qualified trait path, e.g. "`std::fmt::Display`" or "`serde::Serialize`".
        trait_path: String,
        /// Optional crate version.
        version: Option<String>,
    },
    /// List Rust traits implemented by a type. Example: `{"target":"impls_for_type","package":"tokio","type_path":"Mutex"}`.
    ImplsForType {
        /// Crate name, e.g. "tokio".
        package: String,
        /// Fully-qualified type path, e.g. "Vec" or "`tokio::sync::Mutex`".
        type_path: String,
        /// Optional crate version.
        version: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "target", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReadParams {
    /// Read rustdoc for a Rust item. Example: `{"target":"item_doc","package":"serde","path":"Serialize"}`.
    ItemDoc {
        /// Crate name, e.g. "serde".
        package: String,
        /// Rust item path, e.g. "Serialize" or "`tokio::sync::Mutex`".
        path: String,
        /// Optional crate version.
        version: Option<String>,
    },
    /// Read source code for a known item. Example: `{"target":"source","package":"tokio","path":"sync::Mutex::new","language":"rust"}`.
    Source {
        /// Package or crate name, e.g. "tokio" or "requests".
        package: String,
        /// Item path. For `language=rust` use a Rust item path like "`sync::Mutex::new`"; for `language=python` or `language=node` use `file.py#ClassName`.
        path: String,
        /// Language of the package: rust (default), python, or node.
        #[serde(default)]
        language: Option<ReadLanguage>,
        /// Backward-compatible alias emitted by some tool-calling models.
        ///
        /// When both fields are present, the canonical `language` field takes
        /// precedence.
        #[serde(default)]
        path_language: Option<ReadLanguage>,
        /// Optional crate version (Rust only).
        version: Option<String>,
        /// Context lines around the snippet (Rust only); defaults to 5, max 100.
        #[serde(default)]
        context_lines: Option<u32>,
        /// Optional project root for Python/Node package resolution.
        context_path: Option<String>,
    },
    /// Read a Python or Node implementation by path. Example: `{"target":"implementation","package":"requests","path":"sessions.py#Session"}`.
    Implementation {
        /// Package name, e.g. "requests" or "express".
        package: String,
        /// Path within the package, format `file.py#ClassOrFunction`. Path is RELATIVE TO PACKAGE ROOT (no package prefix).
        path: String,
        /// Language: python (default) or node.
        #[serde(default)]
        language: Option<ImplementationLanguage>,
        /// Backward-compatible alias emitted by some tool-calling models.
        #[serde(default)]
        path_language: Option<ImplementationLanguage>,
        /// Optional project root for virtualenv or monorepo resolution.
        context_path: Option<String>,
    },
    /// Resolve a Rust/Python/Node import statement to source locations. Example: `{"target":"imports","language":"python","package":"requests","import_line":"from requests import Session"}`.
    Imports {
        /// Package name, e.g. "requests".
        package: String,
        /// Language: rust, python, or node. REQUIRED.
        language: ReadLanguage,
        /// Exactly one import input form.
        #[serde(flatten)]
        input: ImportInput,
        /// Optional Rust crate version.
        version: Option<String>,
        /// Optional project root for virtualenv resolution.
        context_path: Option<String>,
    },
    /// List methods of a Python class. Example: `{"target":"class_methods","package":"flask","path":"app.py#Flask"}`.
    ClassMethods {
        /// Python package name, e.g. "flask".
        package: String,
        /// Path within the package, format `file.py#ClassName`. RELATIVE TO PACKAGE ROOT.
        path: String,
        /// Language: python (default).
        #[serde(default)]
        language: Option<PythonLanguage>,
        /// Include methods starting with underscore.
        include_private: Option<bool>,
        /// Max methods to return (default 10). The model can override to fetch more.
        #[serde(default)]
        limit: Option<u32>,
        /// Optional project root for virtualenv resolution.
        context_path: Option<String>,
    },
    /// Read a single Python class method. Example: `{"target":"class_method","package":"requests","path":"sessions.py#Session","method":"get"}`.
    ClassMethod {
        /// Python package name, e.g. "requests".
        package: String,
        /// Path within the package, format `file.py#ClassName`. RELATIVE TO PACKAGE ROOT.
        path: String,
        /// Method name to retrieve, e.g. "get".
        method: String,
        /// Language: python (default).
        #[serde(default)]
        language: Option<PythonLanguage>,
        /// Optional project root for virtualenv resolution.
        context_path: Option<String>,
    },
    /// Read crate metadata from crates.io. Example: `{"target":"crate_info","package":"serde"}`.
    CrateInfo {
        /// Crate name.
        package: String,
    },
    /// Read cache counters and occupancy without mutating cache state. Example: `{"target":"cache_status"}`.
    CacheStatus,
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
    /// Item path relative to package root: "`path/to/file#item_name`".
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
    /// Max methods to return (default 10, max 100)
    #[serde(default)]
    pub limit: Option<u32>,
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
    crate::doc_engine::finder::validate_rust_crate_name(name)
        .map_err(|e| ErrorData::invalid_params(e.to_string(), None))
}

fn validate_crate_version(version: Option<&str>) -> Result<(), ErrorData> {
    if let Some(version) = version {
        // `latest` is a supported moving request alias at the MCP boundary.
        // DocEngine resolves it to an exact registry version before any cache
        // lookup; the lower-level exact-version validator must remain strict.
        if version.eq_ignore_ascii_case("latest") {
            return Ok(());
        }
        crate::doc_engine::finder::validate_rust_version(version)
            .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
    }
    Ok(())
}

fn validate_package_name(language: &str, package_name: &str) -> Result<(), ErrorData> {
    let result = match language.trim().to_ascii_lowercase().as_str() {
        "rust" => crate::doc_engine::finder::validate_rust_crate_name(package_name),
        "python" => crate::doc_engine::finder::validate_python_package_name(package_name),
        "node" | "javascript" | "typescript" => {
            crate::doc_engine::finder::validate_node_package_name(package_name)
        }
        other => {
            return Err(ErrorData::invalid_params(
                format!("Unsupported language '{other}'"),
                None,
            ));
        }
    };
    result.map_err(|e| ErrorData::invalid_params(e.to_string(), None))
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

/// Validates Python/Node.js `item_path` to ensure it doesn't include the package name prefix
fn validate_python_item_path(item_path: &str, package_name: &str) -> Result<(), ErrorData> {
    // Check if the path starts with the package name followed by a path separator
    let normalized_package = package_name.trim().to_lowercase().replace(['-', '_'], "");

    if let Some(hash_pos) = item_path.find('#') {
        let (file_path, fragment) = item_path
            .split_at_checked(hash_pos)
            .ok_or_else(|| ErrorData::invalid_params("Invalid item path byte boundary", None))?;
        let path_parts: Vec<&str> = file_path.split('/').collect();

        if let Some(first) = path_parts.first() {
            let first_part = first.to_lowercase().replace(['-', '_'], "");

            // Check if first part matches package name
            if first_part == normalized_package {
                // Suggest the correct path
                let suggested_path = if path_parts.len() > 1 {
                    format!(
                        "{}{}",
                        path_parts.get(1..).unwrap_or_default().join("/"),
                        fragment
                    )
                } else {
                    fragment.to_string()
                };

                return Err(ErrorData::invalid_params(
                    format!(
                        "item_path should not include the package name '{package_name}' as a prefix. \
                         The path is relative to the package root. \
                         Try using '{suggested_path}' instead of '{item_path}'"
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

fn infer_source_language(config: &ToolConfig) -> ReadLanguage {
    let enabled_count = [
        config.rust_enabled,
        config.python_enabled,
        config.node_enabled,
    ]
    .into_iter()
    .filter(|enabled| *enabled)
    .count();

    if enabled_count == 1 {
        if config.python_enabled {
            return ReadLanguage::Python;
        }
        if config.node_enabled {
            return ReadLanguage::Node;
        }
        return ReadLanguage::Rust;
    }

    ReadLanguage::Rust
}

fn normalize_python_source_path(package: &str, path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty()
        || trimmed.contains('#')
        || Path::new(trimmed)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("py"))
    {
        return None;
    }

    let package_prefix = format!("{}.", package.trim());
    let relative = trimmed.strip_prefix(&package_prefix).unwrap_or(trimmed);
    let (module_path, item_name) = relative.rsplit_once('.')?;
    if module_path.is_empty() || item_name.is_empty() {
        return None;
    }

    let relative_path = format!("{}.py", module_path.replace('.', "/"));
    Some(format!("{relative_path}#{item_name}"))
}

fn target_is_enabled(tool_name: &str, target: &str, config: &ToolConfig) -> bool {
    match (tool_name, target) {
        ("search", "crates" | "symbols" | "trait_impls" | "impls_for_type")
        | ("read", "item_doc" | "crate_info") => config.rust_enabled,
        ("search", "code") | ("read", "class_methods" | "class_method") => config.python_enabled,
        ("read", "implementation") => config.python_enabled || config.node_enabled,
        ("read", "cache_status") => config.cache_enabled,
        ("read", "source" | "imports") => {
            config.rust_enabled || config.python_enabled || config.node_enabled
        }
        _ => false,
    }
}

fn retain_enabled_enum_values(
    schema: &mut serde_json::Map<String, serde_json::Value>,
    definition_name: &str,
    enabled: impl Fn(&str) -> bool,
) {
    for definitions_key in ["$defs", "definitions"] {
        let Some(definition) = schema
            .get_mut(definitions_key)
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|definitions| definitions.get_mut(definition_name))
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        if let Some(values) = definition
            .get_mut("enum")
            .and_then(serde_json::Value::as_array_mut)
        {
            values.retain(|value| value.as_str().is_some_and(&enabled));
        }
    }
}

fn tool_for_config(mut tool: rmcp::model::Tool, config: &ToolConfig) -> rmcp::model::Tool {
    let mut schema = (*tool.input_schema).clone();
    if let Some(branches) = schema
        .get_mut("oneOf")
        .and_then(serde_json::Value::as_array_mut)
    {
        branches.retain(|branch| {
            branch
                .pointer("/properties/target/const")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|target| target_is_enabled(tool.name.as_ref(), target, config))
        });
    }

    retain_enabled_enum_values(&mut schema, "ReadLanguage", |language| {
        config.allows_language(language)
    });
    retain_enabled_enum_values(&mut schema, "ImplementationLanguage", |language| {
        matches!(language, "python" if config.python_enabled)
            || matches!(language, "node" if config.node_enabled)
    });
    tool.input_schema = Arc::new(schema);

    if tool.name == "read" && !config.rust_enabled {
        let enabled_languages = [
            config.python_enabled.then_some("Python"),
            config.node_enabled.then_some("Node"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("/");
        let existing = tool.description.as_deref().unwrap_or_default();
        tool.description = Some(Cow::Owned(format!(
            "{enabled_languages}-only runtime: Rust targets item_doc and crate_info are unavailable. \
             For Python, use target=source or target=implementation with a package-relative \
             file.py#Symbol path. {existing}"
        )));
    }

    tool
}

fn mcp_tagged_union_schema<T: JsonSchema>() -> Arc<serde_json::Map<String, serde_json::Value>> {
    let mut schema = match serde_json::to_value(schemars::schema_for!(T)) {
        Ok(serde_json::Value::Object(schema)) => schema,
        Ok(_) | Err(_) => serde_json::Map::new(),
    };
    schema.insert(
        "type".to_string(),
        serde_json::Value::String("object".to_string()),
    );
    schema.remove("title");
    schema.remove("description");
    Arc::new(schema)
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

    /// Return the live Archive component profile for Bench attestation.
    #[tool(
        description = "Return the live Mesurii Archive component profile. This takes no arguments and reports the exact capabilities of this running server."
    )]
    pub async fn component_profile(&self) -> Result<CallToolResult, ErrorData> {
        to_tool_result(&self.live_component_profile(), "component profile")
    }

    /// Search documentation/code across languages.
    #[tool(
        input_schema = mcp_tagged_union_schema::<SearchParams>(),
        description = "Search documentation and code. Python semantic search requires target='code', package='<installed package>', and query='<intent>'; never omit package. Other targets: crates (Rust discovery), symbols (Rust items within package), trait_impls, and impls_for_type. Node packages are read-only; use read for known Node paths. Keep limit small for focused searches."
    )]
    pub async fn search(
        &self,
        params: Parameters<SearchParams>,
    ) -> Result<CallToolResult, ErrorData> {
        match params.0 {
            SearchParams::Crates { query, limit } => {
                self.search_crates(Parameters(SearchCratesParams { query, limit }))
                    .await
            }
            SearchParams::Symbols {
                package,
                query,
                kinds,
                limit,
                version,
            } => {
                self.search_symbols(Parameters(SearchSymbolsParams {
                    crate_name: package,
                    query,
                    kinds,
                    limit,
                    version,
                }))
                .await
            }
            SearchParams::Code {
                package,
                query,
                limit,
                context_path,
            } => {
                self.semantic_search(Parameters(SemanticSearchParams {
                    language: SearchLanguage::Python.as_str().to_string(),
                    package_name: package,
                    query,
                    limit,
                    context_path,
                }))
                .await
            }
            SearchParams::TraitImpls {
                package,
                trait_path,
                version,
            } => {
                self.list_trait_impls(Parameters(ListTraitImplsParams {
                    crate_name: package,
                    trait_path,
                    version,
                }))
                .await
            }
            SearchParams::ImplsForType {
                package,
                type_path,
                version,
            } => {
                self.list_impls_for_type(Parameters(ListImplsForTypeParams {
                    crate_name: package,
                    type_path,
                    version,
                }))
                .await
            }
        }
    }

    /// Fetch documentation/source or resolve a specific item.
    #[tool(
        input_schema = mcp_tagged_union_schema::<ReadParams>(),
        description = "Read a known documentation, source, or operational status target. Pick the variant that matches your intent — each branch declares its own required fields, so the schema tells you exactly what to send. Targets: item_doc (Rust docs for an item), source (Rust source or Python/Node implementation), implementation (Python/Node source for a known item), imports (resolve use/import/from statements), class_methods (list Python class methods), class_method (read one Python method), crate_info (Rust crate metadata), cache_status (read-only cache counters and occupancy)."
    )]
    pub async fn read(&self, params: Parameters<ReadParams>) -> Result<CallToolResult, ErrorData> {
        match params.0 {
            ReadParams::ItemDoc {
                package,
                path,
                version,
            } => {
                self.get_item_doc(Parameters(GetItemDocParams {
                    crate_name: package,
                    path,
                    version,
                }))
                .await
            }
            ReadParams::Source {
                package,
                path,
                language,
                path_language,
                version,
                context_lines,
                context_path,
            } => {
                let language = language
                    .or(path_language)
                    .unwrap_or_else(|| infer_source_language(&self.config));
                self.ensure_language_enabled(language.as_str())?;
                match language {
                    ReadLanguage::Python | ReadLanguage::Node => {
                        if version.is_some() {
                            return Err(ErrorData::invalid_params(
                                "version is supported for Rust source reads only",
                                None,
                            ));
                        }
                        let implementation_path = if language == ReadLanguage::Python {
                            normalize_python_source_path(&package, &path)
                                .unwrap_or_else(|| path.clone())
                        } else {
                            path.clone()
                        };

                        if implementation_path.contains('#') {
                            self.get_implementation(Parameters(GetImplementationParams {
                                language: language.as_str().to_string(),
                                package_name: package.clone(),
                                item_path: implementation_path,
                                context_path: context_path.clone(),
                            }))
                            .await
                        } else {
                            validate_package_name(language.as_str(), &package)?;
                            let context = self.engine.resolve_context_dir(context_path.as_deref());
                            let package_root = match language {
                                ReadLanguage::Python => crate::doc_engine::finder::
                                    find_python_package_path_with_context(&package, Some(&context)),
                                ReadLanguage::Node => crate::doc_engine::finder::
                                    find_node_package_path(&package, &context),
                                ReadLanguage::Rust => Err(anyhow::anyhow!(
                                    "Rust source reads do not use local package resolution"
                                )),
                            }
                            .map_err(|e| {
                                ErrorData::internal_error(
                                    format!("Failed to find package '{package}': {e}"),
                                    None,
                                )
                            })?;
                            let file_path = crate::doc_engine::finder::resolve_package_file(
                                &package_root,
                                &path,
                            )
                            .map_err(|e| {
                                ErrorData::invalid_params(
                                    format!("Invalid source path '{path}': {e}"),
                                    None,
                                )
                            })?;
                            crate::doc_engine::finder::ensure_source_file_size(&file_path)
                                .map_err(|e| ErrorData::invalid_params(e.to_string(), None))?;
                            let source = fs::read_to_string(&file_path).await.map_err(|e| {
                                ErrorData::internal_error(
                                    format!(
                                        "Failed to read source file '{}': {e}",
                                        file_path.display()
                                    ),
                                    None,
                                )
                            })?;
                            to_tool_result(
                                &json!({
                                    "file": path,
                                    "package": package,
                                    "language": language.as_str(),
                                    "source": source,
                                    "lines": source.lines().count(),
                                }),
                                "source file",
                            )
                        }
                    }
                    ReadLanguage::Rust => {
                        self.source_snippet(Parameters(SourceSnippetParams {
                            crate_name: package,
                            item_path: path,
                            context_lines,
                            version,
                        }))
                        .await
                    }
                }
            }
            ReadParams::Implementation {
                package,
                path,
                language,
                path_language,
                context_path,
            } => {
                let language = language
                    .or(path_language)
                    .unwrap_or(ImplementationLanguage::Python);
                let path = if language == ImplementationLanguage::Python {
                    normalize_python_source_path(&package, &path).unwrap_or(path)
                } else {
                    path
                };
                self.get_implementation(Parameters(GetImplementationParams {
                    language: language.as_str().to_string(),
                    package_name: package,
                    item_path: path,
                    context_path,
                }))
                .await
            }
            ReadParams::Imports {
                package,
                language,
                input,
                version,
                context_path,
            } => {
                let (import_line, code_block) = match input {
                    ImportInput::Line { import_line } => (Some(import_line), None),
                    ImportInput::Block { code_block } => (None, Some(code_block)),
                };
                self.resolve_imports(Parameters(
                    crate::doc_engine::types::ImportResolutionParams {
                        language: language.as_str().to_string(),
                        package,
                        version,
                        import_line,
                        code_block,
                        context_path,
                    },
                ))
                .await
            }
            ReadParams::ClassMethods {
                package,
                path,
                language,
                include_private,
                limit,
                context_path,
            } => {
                self.list_class_methods(Parameters(ListClassMethodsParams {
                    language: language
                        .unwrap_or(PythonLanguage::Python)
                        .as_str()
                        .to_string(),
                    package_name: package,
                    item_path: path,
                    include_private,
                    include_inherited: None,
                    limit,
                    context_path,
                }))
                .await
            }
            ReadParams::ClassMethod {
                package,
                path,
                method,
                language,
                context_path,
            } => {
                self.get_class_method(Parameters(GetClassMethodParams {
                    language: language
                        .unwrap_or(PythonLanguage::Python)
                        .as_str()
                        .to_string(),
                    package_name: package,
                    item_path: path,
                    method_name: method,
                    context_path,
                }))
                .await
            }
            ReadParams::CrateInfo { package } => {
                self.crate_info(Parameters(CrateInfoParams { name: package }))
                    .await
            }
            ReadParams::CacheStatus => {
                let stats = self.engine.get_cache_stats().await.map_err(|e| {
                    ErrorData::internal_error(format!("Failed to retrieve cache status: {e}"), None)
                })?;
                to_tool_result(&stats, "cache status")
            }
        }
    }
}

impl RustDocsMcpServer {
    /// Search for crates on crates.io
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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

        let search_limit = limit.unwrap_or(10);
        if search_limit == 0 || search_limit > 100 {
            return Err(ErrorData::invalid_params(
                "Search limit must be between 1 and 100",
                None,
            ));
        }

        let results = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.engine.search_crates(&query, search_limit),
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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
        validate_crate_version(version.as_deref())?;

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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
        validate_crate_version(version.as_deref())?;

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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
        validate_crate_version(version.as_deref())?;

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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
        validate_crate_version(version.as_deref())?;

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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
        let engine_language = match lang_lower.as_str() {
            "node" | "nodejs" | "javascript" | "typescript" => "node",
            "python" => "python",
            "rust" => "rust",
            other => {
                return Err(ErrorData::invalid_params(
                    format!("Unsupported language '{other}'"),
                    None,
                ));
            }
        };
        self.ensure_language_enabled(engine_language)?;
        validate_package_name(engine_language, &package_name)?;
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
                engine_language,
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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
    #[expect(
        clippy::too_many_lines,
        reason = "request validation and bounded worker orchestration form one handler boundary"
    )]
    pub async fn resolve_imports(
        &self,
        params: Parameters<crate::doc_engine::types::ImportResolutionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut p = params.0;
        p.language = match p.language.trim().to_ascii_lowercase().as_str() {
            "node" | "nodejs" | "javascript" | "typescript" => "node".to_string(),
            "python" => "python".to_string(),
            "rust" => "rust".to_string(),
            other => {
                return Err(ErrorData::invalid_params(
                    format!("Unsupported language '{other}'"),
                    None,
                ));
            }
        };
        self.ensure_language_enabled(&p.language)?;

        // Basic validation
        validate_package_name(&p.language, &p.package)?;
        if p.import_line.is_some() == p.code_block.is_some() {
            return Err(ErrorData::invalid_params(
                "Exactly one of import_line or code_block must be provided",
                None,
            ));
        }
        let input = p
            .import_line
            .as_deref()
            .or(p.code_block.as_deref())
            .ok_or_else(|| {
                ErrorData::invalid_params("Exactly one import input must be provided", None)
            })?;
        if input.len() > crate::doc_engine::types::MAX_IMPORT_INPUT_BYTES {
            return Err(ErrorData::invalid_params(
                format!(
                    "Import input exceeds the {} KiB limit",
                    crate::doc_engine::types::MAX_IMPORT_INPUT_BYTES / 1024
                ),
                None,
            ));
        }
        let line_count = input.lines().count();
        if line_count > crate::doc_engine::types::MAX_IMPORT_LINES {
            return Err(ErrorData::invalid_params(
                format!(
                    "Import input exceeds the {}-line limit",
                    crate::doc_engine::types::MAX_IMPORT_LINES
                ),
                None,
            ));
        }
        if p.import_line.is_some() && line_count > 1 {
            return Err(ErrorData::invalid_params(
                "import_line must contain exactly one line",
                None,
            ));
        }
        let estimated_work_items =
            line_count.saturating_add(input.bytes().filter(|byte| *byte == b',').count());
        if estimated_work_items > crate::doc_engine::types::MAX_IMPORT_WORK_ITEMS {
            return Err(ErrorData::invalid_params(
                format!(
                    "Import input exceeds the {}-item processing limit",
                    crate::doc_engine::types::MAX_IMPORT_WORK_ITEMS
                ),
                None,
            ));
        }
        if p.language.eq_ignore_ascii_case("rust") {
            validate_crate_version(p.version.as_deref())?;
        } else if p.version.is_some() {
            return Err(ErrorData::invalid_params(
                "version is supported for Rust imports only",
                None,
            ));
        }

        let package = p.package.clone();
        let engine = Arc::clone(&self.engine);
        let workers =
            Arc::clone(IMPORT_WORKERS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4))));
        let permit = workers.try_acquire_owned().map_err(|_| {
            ErrorData::internal_error("Import resolver is busy; retry shortly".to_string(), None)
        })?;
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            engine.resolve_imports_sync_with_cancel(&p, Some(&worker_cancelled))
        });
        let Ok(joined) = tokio::time::timeout(std::time::Duration::from_secs(30), task).await
        else {
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(ErrorData::internal_error(
                "Timeout resolving imports (exceeded 30s)".to_string(),
                None,
            ));
        };
        let response = joined
            .map_err(|e| {
                ErrorData::internal_error(
                    format!("Import resolution worker failed: {e}"),
                    None,
                )
            })?
            .map_err(|e| {
                ErrorData::internal_error(format!("Failed to resolve imports for package '{package}': {e}. Ensure the package is installed and the import statement is valid."), None)
            })?;

        to_tool_result(&response, "import resolution results")
    }

    /// Search for symbols within a crate
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
        validate_crate_version(version.as_deref())?;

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
        if search_limit == 0 || search_limit > 100 {
            return Err(ErrorData::invalid_params(
                "Search limit must be between 1 and 100",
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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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

        validate_package_name("python", &package_name)?;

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
                usize::try_from(search_limit).unwrap_or(usize::MAX),
                context_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            ),
        )
        .await
        .map_err(|_| {
            ErrorData::internal_error(
                format!(
                    "Timeout performing semantic search in package '{package_name}' for query '{query}'"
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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
            include_inherited,
            limit,
            context_path,
        } = params.0;

        if language.trim().to_lowercase() != "python" {
            return Err(ErrorData::invalid_params(
                "Currently only 'python' is supported",
                None,
            ));
        }
        validate_package_name("python", &package_name)?;

        // Validate that item_path doesn't include package name prefix
        validate_python_item_path(&item_path, &package_name)?;

        let (relative_path, class_name) = parse_python_item_path(&item_path)?;

        let context = self.engine.resolve_context_dir(context_path.as_deref());

        if limit.is_some_and(|value| value == 0 || value > 100) {
            return Err(ErrorData::invalid_params(
                "limit must be between 1 and 100",
                None,
            ));
        }
        let listing = self
            .engine
            .python_processor
            .list_class_methods(
                &package_name,
                &context,
                relative_path,
                class_name,
                include_private.unwrap_or(false),
                include_inherited.unwrap_or(false),
            )
            .await
            .map_err(|e| {
                ErrorData::internal_error(format!("Failed to list methods for class '{class_name}' in '{package_name}': {e}. Verify the class exists at '{relative_path}'."), None)
            })?;

        let mut methods = listing.methods;
        let total = methods.len();
        let cap = usize::try_from(limit.unwrap_or(10)).unwrap_or(usize::MAX);
        methods.truncate(cap);

        let result = json!({
            "total": total,
            "showing": methods.len(),
            "include_inherited": include_inherited.unwrap_or(false),
            "unresolved_bases": listing.unresolved_bases,
            "methods": methods,
        });

        to_tool_result(&result, "class methods")
    }

    /// Get a specific method from a class
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
        validate_package_name("python", &package_name)?;

        // Validate that item_path doesn't include package name prefix
        validate_python_item_path(&item_path, &package_name)?;

        let (relative_path, class_name) = parse_python_item_path(&item_path)?;

        let context = self.engine.resolve_context_dir(context_path.as_deref());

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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
        validate_package_name("python", &package_name)?;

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

        let context = self.engine.resolve_context_dir(context_path.as_deref());

        let search_limit = usize::try_from(limit.unwrap_or(10)).unwrap_or(usize::MAX);
        if search_limit == 0 || search_limit > 100 {
            return Err(ErrorData::invalid_params(
                "limit must be between 1 and 100",
                None,
            ));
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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
    ///
    /// # Errors
    /// Returns an error when the operation cannot be completed.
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
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2026_07_28)
            .with_server_info(
                Implementation::new("dociium", env!("CARGO_PKG_VERSION"))
                    .with_title("Dociium Docs MCP")
                    .with_website_url("https://github.com/labiium/dociium"),
            )
            .with_instructions(DOCIIUM_INSTRUCTIONS)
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
            .map(|tool| tool_for_config(tool, &self.config))
            .collect();

        Ok(rmcp::model::ListToolsResult::with_all_items(filtered_tools)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Public))
    }

    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        use rmcp::handler::server::tool::ToolCallContext;

        let tool_context = ToolCallContext::new(self, request, context);
        self.tool_router.call(tool_context).await
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        reason = "test assertions intentionally fail fast"
    )]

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
    fn resolver_negative_flags_select_remaining_languages_even_with_single_mode() {
        let config = resolve_tool_config_with_mode(
            ToolConfigFlags {
                no_rust: true,
                ..ToolConfigFlags::default()
            },
            Some("rust"),
        )
        .unwrap();
        assert!(!config.rust_enabled);
        assert!(config.python_enabled);
        assert!(config.node_enabled);
    }

    #[test]
    fn resolver_only_flags_have_precedence_over_environment_mode() {
        let config = resolve_tool_config_with_mode(
            ToolConfigFlags {
                node_only: true,
                ..ToolConfigFlags::default()
            },
            Some("python"),
        )
        .unwrap();
        assert_eq!(config.effective_mode(), "node");
    }

    #[test]
    fn resolver_cache_disable_preserves_environment_language_mode() {
        let config = resolve_tool_config_with_mode(
            ToolConfigFlags {
                no_cache: true,
                ..ToolConfigFlags::default()
            },
            Some("python"),
        )
        .unwrap();
        assert_eq!(config.effective_mode(), "python");
        assert!(!config.cache_enabled);
    }

    #[tokio::test]
    async fn live_component_profile_is_derived_from_server_config() {
        let temp = tempfile::tempdir().unwrap();
        let engine = Arc::new(DocEngine::new(temp.path()).await.unwrap());
        let server = RustDocsMcpServer::from_engine_with_config(engine, ToolConfig::python_only());
        let profile = server.live_component_profile();
        assert_eq!(profile.schema, "mesurii.component-profile.v1");
        assert_eq!(profile.component, "archive");
        assert_eq!(profile.profile, "dociium-language");
        assert_eq!(profile.effective_mode, "python");
        assert_eq!(profile.supported_languages, vec!["python"]);
        assert_eq!(profile.indexing_handlers, vec!["python-semantic"]);
        assert!(profile.ready);
        assert!(profile.gates.is_empty());
        assert!(!profile.approval_required);

        let response = server.component_profile().await.unwrap();
        assert_eq!(response.structured_content.unwrap()["component"], "archive");
    }

    #[test]
    fn bench_profile_declares_all_handlers_without_approval_gate() {
        let manifest = ToolConfig::bench().profile_manifest();
        assert_eq!(manifest.profile, "mesurii-bench");
        assert_eq!(manifest.effective_mode, "all");
        assert_eq!(manifest.supported_languages, vec!["rust", "python", "node"]);
        assert_eq!(
            manifest.indexing_handlers,
            vec!["rustdoc", "python-semantic", "node-source"]
        );
        assert!(!manifest.approval_required);
    }

    #[test]
    fn bench_component_profile_publishes_exact_source_revision() {
        let profile = ToolConfig::bench().component_profile_with_source_revision(Some(
            "0123456789abcdef0123456789abcdef01234567",
        ));
        assert!(profile.ready);
        assert!(profile.gates.is_empty());
        assert_eq!(
            profile.source_revision.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
    }

    #[test]
    fn bench_component_profile_fails_closed_without_exact_source_revision() {
        for revision in [
            None,
            Some("not-a-revision"),
            Some("0123456789abcdef0123456789abcdef012345678"),
        ] {
            let profile = ToolConfig::bench().component_profile_with_source_revision(revision);
            assert!(!profile.ready);
            assert_eq!(profile.gates, vec!["source_revision"]);
            assert_eq!(profile.source_revision, None);
        }
    }

    #[test]
    fn standard_component_profile_keeps_source_revision_optional() {
        let profile = ToolConfig::python_only().component_profile_with_source_revision(None);
        assert!(profile.ready);
        assert!(profile.gates.is_empty());
        assert_eq!(profile.source_revision, None);
    }

    #[test]
    fn effective_mode_reflects_legacy_single_language_profiles() {
        assert_eq!(ToolConfig::rust_only().effective_mode(), "rust");
        assert_eq!(ToolConfig::python_only().effective_mode(), "python");
        assert_eq!(ToolConfig::node_only().effective_mode(), "node");
        assert_eq!(
            ToolConfig::python_only().profile_manifest().profile,
            "dociium-language"
        );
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
            "component_profile",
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

        assert_eq!(count(ToolConfig::all()), 3);
        assert_eq!(count(ToolConfig::rust_only()), 3);
        assert_eq!(count(ToolConfig::python_only()), 3);
        assert_eq!(count(ToolConfig::node_only()), 3);
    }

    #[test]
    fn test_registered_mcp_router_contains_search_read_and_component_profile() {
        let tools = RustDocsMcpServer::tool_router().list_all();
        assert!(tools.iter().all(|tool| {
            tool.input_schema
                .get("type")
                .and_then(serde_json::Value::as_str)
                == Some("object")
        }));
        let names = tools
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect::<Vec<_>>();
        assert!(names.contains(&"search"));
        assert!(names.contains(&"read"));
        assert!(names.contains(&"component_profile"));
        let mut names: Vec<String> = tools
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();

        assert_eq!(names, ["component_profile", "read", "search"]);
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
        assert!(read_schema.contains("cache_status"));
        assert!(!read_schema.contains("source_snippet"));
        assert!(!read_schema.contains("resolve_imports"));
    }

    #[test]
    fn test_search_schema_is_oneof_discriminated_union() {
        let schema = schemars::schema_for!(SearchParams);
        let value = serde_json::to_value(&schema).unwrap();
        let branches = value
            .get("oneOf")
            .and_then(|v| v.as_array())
            .expect("search schema must be a top-level oneOf discriminated union");

        let mut discriminators: Vec<String> = branches
            .iter()
            .map(|branch| {
                branch
                    .pointer("/properties/target/const")
                    .and_then(|v| v.as_str())
                    .map(std::string::ToString::to_string)
                    .expect("each branch must declare a target const discriminator")
            })
            .collect();
        discriminators.sort();

        assert_eq!(
            discriminators,
            vec![
                "code".to_string(),
                "crates".to_string(),
                "impls_for_type".to_string(),
                "symbols".to_string(),
                "trait_impls".to_string(),
            ]
        );
    }

    #[test]
    fn test_read_schema_is_oneof_discriminated_union() {
        let schema = schemars::schema_for!(ReadParams);
        let value = serde_json::to_value(&schema).unwrap();
        let branches = value
            .get("oneOf")
            .and_then(|v| v.as_array())
            .expect("read schema must be a top-level oneOf discriminated union");

        let mut discriminators: Vec<String> = branches
            .iter()
            .map(|branch| {
                branch
                    .pointer("/properties/target/const")
                    .and_then(|v| v.as_str())
                    .map(std::string::ToString::to_string)
                    .expect("each branch must declare a target const discriminator")
            })
            .collect();
        discriminators.sort();

        assert_eq!(
            discriminators,
            vec![
                "cache_status".to_string(),
                "class_method".to_string(),
                "class_methods".to_string(),
                "crate_info".to_string(),
                "implementation".to_string(),
                "imports".to_string(),
                "item_doc".to_string(),
                "source".to_string(),
            ]
        );
    }

    fn advertised_targets(tool: &rmcp::model::Tool) -> Vec<String> {
        let mut targets = tool
            .input_schema
            .get("oneOf")
            .and_then(|value| value.as_array())
            .expect("tool schema must be a discriminated union")
            .iter()
            .filter_map(|branch| {
                branch
                    .pointer("/properties/target/const")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            })
            .collect::<Vec<_>>();
        targets.sort();
        targets
    }

    fn configured_tool(name: &str, config: &ToolConfig) -> rmcp::model::Tool {
        let tool = RustDocsMcpServer::tool_router()
            .list_all()
            .into_iter()
            .find(|tool| tool.name == name)
            .expect("registered tool");
        tool_for_config(tool, config)
    }

    #[test]
    fn python_only_schemas_do_not_advertise_rust_targets() {
        let search = configured_tool("search", &ToolConfig::python_only());
        assert_eq!(advertised_targets(&search), vec!["code"]);

        let read = configured_tool("read", &ToolConfig::python_only());
        assert_eq!(
            advertised_targets(&read),
            vec![
                "class_method",
                "class_methods",
                "implementation",
                "imports",
                "source",
            ]
        );
        let rendered = serde_json::to_string(&read.input_schema).unwrap();
        assert!(!rendered.contains("\"item_doc\""));
        assert!(!rendered.contains("\"crate_info\""));
        assert!(!rendered.contains("\"rust\""));
        assert!(read
            .description
            .as_deref()
            .is_some_and(|description| description.contains("Python-only runtime")));
    }

    #[test]
    fn no_rust_schema_keeps_enabled_non_rust_and_cache_targets() {
        let config = ToolConfig::all().apply_disables(true, false, false, false);
        let read = configured_tool("read", &config);
        let targets = advertised_targets(&read);
        assert!(targets.contains(&"source".to_string()));
        assert!(targets.contains(&"implementation".to_string()));
        assert!(targets.contains(&"class_method".to_string()));
        assert!(targets.contains(&"cache_status".to_string()));
        assert!(!targets.contains(&"item_doc".to_string()));
        assert!(!targets.contains(&"crate_info".to_string()));
    }

    #[test]
    fn python_symbol_paths_are_package_relative() {
        assert_eq!(
            normalize_python_source_path(
                "pytestlab",
                "pytestlab.instruments.operation_contract.OperationDescriptor"
            )
            .as_deref(),
            Some("instruments/operation_contract.py#OperationDescriptor")
        );
        assert_eq!(
            normalize_python_source_path("pytestlab", "pytestlab.bench.SafetyLimitError")
                .as_deref(),
            Some("bench.py#SafetyLimitError")
        );
        assert_eq!(
            normalize_python_source_path("pytestlab", "bench.SafetyLimitError").as_deref(),
            Some("bench.py#SafetyLimitError")
        );
    }

    #[test]
    fn test_class_methods_schema_has_limit_field() {
        let schema = schemars::schema_for!(ReadParams);
        let value = serde_json::to_value(&schema).unwrap();
        let branches = value.get("oneOf").unwrap().as_array().unwrap();
        let class_methods_branch = branches
            .iter()
            .find(|b| {
                b.pointer("/properties/target/const")
                    .and_then(|v| v.as_str())
                    == Some("class_methods")
            })
            .expect("class_methods branch must exist");
        let props = class_methods_branch.get("properties").unwrap();
        assert!(
            props.get("limit").is_some(),
            "class_methods schema must have a 'limit' field"
        );
    }

    #[test]
    fn read_target_language_schemas_reject_unsupported_variants() {
        let rust_implementation = json!({
            "target": "implementation",
            "package": "serde",
            "path": "src/lib.rs#Serialize",
            "language": "rust"
        });
        assert!(serde_json::from_value::<ReadParams>(rust_implementation).is_err());

        let node_class_methods = json!({
            "target": "class_methods",
            "package": "express",
            "path": "index.js#Application",
            "language": "node"
        });
        assert!(serde_json::from_value::<ReadParams>(node_class_methods).is_err());
    }

    #[test]
    fn imports_schema_and_deserializer_require_exactly_one_input() {
        let import_line = json!({
            "target": "imports",
            "package": "serde",
            "language": "rust",
            "import_line": "use serde::Serialize;"
        });
        assert!(serde_json::from_value::<ReadParams>(import_line).is_ok());

        let neither = json!({
            "target": "imports",
            "package": "serde",
            "language": "rust"
        });
        assert!(serde_json::from_value::<ReadParams>(neither).is_err());

        let both = json!({
            "target": "imports",
            "package": "serde",
            "language": "rust",
            "import_line": "use serde::Serialize;",
            "code_block": "use serde::Deserialize;"
        });
        assert!(serde_json::from_value::<ReadParams>(both).is_err());

        let unknown = json!({
            "target": "imports",
            "package": "serde",
            "language": "rust",
            "import_line": "use serde::Serialize;",
            "unexpected": true
        });
        assert!(serde_json::from_value::<ReadParams>(unknown).is_err());

        let schema = serde_json::to_value(schemars::schema_for!(ReadParams)).unwrap();
        let imports_branch = schema["oneOf"]
            .as_array()
            .and_then(|branches| {
                branches.iter().find(|branch| {
                    branch
                        .pointer("/properties/target/const")
                        .and_then(|v| v.as_str())
                        == Some("imports")
                })
            })
            .expect("imports schema branch");
        let rendered = serde_json::to_string(imports_branch).unwrap();
        assert!(
            rendered.contains("\"oneOf\"")
                && rendered.contains("\"required\":[\"import_line\"]")
                && rendered.contains("\"required\":[\"code_block\"]"),
            "imports branch must advertise mutually exclusive required input forms: {rendered}"
        );
    }

    #[test]
    fn test_search_branches_carry_per_target_required_fields() {
        let schema = schemars::schema_for!(SearchParams);
        let value = serde_json::to_value(&schema).unwrap();
        let branches = value
            .get("oneOf")
            .and_then(|v| v.as_array())
            .expect("search schema must be a top-level oneOf");

        let required_for = |target: &str| -> Vec<String> {
            let branch = branches
                .iter()
                .find(|b| {
                    b.pointer("/properties/target/const")
                        .and_then(|v| v.as_str())
                        == Some(target)
                })
                .unwrap_or_else(|| panic!("missing branch for target={target}"));
            branch
                .get("required")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };

        for t in ["symbols", "code", "trait_impls", "impls_for_type"] {
            let req = required_for(t);
            assert!(
                req.contains(&"package".to_string()),
                "target={t} branch must require `package`, got {req:?}"
            );
        }
        let crates_req = required_for("crates");
        assert!(!crates_req.contains(&"package".to_string()));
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
    fn test_validate_package_names_and_versions() {
        assert!(validate_package_name("python", "requests").is_ok());
        assert!(validate_package_name("python", "../requests").is_err());
        assert!(validate_package_name("node", "@scope/package").is_ok());
        assert!(validate_package_name("node", "../../package").is_err());
        assert!(validate_crate_version(Some("1.0.0")).is_ok());
        assert!(validate_crate_version(Some("latest")).is_ok());
        assert!(validate_crate_version(Some("LATEST")).is_ok());
        assert!(validate_crate_version(Some("../1.0.0")).is_err());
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

    #[test]
    fn source_language_defaults_to_rust_unless_one_language_is_enabled() {
        assert_eq!(
            infer_source_language(&ToolConfig::all()),
            ReadLanguage::Rust
        );
        assert_eq!(
            infer_source_language(&ToolConfig::python_only()),
            ReadLanguage::Python
        );
        assert_eq!(
            infer_source_language(&ToolConfig::node_only()),
            ReadLanguage::Node
        );
    }
}
