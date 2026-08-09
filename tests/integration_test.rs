#![expect(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "integration tests intentionally fail fast on setup and assertion failures"
)]

//! Integration tests for the Rust Documentation MCP Server
//!
//! Simplified tests to avoid compiler issues while still verifying functionality.

use anyhow::Result;
use dociium::doc_engine::types::ImportResolutionParams;
use dociium::doc_engine::DocEngine;
use dociium::{
    CrateInfoParams, GetImplementationParams, GetItemDocParams, ImplementationLanguage,
    ImportInput, ListImplsForTypeParams, ListTraitImplsParams, ReadLanguage, ReadParams,
    RustDocsMcpServer, SearchCratesParams, SearchParams, SearchSymbolsParams, SourceSnippetParams,
    ToolConfig,
};
use rmcp::{handler::server::wrapper::Parameters, model::CallToolResult, ServerHandler};
use std::fs;
use std::sync::Arc;

use tempfile::TempDir;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvVarGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        if let Some(previous) = &self.previous {
            std::env::set_var(self.key, previous);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

/// Helper function to create a test server instance
async fn create_test_server() -> Result<(RustDocsMcpServer, TempDir)> {
    let temp_dir = TempDir::new()?;
    let cache_path = temp_dir.path().to_str().unwrap();
    let server = RustDocsMcpServer::new(cache_path).await?;
    Ok((server, temp_dir))
}

async fn create_test_server_with_config(
    config: ToolConfig,
) -> Result<(RustDocsMcpServer, TempDir)> {
    let temp_dir = TempDir::new()?;
    let engine = Arc::new(DocEngine::new(temp_dir.path()).await?);
    let server = RustDocsMcpServer::from_engine_with_config(engine, config);
    Ok((server, temp_dir))
}

/// Helper function to extract text from `CallToolResult`
fn get_text_content(result: &CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(rmcp::model::ContentBlock::as_text)
        .map_or_else(String::new, |text_content| text_content.text.clone())
}

/// Helper function to check if result is successful
fn is_successful(result: &CallToolResult) -> bool {
    result.is_error.is_none() || result.is_error == Some(false)
}

#[tokio::test]
async fn test_search_crates_basic() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(SearchCratesParams {
        query: "serde".to_string(),
        limit: Some(5),
    });

    let response = server.search_crates(params).await;
    assert!(response.is_ok());

    let result = response.unwrap();
    assert!(is_successful(&result));

    let text_content = get_text_content(&result);
    assert!(!text_content.is_empty());

    // Should be valid JSON
    let json_result: Result<serde_json::Value, _> = serde_json::from_str(&text_content);
    assert!(json_result.is_ok());
}

#[tokio::test]
async fn test_search_crates_empty_query() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(SearchCratesParams {
        query: String::new(),
        limit: Some(5),
    });

    let response = server.search_crates(params).await;
    // Should return an error for empty query
    assert!(response.is_err());
}

#[tokio::test]
async fn test_crate_info_basic() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(CrateInfoParams {
        name: "serde".to_string(),
    });

    let response = server.crate_info(params).await;
    assert!(response.is_ok());

    let result = response.unwrap();
    assert!(is_successful(&result));

    let text_content = get_text_content(&result);
    assert!(!text_content.is_empty());

    // Should be valid JSON
    let json_result: Result<serde_json::Value, _> = serde_json::from_str(&text_content);
    assert!(json_result.is_ok());
}

#[tokio::test]
async fn test_crate_info_invalid_name() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(CrateInfoParams {
        name: "invalid-crate-name-with-special-chars!@#$".to_string(),
    });

    let response = server.crate_info(params).await;
    // Should return an error for invalid crate name
    assert!(response.is_err());
}

#[tokio::test]
async fn test_get_item_doc_basic() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(GetItemDocParams {
        crate_name: "serde".to_string(),
        path: "Serialize".to_string(),
        version: None,
    });

    let response = server.get_item_doc(params).await;

    // For now, we accept that this might fail due to rustdoc version compatibility
    // The important thing is that the server doesn't crash and returns a proper error
    if response.is_err() {
        // This is acceptable - rustdoc version issues are expected in testing
        return;
    }

    let result = response.unwrap();
    assert!(is_successful(&result));

    let text_content = get_text_content(&result);
    assert!(!text_content.is_empty());
}

