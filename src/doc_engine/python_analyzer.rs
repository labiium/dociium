//! Pure Rust Python code analysis using tree-sitter.
//!
//! This module provides method-level extraction, class introspection,
//! and library-wide search capabilities without requiring Python runtime.

use anyhow::{Context, Result};
use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use tree_sitter::{Node, Parser};
use walkdir::WalkDir;

/// Information about a single method in a class.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MethodInfo {
    pub name: String,
    pub signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docstring: Option<String>,
    /// True when a class-method listing shortened the docstring preview.
    #[serde(default, skip_serializing_if = "is_false")]
    pub docstring_truncated: bool,
    /// Complete method source. Method listings omit it by default; focused
    /// method reads always include it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub line_start: usize,
    pub line_end: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_staticmethod: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_classmethod: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_property: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_async: bool,
    /// Distinguishes repeated definitions such as property accessors and
    /// overload declarations without collapsing them by bare method name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessor: Option<String>,
    /// The class that originally declared this method when inheritance was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// True only for methods inherited from a base class.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inherited: bool,
}

impl MethodInfo {
    /// Convert a method to the compact form used by class-method listings.
    pub fn without_source(mut self) -> Self {
        self.source = None;
        if let Some(docstring) = &self.docstring {
            let summary = docstring
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or_default()
                .trim();
            if summary != docstring || summary.chars().count() > 160 {
                let mut preview = summary.chars().take(160).collect::<String>();
                if summary.chars().count() > 160 {
                    preview.push('…');
                }
                self.docstring = Some(preview);
                self.docstring_truncated = true;
            }
        }
        self
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Class-method extraction result, including inheritance-resolution diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassMethodListing {
    pub methods: Vec<MethodInfo>,
    pub unresolved_bases: Vec<String>,
}

/// Complete information about a Python class.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassInfo {
    pub name: String,
    pub docstring: Option<String>,
    pub methods: Vec<MethodInfo>,
    pub base_classes: Vec<String>,
    pub line_start: usize,
    pub line_end: usize,
}

/// Search modes for library-wide search.
#[derive(Debug, Clone, Copy)]
pub enum SearchMode {
    Name,      // Search function/class names only
    Signature, // Search function signatures
    Docstring, // Search docstrings
    FullText,  // Full-text code search
}

/// A single search result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub file_path: PathBuf,
    pub item_type: String, // "class", "function", "method"
    pub item_name: String,
    pub class_name: Option<String>, // If it's a method
    pub signature: Option<String>,
    pub docstring: Option<String>,
    pub line_number: usize,
}

/// Extract all methods from a class using tree-sitter.
pub fn extract_class_methods(
    source_code: &str,
    class_name: &str,
    include_private: bool,
) -> Result<Vec<MethodInfo>> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .context("Failed to set Python language")?;

    let tree = parser
        .parse(source_code, None)
        .context("Failed to parse Python source")?;

    let class_node = find_class_node(tree.root_node(), class_name, source_code.as_bytes())
        .context(format!("Class '{}' not found", class_name))?;

    Ok(extract_methods_from_class_node(
        class_node,
        source_code.as_bytes(),
        include_private,
    ))
}

fn extract_methods_from_class_node(
    class_node: Node,
    source: &[u8],
    include_private: bool,
) -> Vec<MethodInfo> {
    let mut methods = Vec::new();

    // Get the class body
    if let Some(body) = class_node.child_by_field_name("body") {
        let mut cursor = body.walk();

        for child in body.children(&mut cursor) {
            match child.kind() {
                "function_definition" => {
                    if let Some(method_info) = extract_method_info(child, source, include_private) {
                        methods.push(method_info);
                    }
                }
                "decorated_definition" => {
                    // Handle @staticmethod, @classmethod, @property
                    if let Some(method_info) =
                        extract_decorated_method(child, source, include_private)
                    {
                        methods.push(method_info);
                    }
                }
                _ => {}
            }
        }
    }

    methods
}

