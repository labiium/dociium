//! Semantic indexing and search for local Python packages.
//!
//! This module builds a lightweight semantic index for Python packages by
//! extracting public symbols (functions/classes), docstrings, and structural
//! metadata from local source files. The index provides cosine-similarity
//! search over TF‑IDF vectors derived from symbol names, docstrings, and
//! module context — enabling natural-language discovery of functionality.

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{anyhow, Context, Result};
use tree_sitter::{Node, Parser};
use walkdir::WalkDir;

use crate::shared_types::{SemanticReadHint, SemanticSearchResult};

const MAX_DOC_PREVIEW_CHARS: usize = 200;

/// Semantic index for a Python package.
#[derive(Debug)]
pub struct PythonSemanticIndex {
    package_name: String,
    package_root: PathBuf,
    entries: Vec<PythonSemanticEntry>,
    idf: HashMap<String, f32>,
}

#[derive(Debug, Clone)]
struct PythonSemanticEntry {
    name: String,
    name_lower: String,
    qualified_path: String,
    qualified_lower: String,
    module_path: String,
    kind: String,
    result_file: String,
    line: u32,
    doc_preview: Option<String>,
    signature: Option<String>,
    alias_of: Option<String>,
    canonical_path: String,
    read_target: String,
    read_path: String,
    read_method: Option<String>,
    vector: SemanticVector,
}

#[derive(Debug, Clone)]
struct SemanticVector {
    weights: HashMap<String, f32>,
    norm: f32,
}

impl SemanticVector {
    fn new(weights: HashMap<String, f32>) -> Self {
        Self { weights, norm: 1.0 }
    }

    fn apply_idf(&mut self, idf: &HashMap<String, f32>) {
        for (token, weight) in self.weights.iter_mut() {
            let idf_weight = idf.get(token).copied().unwrap_or(1.0);
            *weight *= idf_weight;
        }
        let norm = self
            .weights
            .values()
            .map(|v| v * v)
            .fold(0.0_f32, |acc, val| acc + val);
        self.norm = norm.sqrt().max(f32::EPSILON);
    }
}

impl PythonSemanticIndex {
    /// Build a semantic index for the given package root.
    pub fn build(package_name: &str, package_root: &Path) -> Result<Self> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .context("Unable to load tree-sitter grammar for Python")?;

        const MAX_INDEX_FILES: usize = 10_000;
        const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;

        let canonical_root = fs::canonicalize(package_root).with_context(|| {
            format!(
                "Failed to resolve Python package root {}",
                package_root.display()
            )
        })?;
        let mut entries = Vec::new();
        let mut pending_aliases = Vec::new();
        let mut indexed_files = 0usize;
        let mut indexed_bytes = 0u64;

        for entry in WalkDir::new(&canonical_root)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            if entry.path().extension().and_then(|s| s.to_str()) != Some("py") {
                continue;
            }
            let canonical_file = fs::canonicalize(entry.path()).with_context(|| {
                format!(
                    "Failed to resolve Python source file {}",
                    entry.path().display()
                )
            })?;
            if !canonical_file.starts_with(&canonical_root) {
                return Err(anyhow!(
                    "Python source file escapes package root: {}",
                    entry.path().display()
                ));
            }
            let metadata = fs::metadata(&canonical_file)?;
            if metadata.len() > crate::doc_engine::finder::MAX_PACKAGE_SOURCE_BYTES {
                return Err(anyhow!(
                    "Python source file exceeds the per-file size limit: {}",
                    entry.path().display()
                ));
            }
            indexed_files += 1;
            indexed_bytes = indexed_bytes.saturating_add(metadata.len());
            if indexed_files > MAX_INDEX_FILES || indexed_bytes > MAX_INDEX_BYTES {
                return Err(anyhow!(
                    "Python package exceeds semantic indexing resource limits"
                ));
            }

            let source = fs::read_to_string(&canonical_file).with_context(|| {
                format!(
                    "Failed to read Python source file {}",
                    entry.path().display()
                )
            })?;

            let tree = parser
                .parse(&source, None)
                .ok_or_else(|| anyhow!("Failed to parse {}", entry.path().display()))?;

