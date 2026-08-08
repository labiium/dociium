use anyhow::{anyhow, Context, Result};
use regex::Regex;
use std::fs;
use walkdir::WalkDir;

use crate::doc_engine::{
    finder,
    types::{ItemDoc, SourceLocation},
};

#[derive(Debug)]
struct RequestedItem {
    item_name: String,
    kind: Option<String>,
    modules: Vec<String>,
}

#[derive(Debug)]
struct LocalCandidate {
    docs: String,
    signature: String,
    kind: String,
    file: std::path::PathBuf,
    line: u32,
}

/// Fetch documentation for a Rust item by reading locally downloaded source files.
///
/// This looks for the crate in the local cargo registry (or Rust sysroot for
/// standard library crates) and extracts `///` style documentation comments for
/// the requested item path.
///
/// # Errors
/// Returns an error when the operation cannot be completed.
#[expect(
    clippy::too_many_lines,
    reason = "the scan is a single bounded validation and extraction pass"
)]
pub fn fetch_local_item_doc(crate_name: &str, version: &str, item_path: &str) -> Result<ItemDoc> {
    let crate_root = finder::find_rust_crate_path(crate_name, version)?;
    let canonical_root = std::fs::canonicalize(&crate_root)?;
    let requested = parse_requested_item(crate_name, item_path)?;

    // Match an exact declaration name. The word boundary is important:
    // without it, a request for `Regex` can select `RegexBuilder`.
    let re = Regex::new(&format!(
        r"(?m)^[ \t]*(?P<sig>pub\s+(?P<kind>struct|enum|trait|fn|type)\s+(?:r#)?{}\b[^\n]*)",
        regex::escape(&requested.item_name)
    ))?;
    let mut scanned_files = 0_usize;
    let mut scanned_bytes = 0_u64;
    let mut candidates = Vec::new();

    for entry in WalkDir::new(&canonical_root)
        .follow_links(false)
        .into_iter()
        .filter_map(std::result::Result::ok)
    {
        if entry.path().extension().and_then(|s| s.to_str()) == Some("rs") {
            let file = std::fs::canonicalize(entry.path())?;
            if !file.starts_with(&canonical_root) {
                continue;
            }
            finder::ensure_source_file_size(&file)?;
            scanned_files = scanned_files.saturating_add(1);
            scanned_bytes = scanned_bytes.saturating_add(std::fs::metadata(&file)?.len());
            if scanned_files > 10_000 || scanned_bytes > 64 * 1024 * 1024 {
                return Err(anyhow!("Rust crate exceeds documentation scan limits"));
            }
            let content = fs::read_to_string(&file)
                .with_context(|| format!("Failed to read {}", file.display()))?;
            if !requested.modules.is_empty()
                && !source_path_matches_modules(&canonical_root, &file, &requested.modules)
            {
                continue;
            }

            for caps in re.captures_iter(&content) {
                let signature = caps
                    .name("sig")
                    .map(|m| m.as_str().trim().to_string())
                    .unwrap_or_default();
                let kind = caps
                    .name("kind")
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default();

                if requested
                    .kind
                    .as_deref()
                    .is_some_and(|expected| expected != kind)
                {
                    continue;
                }
                if !signature_is_usable(&signature) {
                    continue;
                }

                // Determine line number of the signature
                let sig_start = caps
                    .name("sig")
                    .ok_or_else(|| anyhow!("Local declaration match has no signature"))?
                    .start();
                let content_before_signature = content
                    .get(..sig_start)
                    .ok_or_else(|| anyhow!("Invalid declaration byte range"))?;
                let line = content_before_signature.lines().count().saturating_add(1);
                let docs = extract_preceding_rustdoc(&content, line.saturating_sub(1));
                if docs.trim().is_empty() {
                    continue;
                }

                candidates.push(LocalCandidate {
                    docs,
                    signature,
                    kind,
                    file: entry.path().to_path_buf(),
                    line: u32::try_from(line).context("Source line number exceeds u32")?,
                });
            }
        }
    }

    let candidate = match candidates.len() {
        1 => candidates
            .pop()
            .ok_or_else(|| anyhow!("Expected one local documentation candidate"))?,
        0 => {
            return Err(anyhow!(
                "No complete exact local documentation found for '{item_path}' in crate '{crate_name}'"
            ));
        }
        count => {
            return Err(anyhow!(
                "Ambiguous local documentation for '{item_path}' in crate '{crate_name}': {count} exact declarations"
            ));
        }
    };

    Ok(ItemDoc {
        path: item_path.to_string(),
        kind: candidate.kind,
        rendered_markdown: candidate.docs,
        source_location: Some(SourceLocation {
            file: candidate.file.to_string_lossy().into_owned(),
            line: candidate.line,
            column: 1,
            end_line: None,
            end_column: None,
        }),
        visibility: "public".to_string(),
        attributes: vec![],
        signature: Some(candidate.signature),
        examples: vec![],
        see_also: vec![],
    })
}