/// Extract direct and package-local inherited methods without executing Python.
///
/// Base classes are resolved by fully-qualified suffix and, when necessary, by
/// a unique class name within the package. This covers normal same-package and
/// same-module inheritance while leaving third-party/external bases untouched.
pub fn extract_class_methods_with_inheritance(
    package_root: &Path,
    file_path: &Path,
    class_name: &str,
    include_private: bool,
    include_inherited: bool,
) -> Result<ClassMethodListing> {
    let source = std::fs::read_to_string(file_path)?;
    let target = class_record_for_name(&source, class_name)
        .with_context(|| format!("Class '{}' not found", class_name))?;
    let mut methods = extract_class_methods(&source, class_name, include_private)?;
    if !include_inherited || target.base_classes.is_empty() {
        return Ok(ClassMethodListing {
            methods,
            unresolved_bases: Vec::new(),
        });
    }

    let records = collect_package_class_records(package_root)?;
    let mut by_name: HashMap<String, ClassRecord> = HashMap::new();
    let mut ambiguous = HashSet::new();
    for record in records {
        let record_name = record.name.clone();
        if by_name.insert(record_name.clone(), record).is_some() {
            ambiguous.insert(record_name);
        }
    }

    let mut seen = methods
        .iter()
        .map(|method| method.name.clone())
        .collect::<HashSet<_>>();
    let mut visiting = HashSet::new();
    let mut unresolved = BTreeSet::new();
    for base in &target.base_classes {
        append_inherited_methods(
            base,
            &by_name,
            &ambiguous,
            include_private,
            &mut seen,
            &mut visiting,
            &mut unresolved,
            &mut methods,
        );
    }
    Ok(ClassMethodListing {
        methods,
        unresolved_bases: unresolved.into_iter().collect(),
    })
}

#[derive(Debug, Clone)]
struct ClassRecord {
    name: String,
    base_classes: Vec<String>,
    methods: Vec<MethodInfo>,
}

fn append_inherited_methods(
    class_name: &str,
    records: &HashMap<String, ClassRecord>,
    ambiguous: &HashSet<String>,
    include_private: bool,
    seen: &mut HashSet<String>,
    visiting: &mut HashSet<String>,
    unresolved: &mut BTreeSet<String>,
    output: &mut Vec<MethodInfo>,
) {
    let class_name = class_name.rsplit('.').next().unwrap_or(class_name);
    if ambiguous.contains(class_name) {
        unresolved.insert(format!("{class_name} (ambiguous)"));
        return;
    }
    if !visiting.insert(class_name.to_string()) {
        return;
    }
    let Some(record) = records.get(class_name) else {
        unresolved.insert(class_name.to_string());
        visiting.remove(class_name);
        return;
    };
    let newly_inherited_names = record
        .methods
        .iter()
        .filter(|method| !seen.contains(&method.name))
        .map(|method| method.name.clone())
        .collect::<HashSet<_>>();
    for method in &record.methods {
        if !include_private && method.name.starts_with('_') && !method.name.starts_with("__") {
            continue;
        }
        if newly_inherited_names.contains(&method.name) {
            let mut inherited = method.clone();
            inherited.origin = Some(record.name.clone());
            inherited.inherited = true;
            output.push(inherited);
        }
    }
    seen.extend(newly_inherited_names);
    for base in &record.base_classes {
        append_inherited_methods(
            base,
            records,
            ambiguous,
            include_private,
            seen,
            visiting,
            unresolved,
            output,
        );
    }
    visiting.remove(class_name);
}