            let lines: Vec<&str> = source.lines().collect();
            let current_module = module_path(package_name, &canonical_root, &canonical_file)?;
            let result_file = result_file_path(&canonical_root, &canonical_file)?;
            pending_aliases.extend(extract_alias_specs(
                &source,
                package_name,
                &current_module,
                &result_file,
            ));
            entries.extend(extract_entries(
                &tree,
                &source,
                &lines,
                package_name,
                &canonical_root,
                &canonical_file,
            )?);
        }

        resolve_aliases(&mut entries, pending_aliases);

        if entries.is_empty() {
            return Err(anyhow!(
                "No Python symbols discovered for package '{}'",
                package_name
            ));
        }

        let mut document_frequency: HashMap<String, usize> = HashMap::new();
        for entry in &entries {
            let mut seen = HashSet::new();
            for token in entry.vector.weights.keys() {
                if seen.insert(token.as_str()) {
                    *document_frequency.entry(token.clone()).or_insert(0) += 1;
                }
            }
        }

        let doc_count = entries.len() as f32;
        let mut idf = HashMap::with_capacity(document_frequency.len());
        for (token, df) in document_frequency {
            let weight = ((doc_count + 1.0) / (df as f32 + 1.0)).ln() + 1.0;
            idf.insert(token, weight);
        }

        for entry in entries.iter_mut() {
            entry.vector.apply_idf(&idf);
        }

        Ok(Self {
            package_name: package_name.to_string(),
            package_root: package_root.to_path_buf(),
            entries,
            idf,
        })
    }

    /// Execute a semantic search query, returning ranked results.
    pub fn search(&self, query: &str, limit: usize) -> Vec<SemanticSearchResult> {
        if query.trim().is_empty() || limit == 0 {
            return Vec::new();
        }

        let mut query_vector = build_text_vector(query, 1.0, 1.0);
        for (token, weight) in query_vector.iter_mut() {
            let idf_weight = self.idf.get(token).copied().unwrap_or(1.0);
            *weight *= idf_weight;
        }
        let query_norm = query_vector
            .values()
            .map(|v| v * v)
            .fold(0.0_f32, |acc, val| acc + val)
            .sqrt()
            .max(f32::EPSILON);
        let query_text = query.trim().to_lowercase();
        let normalized_query = normalize_symbol_query(&query_text);
        let query_symbol_tokens = split_identifier(query)
            .into_iter()
            .filter(|token| !is_stop_word(token))
            .collect::<HashSet<_>>();

        let mut scored: Vec<(f32, &PythonSemanticEntry)> = Vec::new();
        for entry in &self.entries {
            let mut dot = 0.0_f32;
            for (token, q_weight) in &query_vector {
                if let Some(doc_weight) = entry.vector.weights.get(token) {
                    dot += q_weight * doc_weight;
                }
            }
            let boost = lexical_boost(entry, &normalized_query, &query_symbol_tokens);
            if dot == 0.0 && boost <= 0.0 {
                continue;
            }
            let score = dot / (entry.vector.norm * query_norm) + boost;

            scored.push((score, entry));
        }

        scored.sort_by(|(a_score, a_entry), (b_score, b_entry)| {
            b_score
                .partial_cmp(a_score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a_entry.module_path.cmp(&b_entry.module_path))
                .then_with(|| a_entry.name.cmp(&b_entry.name))
        });

        scored
            .into_iter()
            .scan(HashSet::new(), |seen, (score, entry)| {
                if seen.insert(entry.canonical_path.clone()) {
                    Some(Some((score, entry)))
                } else {
                    Some(None)
                }
            })
            .flatten()
            .take(limit)
            .map(|(score, entry)| SemanticSearchResult {
                language: "python".to_string(),
                package: self.package_name.clone(),
                module_path: entry.module_path.clone(),
                item_name: entry.name.clone(),
                qualified_path: entry.qualified_path.clone(),
                kind: entry.kind.clone(),
                file: entry.result_file.clone(),
                line: entry.line,
                score,
                alias_of: entry.alias_of.clone(),
                read: SemanticReadHint {
                    target: entry.read_target.clone(),
                    package: self.package_name.clone(),
                    path: entry.read_path.clone(),
                    method: entry.read_method.clone(),
                },
                doc_preview: entry.doc_preview.clone(),
                signature: entry.signature.clone(),
                // Discovery stays compact; use get-implementation for code.
                source_preview: None,
            })
            .collect()
    }

    /// Return the on-disk root used for indexing.
    pub fn package_root(&self) -> &Path {
        &self.package_root
    }
}