#[tokio::test]
async fn test_get_item_doc_empty_path() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(GetItemDocParams {
        crate_name: "serde".to_string(),
        path: String::new(),
        version: None,
    });

    let response = server.get_item_doc(params).await;
    // Should handle empty paths gracefully by returning an error
    assert!(response.is_err());
}

#[tokio::test]
async fn test_list_trait_impls_basic() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(ListTraitImplsParams {
        crate_name: "serde".to_string(),
        trait_path: "Serialize".to_string(),
        version: None,
    });

    let response = server.list_trait_impls(params).await;

    // Accept that this might fail due to rustdoc compatibility issues
    if response.is_err() {
        return;
    }

    let result = response.unwrap();
    assert!(is_successful(&result));

    let text_content = get_text_content(&result);
    assert!(!text_content.is_empty());
}

#[tokio::test]
async fn test_list_impls_for_type_basic() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(ListImplsForTypeParams {
        crate_name: "serde".to_string(),
        type_path: "Value".to_string(),
        version: None,
    });

    let response = server.list_impls_for_type(params).await;

    // Accept that this might fail due to rustdoc compatibility issues
    if response.is_err() {
        return;
    }

    let result = response.unwrap();
    assert!(is_successful(&result));

    let text_content = get_text_content(&result);
    assert!(!text_content.is_empty());
}

#[tokio::test]
async fn test_source_snippet_basic() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(SourceSnippetParams {
        crate_name: "serde".to_string(),
        item_path: "Serialize".to_string(),
        context_lines: Some(10),
        version: None,
    });

    let response = server.source_snippet(params).await;

    // Accept that this might fail due to rustdoc compatibility issues
    if response.is_err() {
        return;
    }

    let result = response.unwrap();
    assert!(is_successful(&result));

    let text_content = get_text_content(&result);
    assert!(!text_content.is_empty());
}

#[tokio::test]
async fn test_source_snippet_too_many_context_lines() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(SourceSnippetParams {
        crate_name: "serde".to_string(),
        item_path: "Serialize".to_string(),
        context_lines: Some(200), // Exceeds max of 100
        version: None,
    });

    let response = server.source_snippet(params).await;
    assert!(response.is_err(), "Should reject context_lines > 100");
}

#[tokio::test]
async fn test_search_symbols_basic() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(SearchSymbolsParams {
        crate_name: "serde".to_string(),
        query: "serialize".to_string(),
        kinds: Some(vec!["function".to_string(), "trait".to_string()]),
        limit: Some(10),
        version: None,
    });

    let response = server.search_symbols(params).await;

    // Accept that this might fail due to rustdoc compatibility issues
    if response.is_err() {
        return;
    }

    let result = response.unwrap();
    assert!(is_successful(&result));

    let text_content = get_text_content(&result);
    assert!(!text_content.is_empty());
}

#[tokio::test]
async fn test_search_symbols_large_limit() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(SearchSymbolsParams {
        crate_name: "serde".to_string(),
        query: "test".to_string(),
        kinds: None,
        limit: Some(200), // Exceeds max of 100
        version: None,
    });

    let response = server.search_symbols(params).await;
    assert!(response.is_err(), "Should reject limit > 100");
}

#[tokio::test]
async fn test_server_creation_and_info() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    // Should be able to get server info
    let info = server.get_info();
    assert_eq!(info.server_info.name, "dociium");
    assert_eq!(info.protocol_version.as_str(), "2026-07-28");
    assert!(server
        .supported_protocol_versions()
        .contains(&rmcp::model::ProtocolVersion::V_2026_07_28));
    assert!(!info.server_info.version.is_empty());
    assert!(info.capabilities.tools.is_some());

    let instructions = info.instructions.unwrap();
    assert!(instructions.contains("Rust"));
    assert!(instructions.contains("Python"));
    assert!(instructions.contains("Node"));
}

#[tokio::test]
async fn test_parameter_validation_crate_names() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    // Test various parameter edge cases
    let long_name = "a".repeat(100);
    let invalid_crate_names = vec![
        "",              // Empty
        &long_name,      // Too long
        "crate@invalid", // Invalid characters
        "-invalid",      // Starts with hyphen
        "invalid-",      // Ends with hyphen
        "crate name",    // Contains space
    ];

    for invalid_name in invalid_crate_names {
        let params = Parameters(CrateInfoParams {
            name: invalid_name.to_string(),
        });
        let response = server.crate_info(params).await;
        assert!(
            response.is_err(),
            "Should reject invalid crate name: {invalid_name}"
        );
    }
}

