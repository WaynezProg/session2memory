# CLAUDE.md

Guidance for Claude Code when working in this repository. Shared contributor
rules also live in `AGENTS.md`; keep both in sync when changing workflow or
verification commands.

## What this repo is

`session2memory` compiles local coding-agent sessions into HKS-ingestable memory
output. It is a local memory compiler, not a shared memory service. Do not ingest
raw session stores into HKS; generate `out/session-memory` (or your chosen
`--output` tree) first, then ingest generated Markdown from the HKS repo.

## Project structure

Source lives under `src/session2memory/` (`cli.py` entrypoint, adapters in
`adapters/`, shared contracts in `models.py`, `pipeline.py`, `writer.py`).
Tests are in `tests/`; fixtures in `tests/fixtures/`; golden output in
`tests/golden/`; HKS contracts in `tests/integration/`. Packaged skill:
`skills/session2memory/`. Generated local output belongs in `out/` — not source.

## Common commands

```bash
uv run session2memory discover
uv run session2memory import --date 2026-05-22 --workspace "$PWD" --output ./out/session-memory --dry-run
uv run session2memory import --date 2026-05-22 --output ./out/session-memory
uv run session2memory worklog last-week --output ./out/session-memory
uv run session2memory sync --workspace "$PWD" --output ./out/session-memory
uv run pytest -q
uv run pytest tests/integration/test_hks_compatibility.py -q
uv run ruff check .
uv run mypy src/session2memory
```

Before handoff: `uv run pytest -q`, `uv run ruff check .`, and
`uv run mypy src/session2memory`.

## Rust CLI & cutover

The native Rust workspace lives under `rust/` (`crates/s2m-*`, including
`s2m-index` for `auto_stats` triggers, `.s2mv` SIMD/striped-`pread` vector
sidecars, and `.s2mi` mmap inverted token sidecars). Production
scripts (`scripts/nightly-auto.sh`, `scripts/daily-session-memory-to-hks.sh`) and
`S2M Console.app` prefer `rust/target/release/session2memory` when executable
and fall back to `uv run session2memory`. Set `SESSION2MEMORY_USE_PYTHON=1` for
instant rollback to Python (or `SESSION2MEMORY_BIN=/path/to/bin` to override).
In `scripts/nightly-auto.sh`, `SESSION2MEMORY_AUTO_SEMANTIC=1` without
`SESSION2MEMORY_EMBED_API_URL` (env or `~/.config/session2memory/env`) also
falls back to Python `uv run --extra semantic`.

On Rust, `auto run` supports wave-parallel LLM and embedding batches via
`--llm-concurrency` / `SESSION2MEMORY_AUTO_LLM_CONCURRENCY` (default `4`) and
`--embed-concurrency` / `SESSION2MEMORY_EMBED_CONCURRENCY` (default `4`).
`scripts/nightly-auto.sh` passes `--llm-concurrency` only to the Rust binary
branch (never on Python fallback). `S2M Console.app` talks to `auto serve`
over a persistent NDJSON daemon (`PersistentConsole`) when using the Rust
binary and falls back to one-shot `Shell.run` otherwise. For `--rerank`, Rust
uses `SESSION2MEMORY_RERANK_API_URL` first, then dynamically loads local
`libonnxruntime` + cached `bge-reranker-v2-m3-int8` (`ort` `load-dynamic` +
`tokenizers`, zero bundled runtime).

```bash
cargo build --release --manifest-path rust/Cargo.toml
cargo test --workspace --manifest-path rust/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path rust/Cargo.toml -- -D warnings
session2memory auto optimize --store ~/.local/share/session2memory/store --json
session2memory auto optimize --store ~/.local/share/session2memory/store --no-sidecars --json
session2memory auto serve --store ~/.local/share/session2memory/store
uv run python rust/tests/parity_harness.py
uv run python rust/tests/benchmark.py
```

## CodeGraph

This repo maintains a CodeGraph index (`.codegraph/`, gitignored). When the
`codegraph_*` MCP tools are available, prefer them for structural questions
(definitions, callers, impact, traces). Cursor loads the full guide from
`.cursor/rules/codegraph.mdc`. Use grep only for literal strings, logs, and
config values.

## Coding style

Python 3.12, strict mypy, Ruff (`B`, `E`, `F`, `I`, `UP`), 100-character lines.
snake_case for modules/functions; PascalCase for classes. Keep adapter code
source-specific; avoid cross-adapter conditionals unless behavior is truly shared.

## Session memory sync

`session2memory sync` merges promoted memory into harness context files using
`<!-- session2memory:sync-start -->` … `<!-- session2memory:sync-end -->` blocks
only. Default targets: `AGENTS.md`, `CLAUDE.md`, and
`.cursor/rules/session2memory-memory.mdc`. Preserve all content outside those
markers.

## Provenance and safety

Raw paths belong in `evidence/index.jsonl`. Daily and review output expose
compact evidence identifiers only. Claude Code provider metadata may be recorded
under `~/.local/share/session2memory/`; import reads it for Claude evidence rows
but does not infer provider/model from transcript text.