fn lexical_boost(
    entry: &PythonSemanticEntry,
    normalized_query: &str,
    query_tokens: &HashSet<String>,
) -> f32 {
    let normalized_name = normalize_symbol_query(&entry.name_lower);
    let normalized_qualified = normalize_symbol_query(&entry.qualified_lower);
    let normalized_alias_target = entry.alias_of.as_deref().map(normalize_symbol_query);

    let mut boost = if normalized_name == normalized_query {
        0.75
    } else if normalized_qualified == normalized_query {
        0.7
    } else if normalized_query.len() >= 4 && normalized_qualified.ends_with(normalized_query) {
        0.58
    } else if normalized_query.len() >= 4 && normalized_name.contains(normalized_query) {
        0.3
    } else if normalized_query.len() >= 4 && normalized_qualified.contains(normalized_query) {
        0.18
    } else if normalized_query.len() >= 4
        && normalized_alias_target
            .as_deref()
            .is_some_and(|target| target.ends_with(normalized_query))
    {
        0.4
    } else {
        0.0
    };

    if !query_tokens.is_empty() {
        let path_tokens = split_identifier(&entry.qualified_path)
            .into_iter()
            .collect::<HashSet<_>>();
        let matches = query_tokens.intersection(&path_tokens).count();
        boost += 0.2 * (matches as f32 / query_tokens.len() as f32);
    }

    if entry.kind == "class" && normalized_name == normalized_query {
        boost += 0.1;
    }
    if entry.kind == "function" {
        // Top-level functions are generally the public entry point when a
        // query does not name a containing class.
        boost += 0.03;
    }
    if entry
        .qualified_path
        .split('.')
        .any(|segment| segment.starts_with('_') && !segment.starts_with("__"))
    {
        boost -= 0.1;
    }
    if entry.alias_of.as_deref().is_some_and(|target| {
        target
            .rsplit('.')
            .next()
            .is_some_and(|target_name| target_name == entry.name)
    }) {
        // A transparent same-name re-export is useful for qualified lookup,
        // but should not displace the canonical definition for generic intent.
        boost -= 0.2;
    }
    boost
}

fn extract_entries(
    tree: &tree_sitter::Tree,
    source: &str,
    lines: &[&str],
    package_name: &str,
    package_root: &Path,
    file_path: &Path,
) -> Result<Vec<PythonSemanticEntry>> {
    let mut entries = Vec::new();
    let module_path = module_path(package_name, package_root, file_path)?;
    let result_file = result_file_path(package_root, file_path)?;

    fn visit(
        node: Node,
        source: &str,
        lines: &[&str],
        module_path: &str,
        result_file: &str,
        enclosing_class: Option<&str>,
        entries: &mut Vec<PythonSemanticEntry>,
    ) -> Result<()> {
        match node.kind() {
            "class_definition" => {
                if let Some(entry) = build_entry(
                    node,
                    source,
                    lines,
                    enclosing_class.unwrap_or(module_path),
                    result_file,
                    "class",
                )? {
                    entries.push(entry);
                }

                let class_name = node
                    .child_by_field_name("name")
                    .and_then(|name| name.utf8_text(source.as_bytes()).ok())
                    .unwrap_or_default();
                let class_path = if let Some(parent) = enclosing_class {
                    format!("{parent}.{class_name}")
                } else {
                    format!("{module_path}.{class_name}")
                };
                if let Some(body) = node.child_by_field_name("body") {
                    for child in body.children(&mut body.walk()) {
                        visit(
                            child,
                            source,
                            lines,
                            module_path,
                            result_file,
                            Some(&class_path),
                            entries,
                        )?;
                    }
                }
            }
            "function_definition" => {
                if let Some(class_path) = enclosing_class {
                    if let Some(entry) =
                        build_entry(node, source, lines, class_path, result_file, "method")?
                    {
                        entries.push(entry);
                    }
                } else if let Some(entry) =
                    build_entry(node, source, lines, module_path, result_file, "function")?
                {
                    entries.push(entry);
                }
            }
            "decorated_definition" => {
                let is_property = node.children(&mut node.walk()).any(|child| {
                    child.kind() == "decorator"
                        && child
                            .utf8_text(source.as_bytes())
                            .is_ok_and(|decorator| decorator.trim() == "@property")
                });
                for child in node.children(&mut node.walk()) {
                    if child.kind() == "function_definition" {
                        if is_property {
                            if let Some(class_path) = enclosing_class {
                                if let Some(entry) = build_entry(
                                    child,
                                    source,
                                    lines,
                                    class_path,
                                    result_file,
                                    "property",
                                )? {
                                    entries.push(entry);
                                }
                            } else {
                                visit(
                                    child,
                                    source,
                                    lines,
                                    module_path,
                                    result_file,
                                    enclosing_class,
                                    entries,
                                )?;
                            }
                        } else {
                            visit(
                                child,
                                source,
                                lines,
                                module_path,
                                result_file,
                                enclosing_class,
                                entries,
                            )?;
                        }
                        break;
                    }
                }
            }
            _ => {
                let mut walk = node.walk();
                for child in node.children(&mut walk) {
                    visit(
                        child,
                        source,
                        lines,
                        module_path,
                        result_file,
                        enclosing_class,
                        entries,
                    )?;
                }
            }
        }
        Ok(())
    }

    visit(
        tree.root_node(),
        source,
        lines,
        &module_path,
        &result_file,
        None,
        &mut entries,
    )?;
    Ok(entries)
}