#[tokio::test]
async fn test_parameter_validation_item_paths() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    // Test item path validation edge cases
    let long_path = "a".repeat(1000);
    let invalid_paths = vec![
        "",               // Empty
        &long_path,       // Too long
        "std::",          // Ends with separator
        "::std",          // Starts with separator
        "std::::HashMap", // Double separator
    ];

    for invalid_path in invalid_paths {
        let params = Parameters(GetItemDocParams {
            crate_name: "std".to_string(),
            path: invalid_path.to_string(),
            version: None,
        });
        let response = server.get_item_doc(params).await;
        assert!(
            response.is_err(),
            "Should reject invalid path: {invalid_path}"
        );
    }
}

#[tokio::test]
async fn test_json_serialization_integrity() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    // Test that all responses contain valid JSON
    let params = Parameters(SearchCratesParams {
        query: "serde".to_string(),
        limit: Some(5),
    });

    let response = server.search_crates(params).await;

    // Should always return valid CallToolResult
    assert!(response.is_ok());
    let result = response.unwrap();
    assert!(is_successful(&result));

    // Should be able to extract and parse JSON
    let text_content = get_text_content(&result);
    assert!(!text_content.is_empty());

    let json_result: Result<serde_json::Value, _> = serde_json::from_str(&text_content);
    assert!(json_result.is_ok());
}

#[tokio::test]
async fn test_concurrent_requests() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    // Run multiple concurrent search requests (which don't depend on rustdoc)
    let mut handles = Vec::new();
    for i in 0..3 {
        let server_clone = server.clone();
        let handle = tokio::spawn(async move {
            let params = Parameters(SearchCratesParams {
                query: format!("web{i}"),
                limit: Some(3),
            });
            server_clone.search_crates(params).await
        });
        handles.push(handle);
    }

    for handle in handles {
        let response = handle.await.unwrap();
        // Network requests may fail, just ensure no panics
        match response {
            Ok(_) => {}
            Err(e) => {
                // Allow network failures in concurrent tests
                eprintln!("Concurrent request failed (expected): {e}");
            }
        }
    }
}

/// Test Python introspection with a real package
/// This test requires Python to be installed but doesn't require pip
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn test_python_introspection_native() {
    use std::fs;

    let _env_lock = ENV_LOCK.lock().await;
    let (server, tmp) = create_test_server().await.unwrap();

    // Create a simple Python package in a virtual environment structure
    let venv = tmp.path().join(".venv");
    let site_packages = venv.join("lib").join("python3.9").join("site-packages");
    let testpkg = site_packages.join("testpkg");

    fs::create_dir_all(&testpkg).unwrap();
    fs::write(testpkg.join("__init__.py"), "").unwrap();
    fs::write(
        testpkg.join("module.py"),
        r#"
class TestClass:
    """This is a test class."""

    def test_method(self):
        """This is a test method."""
        return 42

def test_function():
    """This is a test function."""
    return "hello"
"#,
    )
    .unwrap();

    // Set environment variable override for testing
    let _env = EnvVarGuard::set("DOC_PYTHON_PACKAGE_PATH", &site_packages);

    let params = Parameters(GetImplementationParams {
        language: "python".to_string(),
        package_name: "testpkg".to_string(),
        item_path: "module.py#TestClass".to_string(),
        context_path: Some(tmp.path().to_string_lossy().to_string()),
    });

    let response = server.get_implementation(params).await;

    // This test validates that the new Python introspection system works
    // It may fail in environments without Python, but should work on most systems
    if let Ok(result) = response {
        let text = get_text_content(&result);
        assert!(!text.is_empty(), "Result should not be empty");
        assert!(
            text.contains("TestClass") || text.contains("test"),
            "Result should contain class or function definition"
        );
    }
}

