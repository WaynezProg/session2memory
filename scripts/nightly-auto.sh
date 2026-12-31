#!/usr/bin/env bash
# Unattended maintenance: scan, compress/archive, curate memory, export.
# Meant for a nightly launchd/cron job; safe to run by hand. Each run writes its JSON
# report under <store>/logs and keeps the 60 most recent.
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage: scripts/nightly-auto.sh [--dry-run] [extra `session2memory auto run` options]

Environment overrides:
  SESSION2MEMORY_AUTO_STORE           persistent store (default ~/.local/share/session2memory/store)
  SESSION2MEMORY_AUTO_MAX_LLM_CALLS   curation call budget per run (default 40)
  SESSION2MEMORY_AUTO_MAX_RECONCILE_CALLS  calls spent looking for contradicting or repeated
                                      memories per run (default 20; 0 turns it off)
  SESSION2MEMORY_AUTO_MAX_RETOPIC_CALLS  calls spent before that on filing memory under
                                      topics per run (default 12; 0 turns it off)
  SESSION2MEMORY_AUTO_CURATE_SCOPE    scopes to curate, space separated (default: coding);
                                      "all" curates OpenClaw agents' sessions too
  SESSION2MEMORY_AUTO_SEMANTIC        1 = install the `semantic` extra and keep embeddings
                                      current for `auto search` (local models, ~3 GB once)
  SESSION2MEMORY_AUTO_INDEX_CMD       command run after export; {memory_dir} is substituted
  SESSION2MEMORY_AUTO_LLM_CMD         curation command (prompt on stdin)
  SESSION2MEMORY_AUTO_LLM_CONCURRENCY parallel LLM calls per wave on Rust (default 4)
  SESSION2MEMORY_EMBED_CONCURRENCY    parallel embedding API batches on Rust (default 4)
  SESSION2MEMORY_BIN                  explicit session2memory executable override
  SESSION2MEMORY_USE_PYTHON           1 = force Python fallback via \`uv run session2memory\`
  OPENCLAW_STATE_DIR                  OpenClaw state directory, for its agents' sessions
USAGE
}

case "${1:-}" in
  -h|--help) usage; exit 0 ;;
esac

has_embed_api_url() {
  if [ -n "${SESSION2MEMORY_EMBED_API_URL:-}" ]; then
    return 0
  fi
  local env_file="$HOME/.config/session2memory/env"
  if [ -f "$env_file" ] && grep -Eq '^[[:space:]]*(export[[:space:]]+)?SESSION2MEMORY_EMBED_API_URL=["'"'"']?[^[:space:]#"'"'"']' "$env_file"; then
    return 0
  fi
  return 1
}

script_dir="$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(CDPATH= cd -- "$script_dir/.." && pwd)"
rust_bin="$repo_root/rust/target/release/session2memory"

needs_local_fastembed=0
if [ "${SESSION2MEMORY_AUTO_SEMANTIC:-0}" = "1" ] && ! has_embed_api_url; then
  needs_local_fastembed=1
fi

s2m_bin=""
if [ -n "${SESSION2MEMORY_BIN:-}" ]; then
  case "$SESSION2MEMORY_BIN" in
    /*) s2m_bin="$SESSION2MEMORY_BIN" ;;
    *) s2m_bin="$PWD/$SESSION2MEMORY_BIN" ;;
  esac
fi

runner=()
use_rust=0
if [ -n "$s2m_bin" ] && [ -x "$s2m_bin" ]; then
  runner=("$s2m_bin")
elif [ "$needs_local_fastembed" -eq 0 ] && [ "${SESSION2MEMORY_USE_PYTHON:-0}" != "1" ] && [ -x "$rust_bin" ]; then
  runner=("$rust_bin")
  use_rust=1
else
  if ! command -v uv >/dev/null 2>&1; then
    echo "uv is not on PATH ($PATH). Under launchd or cron, set PATH in the job;" >&2
    echo "scripts/nightly-launchd-plist.sh writes one that does." >&2
    exit 127
  fi
  runner=(uv run)
  if [ "${SESSION2MEMORY_AUTO_SEMANTIC:-0}" = "1" ]; then
    runner+=(--extra semantic)
  fi
  runner+=(session2memory)
fi

store="${SESSION2MEMORY_AUTO_STORE:-$HOME/.local/share/session2memory/store}"
max_calls="${SESSION2MEMORY_AUTO_MAX_LLM_CALLS:-40}"
llm_concurrency="${SESSION2MEMORY_AUTO_LLM_CONCURRENCY:-4}"
embed_concurrency="${SESSION2MEMORY_EMBED_CONCURRENCY:-4}"
export SESSION2MEMORY_AUTO_LLM_CONCURRENCY="$llm_concurrency"
export SESSION2MEMORY_EMBED_CONCURRENCY="$embed_concurrency"
log_dir="$store/logs"
mkdir -p "$log_dir"
report="$log_dir/run-$(date +%Y%m%d-%H%M%S).json"

reconcile_calls="${SESSION2MEMORY_AUTO_MAX_RECONCILE_CALLS:-20}"
retopic_calls="${SESSION2MEMORY_AUTO_MAX_RETOPIC_CALLS:-12}"
args=(auto run --store "$store" --max-llm-calls "$max_calls" \
  --max-reconcile-calls "$reconcile_calls" --max-retopic-calls "$retopic_calls" --json)
if [ "$use_rust" -eq 1 ]; then
  args+=(--llm-concurrency "$llm_concurrency")
fi
# OpenClaw agents produce hundreds of machine-triggered sessions a day and keep their own
# memory; by default only sessions of coding tools are distilled.
curate_scope="${SESSION2MEMORY_AUTO_CURATE_SCOPE:-coding}"
if [ "$curate_scope" != "all" ]; then
  for one in $curate_scope; do
    args+=(--curate-scope "$one")
  done
fi
if [ -n "${SESSION2MEMORY_AUTO_INDEX_CMD:-}" ]; then
  args+=(--index-cmd "$SESSION2MEMORY_AUTO_INDEX_CMD")
fi

cd "$repo_root"
status=0
"${runner[@]}" "${args[@]}" "$@" > "$report" || status=$?
echo "report=$report exit=$status"

# Keep the most recent reports only.
ls -1t "$log_dir"/run-*.json 2>/dev/null | tail -n +61 | while IFS= read -r old; do
  rm -f -- "$old"
done
exit "$status"