fn build_entry(
    node: Node,
    source: &str,
    lines: &[&str],
    containing_path: &str,
    result_file: &str,
    kind: &str,
) -> Result<Option<PythonSemanticEntry>> {
    let name_node = node
        .child_by_field_name("name")
        .ok_or_else(|| anyhow!("Missing name for Python {kind} definition"))?;
    let name = name_node
        .utf8_text(source.as_bytes())
        .unwrap_or("")
        .to_string();
    if name.is_empty() {
        return Ok(None);
    }

    let docstring = docstring_for_node(&node, source);
    let doc_preview = docstring
        .as_ref()
        .map(|d| trim_preview(d, MAX_DOC_PREVIEW_CHARS));

    let start_row = node.start_position().row;
    let line = (start_row + 1) as u32;
    let signature = lines
        .get(start_row)
        .map(|l| l.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut vector = HashMap::new();
    accumulate_identifier_tokens(&mut vector, &name, 1.6);
    accumulate_identifier_tokens(&mut vector, containing_path, 0.75);
    if let Some(sig) = &signature {
        accumulate_text_tokens(&mut vector, sig, 0.6);
    }
    if let Some(doc) = &docstring {
        accumulate_text_tokens(&mut vector, doc, 1.25);
    }
    // Capture context of enclosing module path as phrase.
    accumulate_text_tokens(&mut vector, &containing_path.replace('.', " "), 0.4);

    let qualified_path = format!("{}.{}", containing_path, name);
    let canonical_path = qualified_path.clone();
    let (read_target, read_path, read_method) = if matches!(kind, "method" | "property") {
        let class_name = containing_path
            .rsplit('.')
            .next()
            .unwrap_or(containing_path);
        (
            "class_method".to_string(),
            format!("{result_file}#{class_name}"),
            Some(name.clone()),
        )
    } else if kind == "class" {
        (
            "class_methods".to_string(),
            format!("{result_file}#{name}"),
            None,
        )
    } else {
        (
            "implementation".to_string(),
            format!("{result_file}#{name}"),
            None,
        )
    };

    Ok(Some(PythonSemanticEntry {
        name_lower: name.to_lowercase(),
        qualified_lower: qualified_path.to_lowercase(),
        name,
        qualified_path,
        module_path: containing_path.to_string(),
        kind: kind.trim_end_matches("_definition").to_string(),
        result_file: result_file.to_string(),
        line,
        doc_preview,
        signature,
        alias_of: None,
        canonical_path,
        read_target,
        read_path,
        read_method,
        vector: SemanticVector::new(vector),
    }))
}

#[derive(Debug)]
struct AliasSpec {
    module_path: String,
    public_name: String,
    target_path: String,
}

fn extract_alias_specs(
    source: &str,
    package_name: &str,
    current_module: &str,
    result_file: &str,
) -> Vec<AliasSpec> {
    let is_package_init = result_file.ends_with("__init__.py") || result_file == "__init__.py";
    let current_package = if is_package_init {
        current_module
    } else {
        current_module
            .rsplit_once('.')
            .map(|(parent, _)| parent)
            .unwrap_or(current_module)
    };
    let mut aliases = Vec::new();

    for line in source.lines() {
        if line.chars().next().is_some_and(char::is_whitespace) {
            continue;
        }
        let trimmed = line.split('#').next().unwrap_or(line).trim();
        if let Some(rest) = trimmed.strip_prefix("from ") {
            let Some((raw_module, raw_imports)) = rest.split_once(" import ") else {
                continue;
            };
            let target_module =
                resolve_import_module(package_name, current_package, raw_module.trim());
            for raw_import in raw_imports
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .split(',')
            {
                let imported = raw_import.trim();
                if imported.is_empty() || imported == "*" {
                    continue;
                }
                let (target_name, public_name, explicitly_aliased) =
                    if let Some((name, alias)) = imported.split_once(" as ") {
                        (name.trim(), alias.trim(), true)
                    } else {
                        (imported, imported, false)
                    };
                if (!explicitly_aliased && !is_package_init)
                    || target_name.starts_with('_')
                    || public_name.starts_with('_')
                {
                    continue;
                }
                aliases.push(AliasSpec {
                    module_path: current_module.to_string(),
                    public_name: public_name.to_string(),
                    target_path: format!("{target_module}.{target_name}"),
                });
            }
            continue;
        }

        // Resolve simple top-level aliases such as `PublicName = InternalName`.
        let Some((left, right)) = trimmed.split_once('=') else {
            continue;
        };
        let left = left.trim();
        let right = right.trim();
        if !is_python_identifier(left)
            || left.starts_with('_')
            || !right.split('.').all(is_python_identifier)
        {
            continue;
        }
        let target_path = if right.contains('.') {
            right.to_string()
        } else {
            format!("{current_module}.{right}")
        };
        aliases.push(AliasSpec {
            module_path: current_module.to_string(),
            public_name: left.to_string(),
            target_path,
        });
    }
    aliases
}

fn resolve_import_module(package_name: &str, current_package: &str, raw_module: &str) -> String {
    let relative_depth = raw_module.chars().take_while(|ch| *ch == '.').count();
    if relative_depth == 0 {
        return raw_module.to_string();
    }

    let mut base = current_package
        .split('.')
        .map(str::to_string)
        .collect::<Vec<_>>();
    for _ in 1..relative_depth {
        if base.len() > 1 {
            base.pop();
        }
    }
    let suffix = raw_module.trim_start_matches('.');
    if !suffix.is_empty() {
        base.extend(suffix.split('.').map(str::to_string));
    }
    let resolved = base.join(".");
    if resolved.starts_with(package_name) {
        resolved
    } else {
        format!("{package_name}.{resolved}")
    }
}

fn is_python_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn resolve_aliases(entries: &mut Vec<PythonSemanticEntry>, mut pending: Vec<AliasSpec>) {
    pending.sort_by(|a, b| {
        a.module_path
            .cmp(&b.module_path)
            .then_with(|| a.public_name.cmp(&b.public_name))
            .then_with(|| a.target_path.cmp(&b.target_path))
    });
    pending.dedup_by(|a, b| {
        a.module_path == b.module_path
            && a.public_name == b.public_name
            && a.target_path == b.target_path
    });

    loop {
        let mut remaining = Vec::new();
        let mut added = 0usize;
        for alias in pending {
            let qualified_path = format!("{}.{}", alias.module_path, alias.public_name);
            if qualified_path == alias.target_path
                || entries
                    .iter()
                    .any(|entry| entry.qualified_path == qualified_path)
            {
                continue;
            }
            let Some(target) = entries
                .iter()
                .find(|entry| entry.qualified_path == alias.target_path)
                .cloned()
            else {
                remaining.push(alias);
                continue;
            };

            let mut vector = HashMap::new();
            accumulate_identifier_tokens(&mut vector, &alias.public_name, 2.4);
            accumulate_identifier_tokens(&mut vector, &alias.module_path, 0.75);
            accumulate_identifier_tokens(&mut vector, &target.name, 1.0);
            accumulate_identifier_tokens(&mut vector, &target.canonical_path, 0.5);
            if let Some(signature) = &target.signature {
                accumulate_text_tokens(&mut vector, signature, 0.4);
            }
            if let Some(doc) = &target.doc_preview {
                accumulate_text_tokens(&mut vector, doc, 0.8);
            }

            entries.push(PythonSemanticEntry {
                name: alias.public_name.clone(),
                name_lower: alias.public_name.to_lowercase(),
                qualified_lower: qualified_path.to_lowercase(),
                qualified_path,
                module_path: alias.module_path,
                kind: "alias".to_string(),
                result_file: target.result_file,
                line: target.line,
                doc_preview: target.doc_preview,
                signature: target.signature,
                alias_of: Some(target.canonical_path.clone()),
                canonical_path: target.canonical_path,
                read_target: target.read_target,
                read_path: target.read_path,
                read_method: target.read_method,
                vector: SemanticVector::new(vector),
            });
            added += 1;
        }
        if added == 0 || remaining.is_empty() {
            break;
        }
        pending = remaining;
    }
}

fn docstring_for_node(node: &Node, source: &str) -> Option<String> {
    let body = node.child_by_field_name("body")?;
    let mut walk = body.walk();
    let mut first_child = body.children(&mut walk);
    let first = first_child.next()?;
    if first.kind() != "expression_statement" {
        return None;
    }
    let mut expr_walk = first.walk();
    for child in first.children(&mut expr_walk) {
        if child.kind() == "string" {
            let raw = child.utf8_text(source.as_bytes()).ok()?;
            return Some(clean_docstring(raw));
        }
    }
    None
}

fn clean_docstring(raw: &str) -> String {
    let trimmed = raw.trim();
    let inner = strip_delimited(trimmed).unwrap_or(trimmed);

    let lines: Vec<&str> = inner.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    if lines.len() == 1 {
        return lines[0].trim().to_string();
    }

    let mut min_indent: Option<usize> = None;
    for line in lines.iter().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        let leading = line.chars().take_while(|c| c.is_whitespace()).count();
        min_indent = Some(min_indent.map_or(leading, |acc| acc.min(leading)));
    }
    let indent = min_indent.unwrap_or(0);

    let mut result = Vec::with_capacity(lines.len());
    result.push(lines[0].trim().to_string());
    for line in lines.iter().skip(1) {
        result.push(trim_leading_chars(line, indent).trim_end().to_string());
    }
    result.join("\n").trim().to_string()
}