fn collect_package_class_records(package_root: &Path) -> Result<Vec<ClassRecord>> {
    let canonical_root = std::fs::canonicalize(package_root)
        .with_context(|| format!("Failed to resolve package root {}", package_root.display()))?;
    let mut records = Vec::new();
    for entry in WalkDir::new(&canonical_root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some("py"))
    {
        let file = std::fs::canonicalize(entry.path())?;
        if !file.starts_with(&canonical_root) {
            continue;
        }
        crate::doc_engine::finder::ensure_source_file_size(&file)?;
        let source = std::fs::read_to_string(&file)?;
        records.extend(class_records(&source)?);
    }
    Ok(records)
}

fn class_records(source: &str) -> Result<Vec<ClassRecord>> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .context("Failed to set Python language")?;
    let tree = parser
        .parse(source, None)
        .context("Failed to parse Python source")?;
    let mut records = Vec::new();
    fn visit(node: Node, source: &[u8], records: &mut Vec<ClassRecord>) {
        if node.kind() == "class_definition" {
            if let Some(name) = node
                .child_by_field_name("name")
                .and_then(|node| node.utf8_text(source).ok())
            {
                let base_classes = base_names(node, source);
                let methods = extract_methods_from_class_node(node, source, true);
                records.push(ClassRecord {
                    name: name.to_string(),
                    base_classes,
                    methods,
                });
                // Nested classes are independent records, but do not walk
                // function bodies to avoid treating local functions as methods.
                if let Some(body) = node.child_by_field_name("body") {
                    for child in body.children(&mut body.walk()) {
                        if child.kind() == "class_definition" {
                            visit(child, source, records);
                        }
                    }
                }
                return;
            }
        }
        for child in node.children(&mut node.walk()) {
            visit(child, source, records);
        }
    }
    visit(tree.root_node(), source.as_bytes(), &mut records);
    Ok(records)
}

fn base_names(class_node: Node, source: &[u8]) -> Vec<String> {
    let Some(superclasses) = class_node.child_by_field_name("superclasses") else {
        return Vec::new();
    };
    superclasses
        .named_children(&mut superclasses.walk())
        .filter_map(|child| base_name(child, source))
        .collect()
}

fn base_name(node: Node, source: &[u8]) -> Option<String> {
    match node.kind() {
        "identifier" | "attribute" => node
            .utf8_text(source)
            .ok()
            .and_then(|value| value.rsplit('.').next())
            .map(str::to_string),
        "subscript" => node
            .child_by_field_name("value")
            .and_then(|value| base_name(value, source)),
        // Metaclass declarations and unpacking expressions are not bases.
        "keyword_argument" | "list_splat" | "dictionary_splat" => None,
        _ => None,
    }
}

fn class_record_for_name(source: &str, class_name: &str) -> Option<ClassRecord> {
    class_records(source)
        .ok()?
        .into_iter()
        .find(|record| record.name == class_name)
}

/// Extract complete class information including all methods.
pub fn extract_class_info(source_code: &str, class_name: &str) -> Result<ClassInfo> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .context("Failed to set Python language")?;

    let tree = parser
        .parse(source_code, None)
        .context("Failed to parse Python source")?;

    let class_node = find_class_node(tree.root_node(), class_name, source_code.as_bytes())
        .context(format!("Class '{}' not found", class_name))?;

    let docstring = extract_first_docstring(class_node, source_code.as_bytes());

    // Extract base classes
    let mut base_classes = Vec::new();
    if let Some(superclasses) = class_node.child_by_field_name("superclasses") {
        let mut cursor = superclasses.walk();
        for child in superclasses.children(&mut cursor) {
            if child.kind() == "identifier" || child.kind() == "attribute" {
                if let Ok(base_name) = child.utf8_text(source_code.as_bytes()) {
                    base_classes.push(base_name.to_string());
                }
            }
        }
    }

    let methods = extract_class_methods(source_code, class_name, true)?;

    Ok(ClassInfo {
        name: class_name.to_string(),
        docstring,
        methods,
        base_classes,
        line_start: class_node.start_position().row + 1,
        line_end: class_node.end_position().row + 1,
    })
}