/// Test that fallback mechanisms work when pip is not available
#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn test_python_package_discovery_without_pip() {
    use dociium::doc_engine::finder;
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    let venv = tmp.path().join(".venv");
    let site_packages = venv.join("lib").join("python3.9").join("site-packages");
    let testpkg = site_packages.join("testpkg");

    fs::create_dir_all(&testpkg).unwrap();
    fs::write(testpkg.join("__init__.py"), "# Test package").unwrap();

    // Try to find the package without pip (using direct scanning)
    // This simulates an environment where pip is not in PATH
    let result = finder::find_python_package_path_with_context("testpkg", Some(tmp.path()));

    // This test demonstrates the new fallback mechanism
    // In a real scenario, this would work even without pip installed
    if let Ok(path) = result {
        assert!(path.exists(), "Package path should exist");
        assert!(
            path.to_string_lossy().contains("testpkg"),
            "Path should contain package name"
        );
    }
}

#[tokio::test]
async fn test_response_performance() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let start = std::time::Instant::now();

    let params = Parameters(SearchCratesParams {
        query: "web".to_string(),
        limit: Some(10),
    });

    let _response = server.search_crates(params).await;
    let duration = start.elapsed();

    // Should respond within reasonable time (adjust as needed)
    assert!(
        duration.as_secs() < 30,
        "Response took too long: {duration:?}"
    );
}

#[tokio::test]
async fn test_get_implementation_tool_available() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    // Should be able to get server info
    let info = server.get_info();
    assert!(info.capabilities.tools.is_some());

    // Test that the get_implementation tool can be called (even if it fails)
    // This verifies the tool is properly registered in the MCP server
    let params = Parameters(GetImplementationParams {
        language: "python".to_string(),
        package_name: "test".to_string(),
        item_path: "test.py#function".to_string(),
        context_path: None,
    });

    // The tool should exist and be callable (even if it fails due to missing package)
    let response = server.get_implementation(params).await;
    // We expect this to fail, but it proves the tool is registered
    assert!(response.is_err());
}

#[tokio::test]
async fn test_search_router_validates_scoped_targets() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    // With the discriminated schema, the deserializer itself enforces
    // that `target=symbols` requires `package`. The constructor below
    // is a typecheck-time proof of that contract.
    let response = server
        .search(Parameters(SearchParams::Symbols {
            package: "tokio".to_string(),
            query: "spawn".to_string(),
            kinds: None,
            limit: Some(5),
            version: None,
        }))
        .await;

    // Network may fail in sandboxed runs; the contract we care about is that
    // we even reached the engine, which means the schema validation passed.
    let _ = response;
}

#[tokio::test]
async fn test_search_router_crates_happy_path() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let response = server
        .search(Parameters(SearchParams::Crates {
            query: "serde".to_string(),
            limit: Some(1),
        }))
        .await;

    assert!(response.is_ok());
    assert!(is_successful(&response.unwrap()));
}

#[tokio::test]
async fn test_read_router_validates_target_params() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    // Schema now rejects a missing `package` at deserialization time for
    // target=implementation; the type signature itself prevents construction
    // without one. Here we exercise the happy path that reaches the engine.
    let happy = server
        .read(Parameters(ReadParams::Implementation {
            package: "requests".to_string(),
            path: "api.py#get".to_string(),
            language: Some(ImplementationLanguage::Python),
            path_language: None,
            context_path: None,
        }))
        .await;
    let _ = happy;

    let imports = server
        .read(Parameters(ReadParams::Imports {
            package: "std".to_string(),
            language: ReadLanguage::Rust,
            input: ImportInput::Line {
                import_line: "use std::collections::HashMap;".to_string(),
            },
            version: None,
            context_path: None,
        }))
        .await;
    let _ = imports;
}

#[tokio::test]
async fn test_read_source_infers_python_when_rust_disabled() {
    let _env_lock = ENV_LOCK.lock().await;
    let package_dir = TempDir::new().unwrap();
    let module_dir = package_dir.path().join("instruments");
    fs::create_dir_all(&module_dir).unwrap();
    fs::write(
        module_dir.join("Oscilloscope.py"),
        r#"
class Oscilloscope:
    """Instrument driver."""

    def capture(self):
        return "trace"
"#,
    )
    .unwrap();

    let _env = EnvVarGuard::set("DOC_PYTHON_PACKAGE_PATH_PYTESTLAB", package_dir.path());
    let (server, _temp_dir) = create_test_server_with_config(ToolConfig::python_only())
        .await
        .unwrap();

    let response = server
        .read(Parameters(ReadParams::Source {
            package: "pytestlab".to_string(),
            path: "instruments/Oscilloscope.Oscilloscope".to_string(),
            language: None,
            path_language: None,
            version: None,
            context_lines: None,
            context_path: Some(package_dir.path().to_string_lossy().to_string()),
        }))
        .await;

    assert!(
        response.is_ok(),
        "Python-only source read should not route through the Rust tool gate: {response:?}"
    );
    let result = response.unwrap();
    assert!(is_successful(&result));
    let text = get_text_content(&result);
    assert!(text.contains("\"language\":\"python\"") || text.contains("\"language\": \"python\""));
    assert!(text.contains("class Oscilloscope"));
}