fn strip_delimited(trimmed: &str) -> Option<&str> {
    const DELIMS: [(&str, usize); 4] = [("\"\"\"", 3), ("'''", 3), ("\"", 1), ("'", 1)];
    for (delim, count) in DELIMS {
        if trimmed.starts_with(delim) && trimmed.ends_with(delim) && trimmed.len() >= count * 2 {
            let end = trimmed.len() - count;
            return Some(&trimmed[count..end]);
        }
    }
    None
}

fn trim_preview(doc: &str, max_chars: usize) -> String {
    if doc.chars().count() <= max_chars {
        return doc.to_string();
    }
    let mut preview: String = doc.chars().take(max_chars).collect();
    preview.push('…');
    preview
}

fn trim_leading_chars(value: &str, count: usize) -> &str {
    if count == 0 {
        return value;
    }
    match value.char_indices().nth(count) {
        Some((byte_index, _)) => &value[byte_index..],
        None => "",
    }
}

fn result_file_path(package_root: &Path, file: &Path) -> Result<String> {
    let rel = file
        .strip_prefix(package_root)
        .with_context(|| format!("{} is not under {}", file.display(), package_root.display()))?;
    Ok(rel
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/"))
}

fn module_path(package_name: &str, package_root: &Path, file: &Path) -> Result<String> {
    let rel = file
        .strip_prefix(package_root)
        .with_context(|| format!("{} is not under {}", file.display(), package_root.display()))?;

    let mut components: Vec<String> = Vec::new();
    for component in rel.components() {
        if let std::path::Component::Normal(name) = component {
            if let Some(part) = name.to_str() {
                components.push(part.to_string());
            }
        }
    }
    if let Some(last) = components.last() {
        if last == "__init__.py" {
            components.pop();
        }
    }
    if let Some(last) = components.last_mut() {
        if last.ends_with(".py") {
            let _ = last.split_off(last.len() - 3);
        }
    }
    let suffix = components
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();

    if suffix.is_empty() {
        Ok(package_name.to_string())
    } else {
        Ok(format!("{}.{}", package_name, suffix.join(".")))
    }
}

fn accumulate_identifier_tokens(target: &mut HashMap<String, f32>, ident: &str, weight: f32) {
    if ident.is_empty() {
        return;
    }
    let lower = ident.to_lowercase();
    *target.entry(lower.clone()).or_insert(0.0) += weight;

    for token in split_identifier(ident) {
        *target.entry(token).or_insert(0.0) += weight * 0.8;
    }
}

fn normalize_symbol_query(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect()
}

fn accumulate_text_tokens(target: &mut HashMap<String, f32>, text: &str, weight: f32) {
    let tokens = split_freeform(text);
    for token in tokens {
        if is_stop_word(&token) {
            continue;
        }
        *target.entry(token).or_insert(0.0) += weight;
    }
}

fn build_text_vector(text: &str, main_weight: f32, phrase_bonus: f32) -> HashMap<String, f32> {
    let mut vector = HashMap::new();
    let mut tokens = split_freeform(text);
    for token in split_identifier(text) {
        if !tokens.contains(&token) {
            tokens.push(token);
        }
    }
    for token in &tokens {
        if is_stop_word(token) {
            continue;
        }
        *vector.entry(token.clone()).or_insert(0.0) += main_weight;
    }
    for window in tokens.windows(2) {
        if window.iter().all(|tok| !is_stop_word(tok)) {
            let phrase = format!("{} {}", window[0], window[1]);
            *vector.entry(phrase).or_insert(0.0) += phrase_bonus;
        }
    }
    vector
}

fn split_identifier(ident: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in ident.chars() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                tokens.push(current.to_lowercase());
                current.clear();
            }
            continue;
        }
        if ch.is_uppercase() && !current.is_empty() {
            tokens.push(current.to_lowercase());
            current.clear();
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current.to_lowercase());
    }
    tokens
}

