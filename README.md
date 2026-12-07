# Dociium

Multi-language documentation and code discovery via the **Model Context Protocol (MCP)**.

Dociium enables AI assistants (Claude Desktop, Cline, etc.) to search and retrieve documentation and source code for Rust, Python, and Node.js packages—with semantic search, import resolution, and intelligent caching.

---

## ✨ Features

- **Rust**: Crate search (crates.io), documentation (docs.rs), trait implementations, symbol search
- **Python**: Semantic search, source code extraction, class method introspection, universal package manager support (pip, uv, poetry, pdm, conda)
- **Node.js**: Source code extraction with ESM/CJS support
- **Import Resolution**: Map `use`/`import`/`from` statements to source locations (Rust/Python/Node)
- **CLI + MCP Server**: Use as MCP server (stdio/HTTP) or invoke tools directly from command line
- **Smart Caching**: Multi-layer (in-memory LRU + disk) with metrics and TTL
- **Context-Aware**: Working directory support for monorepos and multi-virtualenv projects

---

## 🚀 Quick Start

### Install

```bash
# From crates.io
cargo install dociium

# From source
git clone https://github.com/labiium/dociium.git
cd dociium
cargo install --path .
```

### As MCP Server

Add to your MCP settings (e.g., Claude Desktop `claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "dociium": {
      "command": "dociium",
      "args": ["stdio"]
    }
  }
}
```

Then ask your assistant:
- "Search for async http clients on crates.io"
- "Show documentation for tokio::sync::Mutex"
- "Find Python functions for parsing JSON in the requests library"
- "What are all the methods on the Flask class?"

### As CLI Tool

```bash
# Rust crate search
dociium search-crates "async http"

# Python semantic search
dociium semantic-search requests "make http post request with json"

# Get every Python class method (no implicit ten-item cap)
dociium list-class-methods flask "app.py#Flask"

# Include package-local inherited methods and paginate explicitly
dociium list-class-methods flask "app.py#Flask" --inherited --limit 20 --offset 0

# Include method source text only when it is actually needed
dociium list-class-methods flask "app.py#Flask" --source

# Get implementation
dociium get-implementation --language python requests "sessions.py#Session"

# Cache statistics
dociium cache-stats
```

---

## 🧰 MCP Tool Surface

Dociium exposes exactly two MCP tools so agent context is spent on the
documentation workflow instead of a long list of language-specific helpers.
Direct CLI subcommands remain available for manual use.

| Tool | Description | Example |
|------|-------------|---------|
| `search` | Search crates, symbols, code, trait impls, or type impls | MCP |
| `read` | Fetch docs, source, implementations, imports, class methods, or metadata | MCP |

`search` targets: `crates`, `symbols`, `code`, `trait_impls`, `impls_for_type`.

`read` targets: `item_doc`, `source`, `implementation`, `imports`, `class_methods`, `class_method`, `crate_info`, `cache_status`.

`read` with `{"target":"cache_status"}` returns read-only `hits`, `misses`,
`writes`, and `requests` counters plus cache occupancy. This can verify a cold
lookup (`misses` and `writes` increase) followed by a warm replay (`hits`
increases while `writes` stays fixed). Counters are process-local and reset on
engine startup or a full cache clear.

Routing is explicit: always provide `target`. `read` target `source` defaults to
Rust unless the server is running in a single-language mode; implementation and
Python introspection targets default to Python.

Specialized language operations are routed through those two tools. For
example, Python semantic search is `search` with target `code`, and Rust item
documentation is `read` with target `item_doc`.

### Version 2 MCP/API migration

Version 2 makes the `search` and `read` wire schemas strict tagged unions.
Every request must include an explicit `target`, and target-specific fields
must be used exactly as documented. Python semantic search no longer sends a
`language` field because `target: "code"` identifies the language. The public
Rust `SearchParams` and `ReadParams` types also changed to match the wire
schema; downstream Rust callers must migrate their struct construction to the
corresponding enum variant.

---

## 🔎 Python Semantic Search

The standout feature for Python developers. Search packages using natural language:

```bash
dociium semantic-search requests "create session with retry logic"
```

**How it works:**
- TF-IDF scoring over symbol names, docstrings, signatures, and module paths
- Indexes functions, classes, and methods (including decorated methods) from installed packages
- Resolves static aliases and package re-exports to their canonical definitions
- Applies exact symbol-path/name boosts, public-API preference, deterministic ties, and canonical-target deduplication
- First search builds index (0.5-3s), subsequent searches <10ms
- Results are compact discovery records with relevance scores, signatures, docstring previews, source locations, and a ready-to-use `read` request; source text is fetched only through that focused reader

Class-method reads return an envelope containing `total`, `showing`, `offset`,
`truncated`, `next_offset`, and `methods`. Omitting `limit` returns all unique
direct methods. `include_inherited` adds package-local base-class methods and
marks each inherited entry with its `origin`; external or ambiguous bases are
reported in `unresolved_bases` rather than guessed. Method source is compact by
default and can be requested with `include_source`.

HTTP implementation reads are line-paginated. They return at most 200 lines by
default and include `truncated` plus `next_offset_lines`; callers can continue
with `offset_lines` and can request up to 1000 lines with `max_lines`.

**MCP JSON-RPC:**
```json
{
  "method": "tools/call",
  "params": {
    "name": "search",
    "arguments": {
      "target": "code",
      "package": "requests",
      "query": "send authenticated http request",
      "limit": 5
    }
  }
}
```

**Score interpretation:**
- 0.9+: Excellent match
- 0.7-0.9: Good match
- 0.5-0.7: Moderate relevance
- <0.5: Weak match

---

## 🐍 Python Package Discovery

Works with **any** Python package manager—no pip required!

**Multi-level fallback strategy:**

1. **Environment variables** (highest priority)
   - `DOC_PYTHON_PACKAGE_PATH_<PKG>` or `DOC_PYTHON_PACKAGE_PATH`

2. **Native introspection** (pure Rust, no Python runtime needed)
   - Scans virtual environments: `.venv`, `venv`, `$VIRTUAL_ENV`
   - Checks user site-packages: `~/.local/lib/python*/site-packages`
  - Scans system locations: `/usr/local/lib`, `/usr/lib`, `/opt/venv/lib`, `/opt/homebrew/lib`

3. **pip show** (if pip available)

4. **uv pip show** (if uv available)

5. **Direct filesystem scan** (last resort)

**Supported package managers:**
- pip
- uv
- poetry
- pdm
- conda
- pipenv
- Any tool that installs to standard site-packages

**Context-aware resolution:**
Use `context_path` parameter to target specific project virtualenvs:

```bash
dociium semantic-search --context /path/to/project mypackage "find something"
```

---

## 🧩 Import Resolution

Resolve import/use statements to their source locations:

**Rust:**
```rust
use tokio::sync::Mutex;
use std::collections::HashMap;
```

**Python:**
```python
from requests import Session
from requests.adapters import HTTPAdapter
```

**Node.js:**
```javascript
import { Router } from 'express';
import * as utils from './utils.js';
```

Returns file paths and line numbers for each imported symbol.

**Limitations:**
- Best-effort heuristics (not a full compiler)
- Macro-expanded items (Rust) not resolved
- Dynamic imports (Python `__getattr__`) not detected
- Complex re-export chains may be incomplete

---

## 🗄️ Caching

**Multi-layer architecture:**

| Layer | Storage | Purpose |
|-------|---------|---------|
| Memory LRU | In-process | Hot crate docs, versions |
| Disk (items) | Gzipped files | Individual Rust item docs |
| Disk (indexes) | JSON | Parsed search-index.js |
| Import cache | In-process LRU+TTL | Import resolution (5min TTL) |
| Semantic index | In-process | Python package TF-IDF vectors |

**Cache metrics:**
```bash
dociium cache-stats
```

Returns hit rates, miss rates, evictions, total entries, and oldest entry age.

**Cache management:**
```bash
# Clear all caches
dociium clear-cache

# Clear specific crate
dociium clear-cache --crate-name tokio

# Remove expired entries
dociium cleanup-cache
```

---

## ⚙️ Configuration

### Cache Directory

Priority:
1. CLI flag: `--cache-dir <path>`
2. Env: `RDOCS_CACHE_DIR`
3. Platform default: `$XDG_CACHE_HOME/dociium` (Linux), `~/Library/Caches/dociium` (macOS)
4. Fallback: `./.dociium-cache`

### Working Directory

Set programmatically when embedding:

```rust
use dociium::doc_engine::{DocEngine, DocEngineOptions};
use std::path::PathBuf;

let options = DocEngineOptions {
    working_dir: Some(PathBuf::from("/path/to/project")),
};
let engine = DocEngine::new_with_options("./cache", options).await?;
```

Or use `context_path` in tool calls (resolved relative to working directory).

### Environment Overrides

Force package locations:

```bash
export DOC_PYTHON_PACKAGE_PATH_requests=/custom/path/to/requests
export DOC_NODE_PACKAGE_PATH_express=/custom/path/to/express
```

### Mesurii Bench profile

The production Bench profile enables every supported documentation and
indexing handler. It is the default, and can be selected explicitly with
`DOCIIUM_LANGUAGE_MODE=all`:

```bash
DOCIIUM_LANGUAGE_MODE=all dociium stdio
dociium profile
```

`dociium profile` prints the configured component profile using the same
resolver as the MCP server. The live MCP/admin profile is versioned as
`mesurii.component-profile.v1` and contains the effective mode, supported
languages (`rust`, `python`, and `node`), indexing handlers, readiness, gates,
and `approval_required: false`. A full `all` configuration is named
`mesurii-bench`; legacy single-language configurations are named
`dociium-language`. The manifest describes runtime capabilities; it is not an
authorization allowlist. Existing `rust`, `python`, and `node` single-language
modes remain available for local deployments.

### HTTP Server Mode

Run as HTTP server instead of stdio:

```bash
dociium http --listen 127.0.0.1:7777
```

Options:
- `--listen <addr:port>`: Bind address (default `127.0.0.1:8080`)
- `--path <path>`: Endpoint prefix (default `/mcp`)
- `--keep-alive <n>`: SSE ping interval in seconds (0=disabled)
- `--stateless`: Disable per-session state

---

## 🔐 Security

- **Path sanitization**: All file paths validated and normalized
- **Input validation**: Length and charset checks on crate names, versions, queries
- **Timeout protection**: All network calls have configurable timeouts
- **No shell execution**: All external commands use structured APIs (no `eval`)
- **Safe parsing**: Fallback-based parsing prevents crashes on malformed data

---

## 🧪 Testing

```bash
# All tests
cargo test

# With network tests (requires internet)
ENABLE_NETWORK_TESTS=1 cargo test

# Linting
cargo clippy --all-targets -- -D warnings

# Format check
cargo fmt --check
```

Test coverage:
- Integration tests for all MCP tools
- Unit tests for cache, search, import resolution
- Network tests (gated by env var)
- Cache metrics validation

---

## 📈 Roadmap

**Near-term:**
- Real Rust source snippet extraction (currently placeholder)
- Improved multi-hop import resolution
- Richer cache eviction policies
- Performance metrics export (Prometheus/OpenTelemetry)

**Medium-term:**
- Python `__all__` and re-export handling
- Node.js barrel file resolution
- Pluggable search backends (Tantivy integration)
- Persistent import cache

**Long-term:**
- Full rustdoc JSON ingestion
- Language server protocol (LSP) integration
- Multi-language semantic search
- Distributed cache sharing

---

## 🛠️ Development

```bash
# Clone and build
git clone https://github.com/labiium/dociium.git
cd dociium
cargo build --release

# Run as stdio MCP server
./target/release/dociium stdio

# Run as HTTP server
./target/release/dociium http --listen 127.0.0.1:7777

# Direct CLI usage
./target/release/dociium search-crates tokio
```

---

## 📜 License

Dual-licensed under **MIT OR Apache-2.0**.

See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE) for details.

---

## 🙌 Contributing

Contributions welcome! Please:

1. Open an issue describing the enhancement or fix
2. Include tests (integration and/or unit)
3. Keep MCP schemas small and well documented
4. Run `cargo clippy` and `cargo fmt` before submitting

---

**Dociium** - Keep your AI assistant grounded in real code and documentation.

Built by [Labiium](https://github.com/labiium) with ❤️