/// Extract a specific method from a class.
pub fn extract_specific_method(
    source_code: &str,
    class_name: &str,
    method_name: &str,
) -> Result<MethodInfo> {
    let methods = extract_class_methods(source_code, class_name, true)?;

    methods
        .into_iter()
        .find(|m| m.name == method_name)
        .context(format!(
            "Method '{}' not found in class '{}'",
            method_name, class_name
        ))
}

/// Search across an entire Python package.
pub fn search_package(
    package_path: &Path,
    pattern: &str,
    search_mode: SearchMode,
    limit: usize,
) -> Result<Vec<SearchResult>> {
    let regex = Regex::new(pattern).context("Invalid regex pattern")?;
    let canonical_root = std::fs::canonicalize(package_path)
        .with_context(|| format!("Failed to resolve package root {}", package_path.display()))?;

    // Collect bounded, canonical .py files without following symlinks.
    let mut py_files = Vec::new();
    let mut total_bytes = 0_u64;
    for entry in WalkDir::new(&canonical_root)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("py"))
    {
        let canonical_file = std::fs::canonicalize(entry.path())?;
        if !canonical_file.starts_with(&canonical_root) {
            continue;
        }
        crate::doc_engine::finder::ensure_source_file_size(&canonical_file)?;
        total_bytes = total_bytes.saturating_add(std::fs::metadata(&canonical_file)?.len());
        if py_files.len() >= 10_000 || total_bytes > 64 * 1024 * 1024 {
            return Err(anyhow::anyhow!(
                "Python package exceeds search resource limits"
            ));
        }
        py_files.push(canonical_file);
    }

    // Process files in parallel
    let file_results: Vec<Vec<SearchResult>> = py_files
        .par_iter()
        .filter_map(|file| search_file(file, &regex, &search_mode).ok())
        .collect();

    // Flatten and limit results
    let mut results = Vec::new();
    for file_result in file_results {
        for result in file_result {
            if results.len() >= limit {
                return Ok(results);
            }
            results.push(result);
        }
    }

    Ok(results)
}

// ===== Helper Functions =====

fn find_class_node<'a>(node: Node<'a>, class_name: &str, source: &'a [u8]) -> Option<Node<'a>> {
    if node.kind() == "class_definition" {
        if let Some(name_node) = node.child_by_field_name("name") {
            if name_node.utf8_text(source).ok() == Some(class_name) {
                return Some(node);
            }
        }
    }

    for child in node.children(&mut node.walk()) {
        if let Some(found) = find_class_node(child, class_name, source) {
            return Some(found);
        }
    }

    None
}

fn extract_method_info(
    method_node: Node,
    source: &[u8],
    include_private: bool,
) -> Option<MethodInfo> {
    let name_node = method_node.child_by_field_name("name")?;
    let name = name_node.utf8_text(source).ok()?.to_string();

    // Skip private methods if not requested (but keep dunder methods)
    if !include_private && name.starts_with('_') && !name.starts_with("__") {
        return None;
    }

    // Build signature
    let signature = build_signature(method_node, source)?;

    // Extract docstring
    let docstring = extract_first_docstring(method_node, source);

    let is_async = method_node
        .children(&mut method_node.walk())
        .any(|child| child.kind() == "async");

    Some(MethodInfo {
        name,
        signature,
        docstring,
        docstring_truncated: false,
        source: Some(method_node.utf8_text(source).ok()?.to_string()),
        line_start: method_node.start_position().row + 1,
        line_end: method_node.end_position().row + 1,
        is_staticmethod: false,
        is_classmethod: false,
        is_property: false,
        is_async,
        accessor: None,
        origin: None,
        inherited: false,
    })
}