fn split_freeform(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_lowercase())
        .collect()
}

fn is_stop_word(token: &str) -> bool {
    matches!(
        token,
        "the"
            | "and"
            | "or"
            | "for"
            | "with"
            | "of"
            | "a"
            | "an"
            | "to"
            | "in"
            | "is"
            | "are"
            | "on"
            | "by"
            | "be"
            | "this"
            | "that"
            | "it"
            | "from"
            | "into"
            | "as"
            | "at"
            | "self"
            | "cls"
            | "returns"
            | "return"
            | "args"
            | "kwargs"
            | "true"
            | "false"
            | "none"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = fs::File::create(path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
    }

    #[test]
    fn indexes_and_searches_python_symbols() {
        let tmp = tempdir().unwrap();
        let pkg_root = tmp.path().join("sample_pkg");
        fs::create_dir_all(&pkg_root).unwrap();

        write_file(
            &pkg_root.join("__init__.py"),
            "from .account import register_user, deactivate_user\n",
        );
        write_file(
            &pkg_root.join("account.py"),
            r#"
class AccountManager:
    """High level helper coordinating account lifecycle events."""

    def create(self, email, password):
        """Provision a new account and send the onboarding email."""
        return {"email": email}

def register_user(email: str, password: str) -> dict:
    """Create a brand new user account and emit onboarding events."""
    return {"email": email}

def deactivate_user(user_id: str) -> None:
    """Disable an account and revoke all refresh tokens for security."""
    pass
"#,
        );

        let index = PythonSemanticIndex::build("sample_pkg", &pkg_root).unwrap();
        let results = index.search("create user account", 5);
        assert!(!results.is_empty());
        assert_eq!(results[0].item_name, "register_user");
        assert!(results[0]
            .doc_preview
            .as_ref()
            .unwrap()
            .contains("brand new user account"));
        assert_eq!(results[0].module_path, "sample_pkg.account");

        let deactivate = index
            .search("revoke refresh token", 5)
            .into_iter()
            .find(|res| res.item_name == "deactivate_user")
            .expect("expected deactivate_user result");
        assert!(deactivate.score > 0.0);
        assert!(deactivate
            .doc_preview
            .unwrap()
            .contains("revoke all refresh tokens"));

        let manager = index
            .search("lifecycle helper", 5)
            .into_iter()
            .find(|res| res.item_name == "AccountManager")
            .expect("expected AccountManager class");
        assert_eq!(manager.kind, "class");
        assert!(manager.doc_preview.unwrap().contains("lifecycle"));

        let method = index
            .search("onboarding email", 10)
            .into_iter()
            .find(|res| res.qualified_path.ends_with("AccountManager.create"))
            .expect("class method should be indexed");
        assert_eq!(method.kind, "method");
        assert_eq!(method.item_name, "create");
        assert!(method.source_preview.is_none());
    }

    #[test]
    fn cleans_docstrings_with_multibyte_indent_and_block_glyphs() {
        let cleaned = clean_docstring(
            "\"\"\"Summary\n\u{2003}\u{2003}▌ multibyte-indented detail\n\u{2003}\u{2003}second line\n\"\"\"",
        );

        assert_eq!(cleaned, "Summary\n▌ multibyte-indented detail\nsecond line");
    }

    #[test]
    fn trims_unicode_previews_on_char_boundaries() {
        let doc = "▌".repeat(MAX_DOC_PREVIEW_CHARS + 1);

        let preview = trim_preview(&doc, MAX_DOC_PREVIEW_CHARS);

        assert_eq!(preview.chars().count(), MAX_DOC_PREVIEW_CHARS + 1);
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn semantic_results_use_package_relative_files_without_temp_leaks() {
        let tmp = tempdir().unwrap();
        let pkg_root = tmp.path().join("unicode_pkg");
        fs::create_dir_all(&pkg_root).unwrap();
        let long_unicode = "▌".repeat(MAX_DOC_PREVIEW_CHARS + 1);

        write_file(&pkg_root.join("__init__.py"), "");
        write_file(
            &pkg_root.join("blocks.py"),
            &format!(
                r#"
def render_blocks():
    """Render block glyph previews.
    {long_unicode}
    """
    return "ok"
"#
            ),
        );

        let index = PythonSemanticIndex::build("unicode_pkg", &pkg_root).unwrap();
        let result = index
            .search("block glyph previews", 5)
            .into_iter()
            .find(|res| res.item_name == "render_blocks")
            .expect("expected render_blocks result");

        assert_eq!(result.file, "blocks.py");
        assert!(!Path::new(&result.file).is_absolute());
        assert!(!result
            .file
            .contains(&tmp.path().to_string_lossy().to_string()));
        assert!(!result.file.contains("unicode_pkg"));

        let preview = result.doc_preview.expect("expected doc preview");
        assert_eq!(preview.chars().count(), MAX_DOC_PREVIEW_CHARS + 1);
        assert!(preview.ends_with('…'));
        assert!(!preview.contains(&tmp.path().to_string_lossy().to_string()));
    }

    #[test]
    fn aliases_resolve_to_canonical_symbols_with_focused_read_hints() {
        let tmp = tempdir().unwrap();
        let pkg_root = tmp.path().join("sample_pkg");
        fs::create_dir_all(pkg_root.join("uncertainty")).unwrap();
        fs::create_dir_all(pkg_root.join("instruments")).unwrap();

        write_file(&pkg_root.join("__init__.py"), "");
        write_file(
            &pkg_root.join("uncertainty/__init__.py"),
            "from .quantity import Quantity\n",
        );
        write_file(
            &pkg_root.join("uncertainty/quantity.py"),
            r#"
class Quantity:
    def __float__(self) -> float:
        """Return the nominal value as a float."""
        return 1.0
"#,
        );
        write_file(
            &pkg_root.join("instruments/supply.py"),
            "from ..uncertainty import Quantity as MeasurementQuantity\n",
        );

        let index = PythonSemanticIndex::build("sample_pkg", &pkg_root).unwrap();
        let result = index
            .search("MeasurementQuantity", 5)
            .into_iter()
            .next()
            .expect("alias should be searchable");

        assert_eq!(result.item_name, "MeasurementQuantity");
        assert_eq!(result.kind, "alias");
        assert_eq!(
            result.alias_of.as_deref(),
            Some("sample_pkg.uncertainty.quantity.Quantity")
        );
        assert_eq!(result.read.target, "class_methods");
        assert_eq!(result.read.path, "uncertainty/quantity.py#Quantity");

        let float_method = index
            .search("Quantity __float__", 5)
            .into_iter()
            .next()
            .expect("dunder method should rank first");
        assert_eq!(float_method.item_name, "__float__");
        assert_eq!(float_method.read.target, "class_method");
        assert_eq!(float_method.read.method.as_deref(), Some("__float__"));
    }

    #[test]
    fn qualified_class_tokens_disambiguate_same_named_methods() {
        let tmp = tempdir().unwrap();
        let pkg_root = tmp.path().join("sample_pkg");
        fs::create_dir_all(&pkg_root).unwrap();
        write_file(&pkg_root.join("__init__.py"), "");
        write_file(
            &pkg_root.join("devices.py"),
            r#"
class WaveformGenerator:
    def get_output_state(self):
        return False

class PowerSupply:
    def get_output_state(self):
        return True
"#,
        );

        let index = PythonSemanticIndex::build("sample_pkg", &pkg_root).unwrap();
        let result = index
            .search("PowerSupply get_output_state", 2)
            .into_iter()
            .next()
            .unwrap();
        assert!(result
            .qualified_path
            .ends_with("PowerSupply.get_output_state"));
    }

    #[test]
    fn decorated_property_is_identified_as_an_attribute_not_a_method() {
        let tmp = tempdir().unwrap();
        let pkg_root = tmp.path().join("sample_pkg");
        fs::create_dir_all(&pkg_root).unwrap();
        write_file(&pkg_root.join("__init__.py"), "");
        write_file(
            &pkg_root.join("bench.py"),
            r#"
class Bench:
    @property
    def instruments(self) -> dict[str, object]:
        """Return instruments keyed by alias."""
        return {}
"#,
        );

        let index = PythonSemanticIndex::build("sample_pkg", &pkg_root).unwrap();
        let result = index
            .search("Bench instruments", 5)
            .into_iter()
            .find(|result| result.item_name == "instruments")
            .expect("property should be indexed");

        assert_eq!(result.kind, "property");
        assert_eq!(result.read.target, "class_method");
        assert_eq!(result.read.method.as_deref(), Some("instruments"));
    }
}
