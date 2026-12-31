# Repository Guidelines

## Project Structure & Module Organization

`session2memory` is a Python package that compiles local coding-agent sessions into HKS-ingestable memory output. Source code lives under `src/session2memory/`, with the Typer CLI entrypoint in `cli.py`. Adapter-specific parsing belongs in `src/session2memory/adapters/`; shared data contracts live in `models.py`, `pipeline.py`, `writer.py`, and related modules.

Tests live in `tests/`. Fixtures are under `tests/fixtures/`, golden output under `tests/golden/`, and HKS compatibility coverage under `tests/integration/`. The packaged OpenClaw skill is in `skills/session2memory/`. Generated local output belongs in `out/` and should not be treated as source.

## Build, Test, and Development Commands

- `uv run session2memory discover`: list supported local session stores before importing.
- `uv run session2memory import --date 2026-05-22 --workspace "$PWD" --output ./out/session-memory --dry-run`: inspect what would be scanned without writing output.
- `uv run session2memory import --date 2026-05-22 --output ./out/session-memory`: generate daily logs, evidence, and review queues.
- `uv run session2memory worklog last-week --output ./out/session-memory`: aggregate candidates from `session2memory.db` into `worklogs/`.
- `uv run session2memory sync --workspace "$PWD" --output ./out/session-memory`: merge promoted memory into harness context files.
- `uv run pytest -q`: run the full test suite.
- `uv run pytest tests/integration/test_hks_compatibility.py -q`: verify HKS-facing output contracts.
- `uv run ruff check .`: run lint and import-order checks.
- `uv run mypy src/session2memory`: run strict type checks.

### Rust CLI & Cutover

The native Rust workspace lives under `rust/` (`crates/s2m-*`, including `s2m-index` for `auto_stats` triggers, `.s2mv` SIMD/striped-`pread` vector sidecars, and `.s2mi` mmap inverted token sidecars). Production scripts (`scripts/nightly-auto.sh`, `scripts/daily-session-memory-to-hks.sh`) and `S2M Console.app` prefer `rust/target/release/session2memory` when executable and fall back to `uv run session2memory`. Set `SESSION2MEMORY_USE_PYTHON=1` for instant rollback to Python (or `SESSION2MEMORY_BIN=/path/to/bin` to override). In `scripts/nightly-auto.sh`, `SESSION2MEMORY_AUTO_SEMANTIC=1` without `SESSION2MEMORY_EMBED_API_URL` (env or `~/.config/session2memory/env`) also falls back to Python `uv run --extra semantic`.

On Rust, `auto run` supports wave-parallel LLM and embedding batches via `--llm-concurrency` / `SESSION2MEMORY_AUTO_LLM_CONCURRENCY` (default `4`) and `--embed-concurrency` / `SESSION2MEMORY_EMBED_CONCURRENCY` (default `4`). `scripts/nightly-auto.sh` passes `--llm-concurrency` only to the Rust binary branch (never on Python fallback). For `--rerank`, Rust uses `SESSION2MEMORY_RERANK_API_URL` first, then dynamically loads local `libonnxruntime` + cached `bge-reranker-v2-m3-int8` (`ort` `load-dynamic` + `tokenizers`, zero bundled runtime).

- `cargo build --release --manifest-path rust/Cargo.toml`: build the stripped release binary (`rust/target/release/session2memory`).
- `cargo test --workspace --manifest-path rust/Cargo.toml`: run Rust unit tests.
- `cargo clippy --workspace --all-targets --manifest-path rust/Cargo.toml -- -D warnings`: lint the Rust workspace.
- `session2memory auto optimize --store ~/.local/share/session2memory/store --json`: ensure the 5 SQLite performance indexes, install `auto_stats` triggers + `idx_auto_sessions_pending_v2`, run `ANALYZE` / `PRAGMA optimize`, and rebuild sidecar indexes (`search.s2mi`, `vectors.*.s2mv`). Add `--no-sidecars` to skip sidecar rebuilds.
- `session2memory auto serve --store ~/.local/share/session2memory/store`: persistent NDJSON console daemon used by `S2M Console.app` (`PersistentConsole` falls back to one-shot `Shell.run` for Python / older binaries).
- `uv run python rust/tests/parity_harness.py`: run differential parity checks (Python vs Rust) in an isolated temp HOME.
- `uv run python rust/tests/benchmark.py`: run performance, CPU, and RSS benchmarks (Python vs Rust).

## CodeGraph

This repo maintains a CodeGraph index (`.codegraph/`, gitignored). When
`codegraph_*` MCP tools are available, prefer them for structural questions.
Cursor loads the tool guide from `.cursor/rules/codegraph.mdc`. Use grep only
for literal strings, logs, and config values.

## Coding Style & Naming Conventions

Target Python 3.12. Keep code typed and compatible with strict mypy. Ruff is configured for `B`, `E`, `F`, `I`, and `UP` rules with a 100-character line limit.

Use snake_case for modules, functions, variables, and test names. Use PascalCase for classes and dataclasses. Keep adapter code source-specific; do not add cross-adapter conditionals unless the behavior is truly shared.

## Testing Guidelines

Add focused unit tests beside the behavior being changed, and add fixture or golden updates only when the serialized output contract intentionally changes. Test files should follow `tests/test_*.py`; integration tests belong in `tests/integration/`.

Run `uv run pytest -q`, `uv run ruff check .`, and `uv run mypy src/session2memory` before handing off changes.

## Commit & Pull Request Guidelines

Recent history uses concise Conventional Commit-style subjects such as `feat: add review CLI workflow`, `docs: clarify session2memory command workflow`, and `chore: bump version to 0.1.1`. Keep the subject specific and imperative.

Pull requests should describe the user-facing behavior change, list verification commands run, and call out any fixture, golden, or generated-output contract changes. Link the related issue or task when available.

## Agent-Specific Instructions

Do not ingest raw session stores directly into HKS. Generate `out/session-memory` first, then ingest that generated source from the HKS repo. Preserve provenance: raw paths belong in `evidence/index.jsonl`, while daily and review output should expose compact evidence identifiers only.

`session2memory sync` updates only the managed blocks in `AGENTS.md`, `CLAUDE.md`, and `.cursor/rules/session2memory-memory.mdc`. Keep this file aligned with `CLAUDE.md` when changing shared workflow or verification commands.
