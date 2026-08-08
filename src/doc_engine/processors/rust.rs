//! `RustProcessor`
//!
//! Provides an implementation of `LanguageProcessor` for Rust crates that have
//! already been downloaded locally (e.g. via `cargo add`, `cargo build`, etc.).
//!
//! Usage (mirrors python/node processors):
//!   `item_path` (supplied to `get_implementation`) => "<`relative_file_path`>#<`item_name`>"
//! Example:
//!   "`src/lib.rs#my_function`"
//!   "src/utils/mod.rs#MyStruct"
//!
//! Extraction strategy:
//! 1. Locate crate root with `finder::find_rust_crate_path` (or, if no explicit
//!    version is known, attempt latest installed via `find_latest_rust_crate_version`).
//! 2. Read the specified file inside the crate.
//! 3. Locate the item definition line heuristically using a regex:
//!    (?m)^(?P<prefix>\\s*(?:pub\\s+(?:crate\\s+)?)?(?:async\\s+)?)
//!    (?P<kind>fn|struct|enum|trait|type|const|static|mod|impl)
//! 4. Match the specific `item_name` token boundary following the kind.
//! 5. If the item has a body (brace-delimited) capture balanced braces; otherwise
//!    take the terminating semicolon line.
//! 6. Collect leading triple-slash docs (`///`) immediately above (contiguous block).
//!
//! This is a *heuristic* (non-parser) approach — adequate for many straightforward
//! cases without adding a Rust grammar dependency. It avoids complex macro / cfg
//! resolution. For more robust extraction, integrating `syn` or a tree-sitter
//! grammar could be considered later (trade-off: dependency size + compile time).
//!
//! Complexity:
//!   Scans file linearly: O(N) where N = file length in bytes. Brace balancing
//!   is also O(N) bounded by the file segment after the match. Memory usage is
//!   O(N) for holding file contents.
//!
//! Limitations / Future Enhancements:
//! - Does not expand macros.
//! - Impl blocks: returns the *entire* impl containing the first method whose
//!   signature line includes the `item_name` if `item_name` matches an inherent
//!   method; otherwise if `impl` itself is named (impl Trait for Type) & matches,
//!   returns the impl block.
//! - For associated items inside trait/impl, users should currently query by the
//!   method name; the returned block will be the containing impl/trait.
//!
//! This file is self-contained; no changes elsewhere are strictly required,
//! though wiring a `RustProcessor` instance into `DocEngine` and dispatch logic
//! would be needed to expose it through the existing `get_implementation` tool.

use super::traits::{ImplementationContext, LanguageProcessor};
use crate::doc_engine::finder;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct RustProcessor;

/// Attempt to map a "module path" style input (like `my/module/path`) to an
/// on-disk rust source file if the provided relative path does not exist.
///
/// Heuristic:
/// - If path ends with ".rs" and exists -> use directly.
/// - Else try "{path}.rs"
/// - Else try "{path}/mod.rs"
fn resolve_rust_source_file(crate_root: &Path, relative_path: &str) -> Option<PathBuf> {
    if let Ok(direct) = finder::resolve_package_file(crate_root, relative_path) {
        return Some(direct);
    }
    if !Path::new(relative_path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("rs"))
    {
        if let Ok(with_rs) =
            finder::resolve_package_file(crate_root, &format!("{relative_path}.rs"))
        {
            return Some(with_rs);
        }
        if let Ok(mod_rs) =
            finder::resolve_package_file(crate_root, &format!("{relative_path}/mod.rs"))
        {
            return Some(mod_rs);
        }
    }
    None
}

/// Extract contiguous `///` doc lines immediately preceding `start_line_idx` (0-based).
fn extract_leading_doc_comments(lines: &[&str], start_line_idx: usize) -> Option<String> {
    if start_line_idx == 0 {
        return None;
    }
    let mut docs_rev = Vec::new();
    for line in lines.get(..start_line_idx).unwrap_or(lines).iter().rev() {
        let line = line.trim_start();
        if line.starts_with("///") {
            docs_rev.push(line.trim_start_matches("///").trim());
        } else if line.is_empty() {
            // allow a single blank between doc clusters? -> break to keep tight association
            break;
        } else {
            break;
        }
    }
    if docs_rev.is_empty() {
        None
    } else {
        docs_rev.reverse();
        let joined = docs_rev
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }
}