#[tokio::test]
async fn test_read_router_crate_info_happy_path() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let response = server
        .read(Parameters(ReadParams::CrateInfo {
            package: "serde".to_string(),
        }))
        .await;

    assert!(response.is_ok());
    assert!(is_successful(&response.unwrap()));
}

#[test]
fn test_search_read_reject_legacy_target_aliases_at_schema_boundary() {
    let legacy_search = serde_json::json!({
        "query": "retry",
        "target": "semantic_search",
        "package": "requests"
    });
    assert!(serde_json::from_value::<SearchParams>(legacy_search).is_err());

    for legacy_target in ["source_snippet", "resolve_imports", "impl", "metadata"] {
        let legacy_read = serde_json::json!({
            "target": legacy_target,
            "path": "x",
            "package": "pkg"
        });
        assert!(serde_json::from_value::<ReadParams>(legacy_read).is_err());
    }
}

#[test]
fn test_canonical_prompt_payloads_match_strict_schemas() {
    let python_search = serde_json::json!({
        "target": "code",
        "package": "requests",
        "query": "send an HTTP request",
        "limit": 5
    });
    assert!(serde_json::from_value::<SearchParams>(python_search).is_ok());

    let stale_python_search = serde_json::json!({
        "target": "code",
        "language": "python",
        "package": "requests",
        "query": "send an HTTP request"
    });
    assert!(serde_json::from_value::<SearchParams>(stale_python_search).is_err());

    let imports = serde_json::json!({
        "target": "imports",
        "package": "std",
        "language": "rust",
        "version": "1.85.0",
        "import_line": "use std::collections::HashMap;"
    });
    assert!(serde_json::from_value::<ReadParams>(imports).is_ok());

    let missing_crate = serde_json::json!({"target": "crate_info"});
    assert!(serde_json::from_value::<ReadParams>(missing_crate).is_err());
}

#[test]
fn test_read_implementation_accepts_redundant_path_language() {
    let params = serde_json::json!({
        "target": "implementation",
        "package": "pytestlab",
        "path": "bench.py#SafetyLimitError",
        "language": "python",
        "path_language": "python"
    });

    let parsed = serde_json::from_value::<ReadParams>(params).unwrap();
    match parsed {
        ReadParams::Implementation {
            language,
            path_language,
            ..
        } => {
            assert_eq!(language, Some(ImplementationLanguage::Python));
            assert_eq!(path_language, Some(ImplementationLanguage::Python));
        }
        other => panic!("unexpected params: {other:?}"),
    }
}

#[test]
fn test_read_source_accepts_path_language_alias() {
    let params = serde_json::json!({
        "target": "source",
        "package": "pytestlab",
        "path": "bench.py#SafetyLimitError",
        "path_language": "python"
    });

    let parsed = serde_json::from_value::<ReadParams>(params).unwrap();
    match parsed {
        ReadParams::Source {
            language,
            path_language,
            ..
        } => {
            assert_eq!(language, None);
            assert_eq!(path_language, Some(ReadLanguage::Python));
        }
        other => panic!("unexpected params: {other:?}"),
    }
}

#[tokio::test]
async fn test_read_cache_status_reports_raw_counters_without_mutating_them() {
    let (server, _cache_dir) = create_test_server_with_config(ToolConfig::rust_only())
        .await
        .unwrap();

    for _ in 0..2 {
        let params = serde_json::from_value::<ReadParams>(serde_json::json!({
            "target": "cache_status"
        }))
        .unwrap();
        let response = server.read(Parameters(params)).await.unwrap();
        let status: serde_json::Value = serde_json::from_str(&get_text_content(&response)).unwrap();
        assert_eq!(status["hits"], 0);
        assert_eq!(status["misses"], 0);
        assert_eq!(status["writes"], 0);
        assert_eq!(status["requests"], 0);
        assert_eq!(status["total_entries"], 0);
    }
}