fn extract_decorated_method(
    decorated_node: Node,
    source: &[u8],
    include_private: bool,
) -> Option<MethodInfo> {
    // Check decorators
    let mut is_staticmethod = false;
    let mut is_classmethod = false;
    let mut is_property = false;
    let mut accessor = None;

    let mut cursor = decorated_node.walk();
    let mut func_node = None;

    for child in decorated_node.children(&mut cursor) {
        match child.kind() {
            "decorator" => {
                if let Ok(decorator_text) = child.utf8_text(source) {
                    if decorator_text.contains("staticmethod") {
                        is_staticmethod = true;
                    } else if decorator_text.contains("classmethod") {
                        is_classmethod = true;
                    }
                    if decorator_text.trim() == "@property" {
                        is_property = true;
                        accessor = Some("getter".to_string());
                    } else if decorator_text.contains(".setter") {
                        is_property = true;
                        accessor = Some("setter".to_string());
                    } else if decorator_text.contains(".deleter") {
                        is_property = true;
                        accessor = Some("deleter".to_string());
                    } else if decorator_text.contains("overload") {
                        accessor = Some("overload".to_string());
                    }
                }
            }
            "function_definition" => {
                func_node = Some(child);
            }
            _ => {}
        }
    }

    if let Some(func_node) = func_node {
        let mut method_info = extract_method_info(func_node, source, include_private)?;
        method_info.is_staticmethod = is_staticmethod;
        method_info.is_classmethod = is_classmethod;
        method_info.is_property = is_property;
        method_info.accessor = accessor;
        method_info.source = decorated_node.utf8_text(source).ok().map(str::to_string);
        method_info.line_start = decorated_node.start_position().row + 1;
        method_info.line_end = decorated_node.end_position().row + 1;
        return Some(method_info);
    }

    None
}

fn extract_first_docstring(node: Node, source: &[u8]) -> Option<String> {
    let body = node.child_by_field_name("body")?;
    let mut cursor = body.walk();

    for child in body.children(&mut cursor) {
        if child.kind() == "expression_statement" {
            for expr_child in child.children(&mut child.walk()) {
                if expr_child.kind() == "string" {
                    if let Ok(text) = expr_child.utf8_text(source) {
                        // Clean up docstring (remove quotes)
                        let cleaned = text
                            .trim_start_matches("\"\"\"")
                            .trim_start_matches("'''")
                            .trim_start_matches('"')
                            .trim_start_matches('\'')
                            .trim_end_matches("\"\"\"")
                            .trim_end_matches("'''")
                            .trim_end_matches('"')
                            .trim_end_matches('\'')
                            .trim();
                        return Some(cleaned.to_string());
                    }
                }
            }
        }
    }

    None
}

fn build_signature(func_node: Node, source: &[u8]) -> Option<String> {
    let name = func_node
        .child_by_field_name("name")?
        .utf8_text(source)
        .ok()?;
    let params = func_node
        .child_by_field_name("parameters")?
        .utf8_text(source)
        .ok()?;

    let return_type = func_node
        .child_by_field_name("return_type")
        .and_then(|n| n.utf8_text(source).ok())
        .map(|s| format!(" -> {}", s.trim_start_matches("->")))
        .unwrap_or_default();

    let async_prefix = func_node
        .children(&mut func_node.walk())
        .any(|child| child.kind() == "async")
        .then_some("async ")
        .unwrap_or_default();
    Some(format!("{async_prefix}{name}{params}{return_type}"))
}

fn search_file(
    file_path: &Path,
    pattern: &Regex,
    search_mode: &SearchMode,
) -> Result<Vec<SearchResult>> {
    crate::doc_engine::finder::ensure_source_file_size(file_path)?;
    let source_code = std::fs::read_to_string(file_path)?;
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .context("Failed to set Python language")?;

    let tree = parser
        .parse(&source_code, None)
        .context("Failed to parse Python source")?;

    let mut results = Vec::new();
    search_node(
        tree.root_node(),
        source_code.as_bytes(),
        pattern,
        search_mode,
        file_path,
        None,
        &mut results,
    );

    Ok(results)
}