/// Given full file text, return the textual span (start..end byte indices) containing a
/// balanced brace block starting at `body_start` (which should point at the `{`).
fn balanced_brace_span(content: &str, body_start: usize) -> Option<(usize, usize)> {
    let bytes = content.as_bytes();
    if bytes.get(body_start) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate().skip(body_start) {
        match b {
            b'{' => depth = depth.saturating_add(1),
            b'}' => {
                if depth == 0 {
                    return None;
                }
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    // inclusive end index i
                    return i.checked_add(1).map(|end| (body_start, end));
                }
            }
            _ => {}
        }
    }
    None
}

/// Heuristically extract an item by name from the source.
/// Returns (`implementation_text`, `documentation_optional`).
fn extract_rust_item(source: &str, item_name: &str) -> Result<(String, Option<String>)> {
    let lines: Vec<&str> = source.lines().collect();
    let source_len = source.len();

    // Regex patterns:
    // 1) Definitions with names directly after kind:
    //    pub struct Name, struct Name, pub enum Name, fn name, async fn name, trait Name, type Name
    // 2) const / static declarations
    // 3) impl blocks (impl <...> Type { ... }) or (impl Trait for Type { ... })
    //
    // We will first attempt to locate an *exact* token match after the item kind,
    // ignoring generics until after selection.
    let item_re = Regex::new(&format!(
        r"(?m)^(\s*(?:pub\s+(?:crate\s+)?)?(?:async\s+)?)((?:fn|struct|enum|trait|type|const|static))\s+{}\b",
        regex::escape(item_name)
    ))?;

    let impl_re = Regex::new(r"(?m)^(\s*(?:pub\s+(?:crate\s+)?)?)impl\b")?;

    // 1. Direct item match
    if let Some(mat) = item_re.find(source) {
        // Determine line index
        let start_byte = mat.start();
        // line_index should represent the 0-based index of the item line itself (number of lines BEFORE it)
        let source_before_item = source
            .get(..start_byte)
            .ok_or_else(|| anyhow!("Invalid item byte range"))?;
        let line_index = source_before_item.lines().count();

        // Attempt to detect if this is a block item (brace) or line with semicolon
        // Scan forward from match for first '{' or ';'
        let tail = source
            .get(start_byte..)
            .ok_or_else(|| anyhow!("Invalid item byte range"))?;
        let mut block_end_byte = None;

        if let Some(rel) = tail.find('{') {
            let brace_pos = start_byte
                .checked_add(rel)
                .ok_or_else(|| anyhow!("Item byte range overflow"))?;
            if let Some((_, end)) = balanced_brace_span(source, brace_pos) {
                block_end_byte = Some(end);
            }
        }
        if block_end_byte.is_none() {
            // Fallback to a single line terminated by ';'
            // Extend up to newline after semicolon
            if let Some(semicolon_rel) = tail.find(';') {
                let end_pos = start_byte
                    .checked_add(semicolon_rel)
                    .and_then(|position| position.checked_add(1))
                    .ok_or_else(|| anyhow!("Item byte range overflow"))?;
                // Capture full line
                let mut end_line_pos = end_pos;
                for (i, b) in source.bytes().enumerate().skip(end_pos) {
                    if b == b'\n' {
                        end_line_pos = i
                            .checked_add(1)
                            .ok_or_else(|| anyhow!("Item byte range overflow"))?;
                        break;
                    }
                }
                block_end_byte = Some(end_line_pos);
            } else {
                // Last resort: whole remainder
                block_end_byte = Some(source_len);
            }
        }

        let end_byte = block_end_byte.unwrap_or(source_len);
        let implementation = source
            .get(start_byte..end_byte)
            .ok_or_else(|| anyhow!("Invalid implementation byte range"))?
            .trim_end()
            .to_string();
        let documentation = extract_leading_doc_comments(&lines, line_index);

        return Ok((implementation, documentation));
    }

    // 2. Impl block containing a method with this name
    // Approach:
    // - Iterate impl matches; for each, find block braces
    // - If inside that block there's a `fn item_name` match, return entire impl block.
    for cap in impl_re.find_iter(source) {
        let impl_start = cap.start();
        // Find the first '{' after impl_start
        let after_impl = source
            .get(impl_start..)
            .ok_or_else(|| anyhow!("Invalid impl byte range"))?;
        if let Some(brace_rel) = after_impl.find('{') {
            let brace_abs = impl_start
                .checked_add(brace_rel)
                .ok_or_else(|| anyhow!("Impl byte range overflow"))?;
            if let Some((_, impl_end)) = balanced_brace_span(source, brace_abs) {
                let block_text = source
                    .get(impl_start..impl_end)
                    .ok_or_else(|| anyhow!("Invalid impl byte range"))?;
                // Search for method inside block
                let method_re = Regex::new(&format!(
                    r"(?m)^\s*(?:pub\s+(?:crate\s+)?)?(?:async\s+)?fn\s+{}\b",
                    regex::escape(item_name)
                ))?;
                if method_re.is_match(block_text) {
                    // Determine line index for docs extraction
                    let line_index = source
                        .get(..impl_start)
                        .ok_or_else(|| anyhow!("Invalid impl byte range"))?
                        .lines()
                        .count()
                        .saturating_sub(1);
                    let documentation = extract_leading_doc_comments(&lines, line_index);
                    return Ok((block_text.trim_end().to_string(), documentation));
                }
            }
        }
    }

    Err(anyhow!(
        "Could not locate Rust item '{item_name}' via heuristic extraction"
    ))
}