fn parse_requested_item(crate_name: &str, item_path: &str) -> Result<RequestedItem> {
    const KINDS: &[&str] = &["struct", "enum", "trait", "fn", "type"];

    let normalized = item_path.trim().replace("::", "/");
    let mut parts = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();

    if parts
        .first()
        .is_some_and(|part| part == crate_name || part == &crate_name.replace('-', "_"))
    {
        parts.remove(0);
    }
    let final_part = parts.pop().ok_or_else(|| anyhow!("Empty item path"))?;
    let (kind, item_name) = final_part
        .split_once('.')
        .filter(|(prefix, name)| KINDS.contains(prefix) && !name.is_empty())
        .map_or((None, final_part.as_str()), |(prefix, name)| {
            (Some(prefix.to_string()), name)
        });

    if !is_rust_identifier(item_name) {
        return Err(anyhow!("Invalid Rust item identifier '{item_name}'"));
    }
    if parts.iter().any(|part| !is_rust_identifier(part)) {
        return Err(anyhow!("Invalid module qualifier in '{item_path}'"));
    }

    Ok(RequestedItem {
        item_name: item_name.to_string(),
        kind,
        modules: parts,
    })
}

fn is_rust_identifier(value: &str) -> bool {
    let value = value.strip_prefix("r#").unwrap_or(value);
    let mut chars = value.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn source_path_matches_modules(
    crate_root: &std::path::Path,
    file: &std::path::Path,
    requested_modules: &[String],
) -> bool {
    let relative = file.strip_prefix(crate_root).unwrap_or(file);
    let mut source_modules = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .map(|component| component.trim_end_matches(".rs"))
        .filter(|component| !matches!(*component, "src" | "lib" | "main" | "mod"))
        .collect::<Vec<_>>();

    if source_modules
        .last()
        .is_some_and(|module| module.is_empty())
    {
        source_modules.pop();
    }
    requested_modules.len() <= source_modules.len()
        && source_modules
            .windows(requested_modules.len())
            .any(|window| {
                window
                    .iter()
                    .zip(requested_modules)
                    .all(|(actual, expected)| actual == expected)
            })
}

fn extract_preceding_rustdoc(content: &str, signature_line_index: usize) -> String {
    let lines = content.lines().collect::<Vec<_>>();
    let mut cursor = signature_line_index.min(lines.len());

    while let Some(attribute_start) = preceding_attribute_start(&lines, cursor) {
        cursor = attribute_start;
    }

    let docs_end = cursor;
    while cursor
        .checked_sub(1)
        .and_then(|index| lines.get(index))
        .is_some_and(|line| line.trim_start().starts_with("///"))
    {
        cursor = cursor.saturating_sub(1);
    }

    lines
        .get(cursor..docs_end)
        .unwrap_or_default()
        .iter()
        .map(|line| {
            line.trim_start()
                .strip_prefix("///")
                .unwrap_or_default()
                .trim()
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn preceding_attribute_start(lines: &[&str], end: usize) -> Option<usize> {
    if end == 0 {
        return None;
    }

    let mut balance = 0_usize;
    for (index, line) in lines.get(..end)?.iter().enumerate().rev() {
        let trimmed = line.trim();
        balance = balance
            .saturating_add(trimmed.chars().filter(|ch| *ch == ']').count())
            .saturating_sub(trimmed.chars().filter(|ch| *ch == '[').count());

        if trimmed.starts_with("#[") && balance == 0 {
            return Some(index);
        }
        if balance == 0 {
            return None;
        }
    }
    None
}

fn signature_is_usable(signature: &str) -> bool {
    let signature = signature.trim();
    !signature.is_empty()
        && !signature.ends_with(['(', '<', '=', ','])
        && signature.starts_with("pub ")
}

#[cfg(test)]
mod unit_tests {
    #![expect(
        clippy::unwrap_used,
        reason = "test assertions intentionally fail fast"
    )]

    use super::*;

    #[test]
    fn parses_rustdoc_kind_and_module_qualifiers() {
        let item = parse_requested_item("tokio", "tokio::task/struct.JoinHandle").unwrap();
        assert_eq!(item.item_name, "JoinHandle");
        assert_eq!(item.kind.as_deref(), Some("struct"));
        assert_eq!(item.modules, ["task"]);
    }

    #[test]
    fn recovers_docs_across_multiline_attributes() {
        let content = concat!(
            "/// Useful docs.\n",
            "#[cfg_attr(\n",
            "    feature = \"extra\",\n",
            "    derive(Debug),\n",
            ")]\n",
            "pub trait Useful {\n",
        );
        assert_eq!(extract_preceding_rustdoc(content, 5), "Useful docs.");
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        reason = "test assertions intentionally fail fast"
    )]

    #[cfg(feature = "integration-tests")]
    use super::*;

    #[cfg(feature = "integration-tests")]
    use std::fs;
    #[cfg(feature = "integration-tests")]
    use std::path::Path;
    #[cfg(feature = "integration-tests")]
    use tempfile::tempdir;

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
        setup_crate_with_sources(&[(
            "src/lib.rs",
            concat!(
                "/// Example struct\n",
                "pub struct MyStruct;\n\n",
                "/// Example function\n",
                "pub fn my_fn() {}\n",
            ),
        )])
    }

    #[cfg(feature = "integration-tests")]
    fn setup_crate_with_sources(sources: &[(&str, &str)]) -> (tempfile::TempDir, CargoHomeGuard) {
        let temp = tempdir().unwrap();
        let guard = CargoHomeGuard::set(temp.path());
        let crate_dir = temp
            .path()
            .join("registry")
            .join("src")
            .join("test-reg")
            .join("mycrate-0.1.0");
        for (relative_path, content) in sources {
            let path = crate_dir.join(relative_path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        (temp, guard)
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn fetches_struct_docs() {
        let _env_lock = finder::CARGO_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_dir, _guard) = setup_crate();
        let doc = fetch_local_item_doc("mycrate", "0.1.0", "mycrate::MyStruct").unwrap();
        assert_eq!(doc.kind, "struct");
        assert_eq!(doc.rendered_markdown, "Example struct");
        assert_eq!(doc.signature.as_deref(), Some("pub struct MyStruct;"));
        assert_eq!(doc.source_location.unwrap().line, 2);
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn fetches_function_docs() {
        let _env_lock = finder::CARGO_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_dir, _guard) = setup_crate();
        let doc = fetch_local_item_doc("mycrate", "0.1.0", "mycrate::my_fn").unwrap();
        assert_eq!(doc.kind, "fn");
        assert_eq!(doc.rendered_markdown, "Example function");
        assert!(doc.signature.unwrap().starts_with("pub fn my_fn"));
        assert_eq!(doc.source_location.unwrap().line, 5);
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn missing_item_errors() {
        let _env_lock = finder::CARGO_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_dir, _guard) = setup_crate();
        let err = fetch_local_item_doc("mycrate", "0.1.0", "mycrate::Missing").unwrap_err();
        assert!(
            err.to_string()
                .contains("No complete exact local documentation")
                || err.to_string().contains("not found")
                || err.to_string().contains("Failed to read cargo registry")
        );
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn exact_name_does_not_select_longer_identifier() {
        let _env_lock = finder::CARGO_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_dir, _guard) = setup_crate_with_sources(&[(
            "src/lib.rs",
            concat!(
                "/// A same-named trait must not satisfy a struct request.\n",
                "pub trait Regex {}\n\n",
                "/// Builder docs must not be selected.\n",
                "pub struct RegexBuilder;\n\n",
                "/// Exact Regex docs.\n",
                "#[derive(Clone)]\n",
                "pub struct Regex;\n",
            ),
        )]);

        let doc = fetch_local_item_doc("mycrate", "0.1.0", "struct.Regex").unwrap();
        assert_eq!(doc.kind, "struct");
        assert_eq!(doc.rendered_markdown, "Exact Regex docs.");
        assert_eq!(doc.signature.as_deref(), Some("pub struct Regex;"));
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn module_qualified_lookup_selects_matching_source_module() {
        let _env_lock = finder::CARGO_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_dir, _guard) = setup_crate_with_sources(&[
            (
                "src/alpha/widget.rs",
                "/// Alpha widget.\npub struct Widget;\n",
            ),
            (
                "src/beta/widget.rs",
                "/// Beta widget.\npub struct Widget;\n",
            ),
        ]);

        let doc = fetch_local_item_doc("mycrate", "0.1.0", "beta/struct.Widget").unwrap();
        assert_eq!(doc.rendered_markdown, "Beta widget.");
        assert!(doc
            .source_location
            .unwrap()
            .file
            .ends_with("src/beta/widget.rs"));
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn blank_local_extraction_errors_to_trigger_remote_fallback() {
        let _env_lock = finder::CARGO_HOME_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_dir, _guard) = setup_crate_with_sources(&[(
            "src/lib.rs",
            "#[derive(Clone)]\npub struct Undocumented;\n",
        )]);

        let err = fetch_local_item_doc("mycrate", "0.1.0", "struct.Undocumented").unwrap_err();
        assert!(err
            .to_string()
            .contains("No complete exact local documentation"));
    }
}