fn search_node(
    node: Node,
    source: &[u8],
    pattern: &Regex,
    search_mode: &SearchMode,
    file_path: &Path,
    current_class: Option<&str>,
    results: &mut Vec<SearchResult>,
) {
    match node.kind() {
        "class_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                if let Ok(class_name) = name_node.utf8_text(source) {
                    // Check if class name matches
                    if matches!(search_mode, SearchMode::Name | SearchMode::FullText)
                        && pattern.is_match(class_name)
                    {
                        let docstring = extract_first_docstring(node, source);
                        results.push(SearchResult {
                            file_path: file_path.to_path_buf(),
                            item_type: "class".to_string(),
                            item_name: class_name.to_string(),
                            class_name: None,
                            signature: None,
                            docstring,
                            line_number: node.start_position().row + 1,
                        });
                    }

                    // Search inside class
                    for child in node.children(&mut node.walk()) {
                        search_node(
                            child,
                            source,
                            pattern,
                            search_mode,
                            file_path,
                            Some(class_name),
                            results,
                        );
                    }
                }
            }
        }

        "function_definition" | "decorated_definition" => {
            let func_node = if node.kind() == "decorated_definition" {
                node.children(&mut node.walk())
                    .find(|c| c.kind() == "function_definition")
            } else {
                Some(node)
            };

            if let Some(func_node) = func_node {
                if let Some(name_node) = func_node.child_by_field_name("name") {
                    if let Ok(func_name) = name_node.utf8_text(source) {
                        let should_include = match search_mode {
                            SearchMode::Name => pattern.is_match(func_name),
                            SearchMode::Signature => {
                                if let Some(sig) = build_signature(func_node, source) {
                                    pattern.is_match(&sig)
                                } else {
                                    false
                                }
                            }
                            SearchMode::Docstring => {
                                if let Some(doc) = extract_first_docstring(func_node, source) {
                                    pattern.is_match(&doc)
                                } else {
                                    false
                                }
                            }
                            SearchMode::FullText => {
                                if let Ok(full_text) = func_node.utf8_text(source) {
                                    pattern.is_match(full_text)
                                } else {
                                    false
                                }
                            }
                        };

                        if should_include {
                            let signature = build_signature(func_node, source);
                            let docstring = extract_first_docstring(func_node, source);

                            results.push(SearchResult {
                                file_path: file_path.to_path_buf(),
                                item_type: if current_class.is_some() {
                                    "method"
                                } else {
                                    "function"
                                }
                                .to_string(),
                                item_name: func_name.to_string(),
                                class_name: current_class.map(|s| s.to_string()),
                                signature,
                                docstring,
                                line_number: func_node.start_position().row + 1,
                            });
                        }
                    }
                }
            }
        }

        _ => {
            // Continue searching children (but don't recurse into classes - handled above)
            if node.kind() != "class_definition" {
                for child in node.children(&mut node.walk()) {
                    search_node(
                        child,
                        source,
                        pattern,
                        search_mode,
                        file_path,
                        current_class,
                        results,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_class_methods() {
        let source = r#"
class MyClass:
    """A test class."""

    def __init__(self):
        pass

    def public_method(self, x: int) -> str:
        """A public method."""
        return str(x)

    def _private_method(self):
        """A private method."""
        pass

    @staticmethod
    def static_method():
        """A static method."""
        pass

    @classmethod
    def class_method(cls):
        """A class method."""
        pass

    @property
    def my_property(self):
        """A property."""
        return 42
"#;

        let methods = extract_class_methods(source, "MyClass", false).unwrap();

        // Should not include _private_method (include_private = false)
        assert_eq!(methods.len(), 5); // __init__, public_method, static_method, class_method, my_property

        let public_method = methods.iter().find(|m| m.name == "public_method").unwrap();
        assert!(public_method.signature.contains("int"));
        assert!(public_method.signature.contains("-> str"));
        assert_eq!(public_method.docstring.as_deref(), Some("A public method."));

        let static_method = methods.iter().find(|m| m.name == "static_method").unwrap();
        assert!(static_method.is_staticmethod);

        let class_method = methods.iter().find(|m| m.name == "class_method").unwrap();
        assert!(class_method.is_classmethod);

        let property = methods.iter().find(|m| m.name == "my_property").unwrap();
        assert!(property.is_property);
    }

    #[test]
    fn test_extract_class_info() {
        let source = r#"
class Parent:
    pass

class Child(Parent):
    """A child class."""

    def method(self):
        pass
"#;

        let info = extract_class_info(source, "Child").unwrap();
        assert_eq!(info.name, "Child");
        assert_eq!(info.docstring.as_deref(), Some("A child class."));
        assert_eq!(info.base_classes, vec!["Parent"]);
        assert_eq!(info.methods.len(), 1);
    }

    #[test]
    fn semantic_inheritance_is_complete_and_deduplicated() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("models.py");
        std::fs::write(
            &file,
            r#"
class Base:
    def shared(self):
        pass
    def base_only(self):
        pass

class Child(Base):
    def shared(self):
        pass
    def child_only(self):
        pass
"#,
        )
        .unwrap();

        let listing =
            extract_class_methods_with_inheritance(dir.path(), &file, "Child", false, true)
                .unwrap();
        let names = listing
            .methods
            .iter()
            .map(|method| method.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["shared", "child_only", "base_only"]);
        assert!(!listing.methods[0].inherited);
        assert!(listing.methods[2].inherited);
        assert_eq!(listing.methods[2].origin.as_deref(), Some("Base"));
        assert!(listing.unresolved_bases.is_empty());
    }

    #[test]
    fn property_accessors_are_complete_and_compact_when_requested() {
        let source = r#"
class Supply:
    @property
    def voltage(self):
        return self._voltage

    @voltage.setter
    def voltage(self, value):
        self._voltage = value
"#;

        let methods = extract_class_methods(source, "Supply", false).unwrap();
        assert_eq!(methods.len(), 2);
        assert_eq!(methods[0].accessor.as_deref(), Some("getter"));
        assert_eq!(methods[1].accessor.as_deref(), Some("setter"));
        assert_ne!(methods[0].line_start, methods[1].line_start);
        assert!(methods[0]
            .source
            .as_deref()
            .is_some_and(|source| source.starts_with("@property")));

        let compact = methods[0].clone().without_source();
        assert!(!serde_json::to_value(compact)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("source"));
    }

    #[test]
    fn subscripted_bases_and_async_methods_are_reported_correctly() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("generic.py");
        std::fs::write(
            &file,
            r#"
class Base:
    async def inherited(self):
        return 1

class Child(Base[int]):
    async def own(self):
        return 2
"#,
        )
        .unwrap();

        let listing =
            extract_class_methods_with_inheritance(dir.path(), &file, "Child", false, true)
                .unwrap();
        let own = listing
            .methods
            .iter()
            .find(|method| method.name == "own")
            .unwrap();
        let inherited = listing
            .methods
            .iter()
            .find(|method| method.name == "inherited")
            .unwrap();
        assert!(own.is_async);
        assert!(own.signature.starts_with("async own("));
        assert!(inherited.inherited);
        assert!(listing.unresolved_bases.is_empty());
    }

    #[test]
    fn test_search_by_name() {
        let source = r#"
def find_user(user_id):
    pass

def find_product(product_id):
    pass

def delete_user(user_id):
    pass
"#;

        let temp_dir = tempfile::tempdir().unwrap();
        let temp_file = temp_dir.path().join("test_search.py");
        std::fs::write(&temp_file, source).unwrap();

        let results = search_package(temp_dir.path(), "find_.*", SearchMode::Name, 10).unwrap();

        assert!(results.iter().any(|r| r.item_name == "find_user"));
        assert!(results.iter().any(|r| r.item_name == "find_product"));
        assert!(!results.iter().any(|r| r.item_name == "delete_user"));
    }
}