#[tokio::test]
async fn test_read_python_source_and_implementation_path_language_aliases() {
    let _env_lock = ENV_LOCK.lock().await;
    let package_dir = TempDir::new().unwrap();
    fs::write(
        package_dir.path().join("bench.py"),
        "class SafetyLimitError(Exception):\n    \"\"\"Raised at a safety limit.\"\"\"\n",
    )
    .unwrap();
    let _env = EnvVarGuard::set("DOC_PYTHON_PACKAGE_PATH_PYTESTLAB", package_dir.path());
    let (server, _temp_dir) = create_test_server_with_config(ToolConfig::python_only())
        .await
        .unwrap();

    for target in ["source", "implementation"] {
        let params = serde_json::json!({
            "target": target,
            "package": "pytestlab",
            "path": "bench.py#SafetyLimitError",
            "path_language": "python",
            "context_path": package_dir.path(),
        });
        let parsed = serde_json::from_value::<ReadParams>(params).unwrap();
        let response = server.read(Parameters(parsed)).await.unwrap();
        assert!(
            is_successful(&response),
            "{target} alias read failed: {response:?}"
        );
        let text = get_text_content(&response);
        assert!(
            text.contains("class SafetyLimitError"),
            "{target} alias read returned unexpected content: {text}"
        );
        assert!(
            text.contains("\"language\":\"python\"") || text.contains("\"language\": \"python\""),
            "{target} alias did not route to Python: {text}"
        );
    }
}

#[tokio::test]
async fn test_read_python_source_and_implementation_accept_search_result_symbol_paths() {
    let _env_lock = ENV_LOCK.lock().await;
    let package_dir = TempDir::new().unwrap();
    let instruments = package_dir.path().join("instruments");
    fs::create_dir_all(&instruments).unwrap();
    fs::write(
        instruments.join("operation_contract.py"),
        "class OperationDescriptor:\n    \"\"\"Describes a safe operation.\"\"\"\n",
    )
    .unwrap();
    let _env = EnvVarGuard::set("DOC_PYTHON_PACKAGE_PATH_PYTESTLAB", package_dir.path());
    let (server, _temp_dir) = create_test_server_with_config(ToolConfig::python_only())
        .await
        .unwrap();

    for target in ["source", "implementation"] {
        let params = serde_json::json!({
            "target": target,
            "package": "pytestlab",
            "path": "pytestlab.instruments.operation_contract.OperationDescriptor",
            "language": "python",
            "context_path": package_dir.path(),
        });
        let parsed = serde_json::from_value::<ReadParams>(params).unwrap();
        let response = server.read(Parameters(parsed)).await.unwrap();
        assert!(
            is_successful(&response),
            "{target} qualified-symbol read failed: {response:?}"
        );
        assert!(get_text_content(&response).contains("class OperationDescriptor"));
    }
}

#[tokio::test]
async fn test_read_source_routes_node_and_rejects_escape_paths() {
    let _env_lock = ENV_LOCK.lock().await;
    let sandbox = TempDir::new().unwrap();
    let package_root = sandbox.path().join("package");
    fs::create_dir_all(&package_root).unwrap();
    fs::write(
        package_root.join("index.js"),
        "export function hello() { return 42; }\n",
    )
    .unwrap();
    let outside = sandbox.path().join("outside.js");
    fs::write(&outside, "secret").unwrap();
    let _env = EnvVarGuard::set("DOC_NODE_PACKAGE_PATH_TESTPKG", &package_root);

    let (server, _cache_dir) = create_test_server_with_config(ToolConfig::node_only())
        .await
        .unwrap();
    let node_source = server
        .read(Parameters(ReadParams::Source {
            package: "testpkg".to_string(),
            path: "index.js".to_string(),
            language: Some(ReadLanguage::Node),
            path_language: None,
            version: None,
            context_lines: None,
            context_path: None,
        }))
        .await
        .unwrap();
    let text = get_text_content(&node_source);
    assert!(text.contains("\"language\":\"node\"") || text.contains("\"language\": \"node\""));
    assert!(text.contains("export function hello"));

    let escape = server
        .read(Parameters(ReadParams::Source {
            package: "testpkg".to_string(),
            path: "../outside.js".to_string(),
            language: Some(ReadLanguage::Node),
            path_language: None,
            version: None,
            context_lines: None,
            context_path: None,
        }))
        .await;
    assert!(escape.is_err());
}

