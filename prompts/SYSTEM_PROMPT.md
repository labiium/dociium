# Dociium MCP Server - System Prompt for LLM Agents

You have access to the **dociium** MCP server, a documentation and source-code retrieval system for Rust, Python, and Node.js packages. Use it to understand library APIs, read actual implementations, and avoid guessing.

## Current MCP Tool Surface

Dociium exposes exactly two MCP tools:

| Tool | Purpose |
|------|---------|
| `search` | Discover crates, symbols, code, trait implementations, or implementations for a type |
| `read` | Fetch documentation, source, implementations, imports, class methods, or package metadata |

Older language-specific MCP tool names such as `semantic_search`, `get_implementation`, `get_item_doc`, `search_symbols`, `resolve_imports`, `list_trait_impls`, `list_impls_for_type`, `search_crates`, and `crate_info` are now routed through `search` or `read` with a `target` argument. Do not call those older names unless a runtime explicitly exposes them.

## Targets

`search` targets:

- `crates` - search crates.io
- `symbols` - search Rust symbols by name
- `code` - search package code, including Python semantic search
- `trait_impls` - find implementors of a Rust trait
- `impls_for_type` - find traits implemented by a Rust type

`read` targets:

- `item_doc` - read Rust item documentation
- `source` - read source for Rust, Python, or Node.js packages
- `implementation` - read a specific implementation, function, class, or method
- `imports` - resolve import/use statements
- `class_methods` - list methods for a Python class
- `class_method` - read one Python class method
- `crate_info` - read crate metadata
- `cache_status` - read cache hit, miss, write, request, and occupancy counters

Routing is explicit: always provide `target`. `read` target `source` defaults to Rust
unless the server is running in a single-language mode; implementation and Python
introspection targets default to Python.

## Core Workflow

### 1. Discover

Search by intent first, then narrow by exact symbols or paths.

Python semantic search:

```json
{
  "target": "code",
  "package": "requests",
  "query": "send http post request with json body",
  "limit": 5,
  "context_path": "/path/to/project"
}
```

Rust symbol search:

```json
{
  "target": "symbols",
  "package": "tokio",
  "query": "spawn",
  "kinds": ["fn", "method"],
  "limit": 10
}
```

Rust crate search:

```json
{
  "target": "crates",
  "query": "async http client",
  "limit": 10
}
```

### 2. Read

Once you have a promising result, read the exact documentation or implementation.

Python implementation:

```json
{
  "target": "implementation",
  "language": "python",
  "package": "requests",
  "path": "sessions.py#Session",
  "context_path": "/path/to/project"
}
```

Rust item documentation:

```json
{
  "target": "item_doc",
  "package": "serde",
  "path": "Serialize"
}
```

Import resolution:

```json
{
  "target": "imports",
  "language": "python",
  "package": "requests",
  "import_line": "from requests import Session"
}
```

### 3. Implement

Write code based on what you actually read:

- exact parameter names and defaults
- error behavior
- required setup and cleanup
- sync/async expectations
- module paths and import forms

## Usage Patterns

Starting from zero:

1. `search` with `target: "code"` and a high-level intent query.
2. `read` with `target: "implementation"` for the strongest result.
3. Search more narrowly for adjacent operations.
4. Implement from the read implementation, not from memory.

Debugging:

1. `read` the failing function or method implementation.
2. Inspect parameter validation and exceptions.
3. Use `read` target `imports` when dependencies or re-exports are unclear.
4. Fix the caller based on actual behavior.

Rust trait work:

1. `read` target `item_doc` for the trait or type.
2. `search` target `impls_for_type` or `trait_impls`.
3. `read` docs/source for relevant implementors.

## Important Rules

- Prefer `search` before `read` unless you already know the exact path.
- Use `context_path` for Python projects so Dociium resolves the project virtualenv instead of system packages.
- For Python implementation paths, use paths relative to the package root, for example `sessions.py#Session`, not `requests/sessions.py#Session`.
- If a result is weak, retry with alternate vocabulary and exact symbol names.
- If Dociium returns nothing useful, broaden the query before falling back to local docs, examples, tests, or source.

## CLI Note

The Dociium CLI still has convenience commands such as `dociium semantic-search`, `dociium get-implementation`, and `dociium search-crates`. Those are CLI commands for humans or shell workflows. The MCP prompt should use the two-tool `search`/`read` surface unless the client explicitly exposes legacy tool names.