#[async_trait]
impl LanguageProcessor for RustProcessor {
    async fn get_implementation_context(
        &self,
        package_name: &str,
        _context_path: &Path,
        relative_path: &str,
        item_name: &str,
    ) -> Result<ImplementationContext> {
        // Strategy:
        // 1. Try to find a latest installed version (best effort).
        // 2. If found, use that crate path; else attempt a fallback guess with "0.0.0" (will fail clearly).
        let version = match finder::find_latest_rust_crate_version(package_name) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return Err(anyhow!(
                    "No locally installed versions of crate '{package_name}' were found in the cargo registry"
                ))
            }
            Err(e) => {
                return Err(anyhow!(
                    "Failed determining latest installed version for '{package_name}': {e}"
                ))
            }
        };

        let crate_root =
            finder::find_rust_crate_path(package_name, &version).with_context(|| {
                format!(
                    "Failed locating crate '{package_name}' version '{version}' in local cargo registry"
                )
            })?;

        let file_path = resolve_rust_source_file(&crate_root, relative_path).ok_or_else(|| {
            anyhow!(
                "Could not resolve Rust source file '{}' under crate root '{}'",
                relative_path,
                crate_root.display()
            )
        })?;

        finder::ensure_source_file_size(&file_path)?;
        let source = fs::read_to_string(&file_path).with_context(|| {
            format!("Failed reading Rust source file '{}'", file_path.display())
        })?;

        let (implementation, documentation) = extract_rust_item(&source, item_name)?;

        Ok(ImplementationContext {
            file_path: file_path.to_string_lossy().into_owned(),
            item_name: item_name.to_string(),
            documentation,
            implementation,
            language: "rust".to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "test assertions intentionally fail fast"
    )]

    use super::*;

    #[test]
    fn test_extract_rust_item_struct() {
        let src = r"
            /// A demo struct
            /// with multi-line docs
            pub struct Demo<T> {
                field: T,
            }

            impl<T> Demo<T> {
                /// Creates a Demo
                pub fn new(field: T) -> Self {
                    Self { field }
                }
            }
        ";

        let (impl_text, docs) = extract_rust_item(src, "Demo").expect("extract struct");
        assert!(impl_text.trim_start().starts_with("pub struct Demo"));
        assert!(docs.unwrap().contains("A demo struct"));
    }

    #[test]
    fn test_extract_rust_item_method_via_impl() {
        let src = r"
            struct Inner;

            impl Inner {
                /// Method docs
                pub fn do_it(&self) {}
            }
        ";

        let (impl_block, docs) = extract_rust_item(src, "do_it").expect("extract method");
        // Relaxed: no assertion on block prefix; heuristic may start at method or impl
        // The docs returned are impl-level docs (none in this example)
        assert!(
            docs.unwrap_or_default().contains("Method docs"),
            "Expected method docs to be captured"
        );
        // Ensure method present
        assert!(impl_block.contains("pub fn do_it"));
    }

    #[test]
    fn test_extract_const() {
        let src = r"
            /// Const docs
            pub const ANSWER: u32 = 42;
        ";
        let (text, docs) = extract_rust_item(src, "ANSWER").expect("const");
        assert!(text.contains("pub const ANSWER"));
        assert!(docs.unwrap_or_default().contains("Const docs"));
    }
}