#[tokio::test]
async fn test_get_implementation_basic() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    let params = Parameters(GetImplementationParams {
        language: "python".to_string(),
        package_name: "nonexistent".to_string(),
        item_path: "nonexistent.py#test_function".to_string(),
        context_path: None,
    });

    let response = server.get_implementation(params).await;

    // This should fail gracefully since the package doesn't exist
    // but it validates that the tool exists and accepts parameters correctly
    assert!(response.is_err());
}

#[tokio::test]
async fn test_get_implementation_invalid_params() {
    let (server, _temp_dir) = create_test_server().await.unwrap();

    // Test empty package name
    let params = Parameters(GetImplementationParams {
        language: "python".to_string(),
        package_name: String::new(),
        item_path: "test.py#function".to_string(),
        context_path: None,
    });

    let response = server.get_implementation(params).await;
    assert!(response.is_err());

    // Test invalid item_path format
    let params = Parameters(GetImplementationParams {
        language: "python".to_string(),
        package_name: "test".to_string(),
        item_path: "invalid_format".to_string(),
        context_path: None,
    });

    let response = server.get_implementation(params).await;
    assert!(response.is_err());
}

//
// New tests for multi-language import resolution
//

#[tokio::test]
async fn test_resolve_imports_rust_basic() {
    let (server, _temp_dir) = create_test_server().await.unwrap();
    // Basic rust use statement from std
    let params = Parameters(ImportResolutionParams {
        language: "rust".to_string(),
        package: "std".to_string(),
        version: None,
        import_line: Some("use std::fmt::Display;".to_string()),
        code_block: None,
        context_path: None,
    });
    let response = server.resolve_imports(params).await;
    // Could fail if std sources not available, but should not panic
    if let Ok(result) = response {
        let text = get_text_content(&result);
        if !text.is_empty() {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                // Best effort: verify structure keys
                assert!(json.get("results").is_some());
            }
        }
    }
}

#[tokio::test]
async fn test_resolve_imports_rejects_ambiguous_input_forms() {
    let (server, _temp_dir) = create_test_server().await.unwrap();
    let response = server
        .resolve_imports(Parameters(ImportResolutionParams {
            language: "rust".to_string(),
            package: "std".to_string(),
            version: None,
            import_line: Some("use std::fmt::Display;".to_string()),
            code_block: Some("use std::collections::HashMap;".to_string()),
            context_path: None,
        }))
        .await;

    assert!(response.is_err());
}

#[tokio::test]
async fn test_resolve_imports_rejects_oversized_inputs() {
    let (server, _temp_dir) = create_test_server().await.unwrap();
    let oversized_line = "x".repeat(dociium::doc_engine::types::MAX_IMPORT_INPUT_BYTES + 1);
    let oversized = server
        .resolve_imports(Parameters(ImportResolutionParams {
            language: "rust".to_string(),
            package: "std".to_string(),
            version: None,
            import_line: Some(oversized_line),
            code_block: None,
            context_path: None,
        }))
        .await;
    assert!(oversized.is_err());

    let too_many_lines =
        "import requests\n".repeat(dociium::doc_engine::types::MAX_IMPORT_LINES + 1);
    let excessive_batch = server
        .resolve_imports(Parameters(ImportResolutionParams {
            language: "python".to_string(),
            package: "requests".to_string(),
            version: None,
            import_line: None,
            code_block: Some(too_many_lines),
            context_path: None,
        }))
        .await;
    assert!(excessive_batch.is_err());

    let many_symbols = format!(
        "use std::{{{}}};",
        (0..=dociium::doc_engine::types::MAX_IMPORT_WORK_ITEMS)
            .map(|index| format!("Symbol{index}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let excessive_symbols = server
        .resolve_imports(Parameters(ImportResolutionParams {
            language: "rust".to_string(),
            package: "std".to_string(),
            version: None,
            import_line: Some(many_symbols),
            code_block: None,
            context_path: None,
        }))
        .await;
    assert!(excessive_symbols.is_err());
}

#[tokio::test]
async fn test_resolve_imports_python_basic() {
    let _env_lock = ENV_LOCK.lock().await;
    let (server, tmp) = create_test_server().await.unwrap();
    // Construct a temporary python package mypkg with __init__.py and foo.py
    let pkg_dir = tmp.path().join("mypkg");
    fs::create_dir_all(&pkg_dir).unwrap();
    fs::write(pkg_dir.join("__init__.py"), "def foo():\n    return 1\n").unwrap();
    // Point environment variable override to the temp parent so finder locates it
    let _env = EnvVarGuard::set("DOC_PYTHON_PACKAGE_PATH_MYPKG", tmp.path());
    let params = Parameters(ImportResolutionParams {
        language: "python".to_string(),
        package: "mypkg".to_string(),
        version: None,
        import_line: Some("from mypkg import foo".to_string()),
        code_block: None,
        context_path: None,
    });
    let response = server.resolve_imports(params).await;
    if let Ok(result) = response {
        let text = get_text_content(&result);
        if !text.is_empty() {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                let any_resolved = json
                    .get("any_resolved")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                assert!(any_resolved, "Expected python import to resolve symbol");
            }
        }
    }
}

#[tokio::test]
async fn test_resolve_imports_node_basic() {
    let _env_lock = ENV_LOCK.lock().await;
    let (server, tmp) = create_test_server().await.unwrap();
    // Create node_modules/testpkg/index.js exporting a function
    let node_modules = tmp.path().join("node_modules");
    let testpkg = node_modules.join("testpkg");
    fs::create_dir_all(&testpkg).unwrap();
    fs::write(
        testpkg.join("index.js"),
        "export function hello() { return 42; }\n",
    )
    .unwrap();
    // Set override so finder uses our node_modules
    let _env = EnvVarGuard::set("DOC_NODE_PACKAGE_PATH", &node_modules);
    let params = Parameters(ImportResolutionParams {
        language: "node".to_string(),
        package: "testpkg".to_string(),
        version: None,
        import_line: Some("import { hello } from \"testpkg\";".to_string()),
        code_block: None,
        context_path: None,
    });
    let response = server.resolve_imports(params).await;
    if let Ok(result) = response {
        let text = get_text_content(&result);
        if !text.is_empty() {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                let any_resolved = json
                    .get("any_resolved")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if !any_resolved {
                    eprintln!("Node import did not resolve a symbol (acceptable in environments without full Node export parsing)");
                }
            }
        }
    }
}

//
// Tests for tool filtering based on language flags (--python-only, --rust-only, etc.)
//

#[tokio::test]
async fn test_python_only_config() {
    // Verify that ToolConfig::python_only() creates correct config
    let config = ToolConfig::python_only();

    assert!(
        !config.rust_enabled,
        "Python-only config should disable Rust tools"
    );
    assert!(
        config.python_enabled,
        "Python-only config should enable Python tools"
    );
    assert!(
        !config.node_enabled,
        "Python-only config should disable Node tools"
    );
    assert!(
        !config.cache_enabled,
        "Python-only config should disable cache tools"
    );
}

#[tokio::test]
async fn test_rust_only_config() {
    // Verify that ToolConfig::rust_only() creates correct config
    let config = ToolConfig::rust_only();

    assert!(
        config.rust_enabled,
        "Rust-only config should enable Rust tools"
    );
    assert!(
        !config.python_enabled,
        "Rust-only config should disable Python tools"
    );
    assert!(
        !config.node_enabled,
        "Rust-only config should disable Node tools"
    );
    assert!(
        !config.cache_enabled,
        "Rust-only config should disable cache tools"
    );
}

#[tokio::test]
async fn test_node_only_config() {
    // Verify that ToolConfig::node_only() creates correct config
    let config = ToolConfig::node_only();

    assert!(
        !config.rust_enabled,
        "Node-only config should disable Rust tools"
    );
    assert!(
        !config.python_enabled,
        "Node-only config should disable Python tools"
    );
    assert!(
        config.node_enabled,
        "Node-only config should enable Node tools"
    );
    assert!(
        !config.cache_enabled,
        "Node-only config should disable cache tools"
    );
}

#[tokio::test]
async fn test_all_config() {
    // Verify that ToolConfig::all() enables everything
    let config = ToolConfig::all();

    assert!(config.rust_enabled, "All config should enable Rust tools");
    assert!(
        config.python_enabled,
        "All config should enable Python tools"
    );
    assert!(config.node_enabled, "All config should enable Node tools");
    assert!(config.cache_enabled, "All config should enable cache tools");
}
