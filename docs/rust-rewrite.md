# Native Rust Rewrite 與正式切換紀錄

`session2memory` 的原生 Rust CLI workspace 位於 `rust/`（`crates/s2m-*`），用於取代 Python runtime 作為日常 CLI、生產 scripts 與 `S2M Console.app` 的預設執行檔，同時維持 SQLite、JSON、HKS 與 CLI 行為一致，並保留可立即回退（rollback）的 Python 安裝。

## 1. 總覽與目標達成摘要

- **5-crate Cargo workspace**（`rust/Cargo.toml`，edition 2021，version `0.1.1`，release profile：`opt-level = 3`、`lto = "fat"`、`codegen-units = 1`、`strip = true`、`panic = "abort"`）：
  | Crate | 職責 | 主要模組 |
  |---|---|---|
  | `s2m-core` | 共用 models、extraction、filtering、redaction、secrets、IDs、fingerprint、workspace 解析、envfile、LLM extraction | `models`, `extraction`, `filtering`, `redaction`, `secrets`, `evidence_index`, `agent_metadata`, `agentic_os_index`, `llm_extract` |
  | `s2m-adapters` | 各工具 session reader（含 `zstd` 原生 `.jsonl.zst` 串流） | `codex`, `claude`, `cursor`, `opencode`, `qwen`, `grok`, `muse`, `hermes`, `antigravity`, `openclaw`, `openclaw_native`, `registry` |
  | `s2m-state` | SQLite state schema、import / distill / validate / solidify pipeline、review workflows、worklog、handoff、hook install、sync-back | `schema.sql`, `store`, `pipeline`, `distill`, `validate`, `solidify`, `review`, `worklog`, `handoff`, `session_start`, `hook_install`, `setup`, `sync_back`, `writer` |
  | `s2m-auto` | 無人值守 store、scan、curate、retopic / reconcile / rehome、semantic 與串流 keyword search、console views、Markdown export | `store`, `scan`, `curate`, `retopic`, `reconcile`, `rehome`, `semantic`, `console`, `export`, `run`, `scope` |
  | `s2m-cli` | `clap` CLI entrypoint、subcommand dispatch、`ratatui` review TUI、`tiny_http` review web UI | `cli`, `commands`, `auto_bridge`, `common`, `review_ui`, `review_web`, `main` |
- **體積**：Rust stripped release binary `rust/target/release/session2memory` 為 **`7.86 MB`**（8,243,824 bytes），對比 Python **`247.36 MB`**（`.venv` `245.68 MB` + `src/session2memory` `1.68 MB`），縮小 **31.5x（-96.8%）**。
- **零警告驗證**：`cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo build --release`、`uv run ruff check .`、`uv run mypy src/session2memory` 與 `apps/mac` `swift test` 皆為 **0 warnings / 0 errors**（`pytest` 僅有上游 `typer`/`click` 的 2 個 DeprecationWarning）。

## 2. 效能與體積實測結果

### Synthetic benchmark（`rust/tests/benchmark.py`）

1 warmup + 5 runs 取中位數（520-session `import` / `scan` 為 3 runs），峰值記憶體由 `/usr/bin/time -l`（`maximum resident set size`）量測。

- **Footprint**：Python `247.36 MB`（`.venv` `245.68 MB` + `src/session2memory` `1.68 MB`）vs Rust `7.86 MB` -> **31.5x smaller（-96.8%，目標 ≥2.0x）** — **PASS**

| Workload | Python (ms) | Rust (ms) | Speedup | Python RSS (MB) | Rust RSS (MB) | RSS Ratio | RSS Δ% | Goal (≥2x) |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| Cold CLI `--help` | 152.5 | 9.6 | **15.85x** | 38.14 | 5.17 | **7.37x** | -86.4% | PASS |
| `discover` (isolated HOME) | 95.3 | 10.2 | **9.35x** | 31.19 | 5.50 | **5.67x** | -82.4% | PASS |
| `import` (520 sessions, 120 `.zst`, CJK) | 4646.2 | 65.4 | **71.01x** | 38.66 | 18.38 | **2.10x** | -52.5% | PASS |
| `auto scan` (520 sessions, 120 `.zst`) | 110.5 | 17.2 | **6.41x** | 32.81 | 8.64 | **3.80x** | -73.7% | PASS |
| `auto search` (semantic 7k x 1024d f32) | 176.7 | 33.1 | **5.34x** | 118.86 | 23.02 | **5.16x** | -80.6% | PASS |
| `auto console overview` (7k store) | 97.4 | 10.7 | **9.11x** | 33.95 | 8.64 | **3.93x** | -74.6% | PASS |
| `auto console memories` (2k rows) | 120.9 | 19.9 | **6.07x** | 42.02 | 16.42 | **2.56x** | -60.9% | PASS |
| `auto console sessions` (200/5k) | 108.2 | 15.1 | **7.17x** | 34.00 | 9.00 | **3.78x** | -73.5% | PASS |
| `worklog` (1k candidates) | 107.9 | 12.4 | **8.69x** | 35.78 | 9.03 | **3.96x** | -74.8% | PASS |
| `handoff` (320 codex sessions) | 295.3 | 18.6 | **15.86x** | 32.09 | 8.83 | **3.64x** | -72.5% | PASS |

> **註**：`import`（520 sessions, 120 `.zst`, CJK）在補上 WAL `synchronous = NORMAL`、單一 transaction 與 `ws_cache` 後，從原本 `7320.3 ms / 1.64x` 改善至 **`65.4 ms / 71.01x`**（`10/10` workloads 皆達 ≥2.0x）。

### Real production DB 唯讀對照（47,006 sessions）

對 `/Users/waynetu/.local/share/session2memory/store`（嚴格 read-only：47,006 sessions、36,651 含 summary、1 pending、8,246 active / 861 superseded / 38 retired memories）執行 1 warmup + 5 runs 中位數，**14/14** 指令 parity 通過，且 **14/14** 達 **≥2.00x 速度與 ≥2.57x 記憶體節省**。

| Command | Parity | Detail | PY (ms) | RS (ms) | Speedup | PY RSS (MB) | RS RSS (MB) | RSS Ratio |
|---|---|---|---:|---:|---:|---:|---:|---:|
| `auto status` | NUM-EQ | counts/header/report match (key order/indent only) | 143.8 | 64.9 | **2.22x** | 38.61 | 13.64 | **2.83x** |
| `console overview` | NUM-EQ | `cost_usd` float-repr `0.024262000000000002` vs `0.024262` (`isclose 1e-12`: True) | 152.4 | 72.1 | **2.11x** | 37.50 | 12.59 | **2.98x** |
| `console memories` (coding) | JSON-EXACT | n=991 | 101.7 | 16.1 | **6.32x** | 39.50 | 15.22 | **2.60x** |
| `console memories` (openclaw) | JSON-EXACT | n=2000 | 140.7 | 40.5 | **3.47x** | 62.73 | 24.42 | **2.57x** |
| `console topics` (coding) | JSON-EXACT | n=81 | 88.6 | 10.4 | **8.54x** | 33.48 | 9.31 | **3.60x** |
| `console topics` (openclaw) | JSON-EXACT | n=115 | 90.7 | 12.4 | **7.33x** | 35.34 | 10.80 | **3.27x** |
| `console projects` | JSON-EXACT | n=1266 | 132.9 | 48.1 | **2.76x** | 36.64 | 12.88 | **2.85x** |
| `console sessions` (200) | JSON-EXACT | n=200 | 178.2 | 89.2 | **2.00x** | 37.12 | 12.36 | **3.00x** |
| `console search` (HKS) | JSON-EXACT | n=21 | 96.2 | 12.9 | **7.48x** | 34.58 | 10.42 | **3.32x** |
| `auto search HKS` (kw) | BYTE-EXACT | 16 lines | 252.7 | 64.6 | **3.91x** | 140.03 | 11.91 | **11.76x** |
| `auto search 記憶` (kw) | BYTE-EXACT | 16 lines (streaming opt; down from 178.6 ms / 1.9x) | 278.5 | 65.9 | **4.22x** | 139.92 | 12.53 | **11.17x** |
| `auto search HKS ws` (kw) | BYTE-EXACT | 6 lines | 85.7 | 7.8 | **10.97x** | 33.38 | 9.30 | **3.59x** |
| `auto memory` (ws) | BYTE-EXACT | 20 lines | 87.9 | 7.7 | **11.45x** | 33.45 | 9.08 | **3.69x** |
| `auto topics` | BYTE-EXACT | 196 lines | 113.1 | 12.3 | **9.21x** | 35.83 | 12.12 | **2.95x** |

> **註**：
> - `AutoStore::search` 改用零配置串流與 borrowed UTF-8 CJK 比對後，real-DB `auto search 記憶` 從 `178.6 ms / 1.9x` 降至 **`65.9 ms / 4.22x`**，峰值記憶體由 `139.92 MB` 降至 **`12.53 MB`（11.17x 省 RAM）**。
> - `auto status` 與 `console overview` 數值完全等價（`math.isclose(..., rel_tol=1e-12, abs_tol=1e-15)` = True），差異僅在 Python vs `serde_json` 浮點數格式（`0.024262000000000002` vs `0.024262`）與 `auto status` JSON key 順序／縮排。
> - `console sessions (200)`（`89.2 ms`, `2.00x`）與 `auto status` / `console overview`（`64.9` / `72.1 ms`, `2.11–2.22x`）目前受限於未建索引的 47,006 筆 `auto_sessions`（`ORDER BY last_activity DESC` 與全表聚合）。未來可在 schema migration 補上 `auto_sessions(last_activity DESC)` 索引進一步加速。

## 3. Bug Hunt 與 Parity 修正紀錄

### Swarm 唯讀審計（27 項：7 HIGH、13 MEDIUM、7 LOW，全部已修正並複驗）

對 5 個 crate（約 28.9k LOC，`src/` 零 `.unwrap()`）進行對抗式審計（UTF-8/CJK 切片、panic 路徑、timestamp/timezone、SQLite schema/read-only/atomicity、資安/provenance/CSRF/XSS/zstd bomb、semantic search、CLI parity、記憶體與 N+1 效能）：

- **`s2m-core`（0H / 1M / 2L）**：`agentic_os_index.rs` 嚴格 read-only open + `PRAGMA query_only=1;`；`agent_metadata.rs` 修正 `strip_suffix(['Z','z'])` / 空白 / naive-as-UTC 解析與精確 `DateTime<Utc>` 排序（避免 `f64` 精度遺失）；`llm_extract.rs` 對 `confidence` 加 `.is_finite()` 保護（`NaN`/`inf` → `0.0`）。
- **`s2m-adapters`（1H / 3M / 2L）**：`codex.rs` 改為非遞迴 `latest_state_db`；`opencode.rs` 用 `ValueRef` 處理 `NULL`/`REAL` timestamp；`openclaw_native.rs` + `base.rs` 加入有上限的 `decode_zstd_bytes_bounded`（防 zstd bomb OOM）；7 個 JSONL adapters 全面改用串流 `for_each_jsonl`（單行上限 64 MiB）；`base.rs` `parse_datetime` 支援 `strip_suffix(['Z','z'])` + `%z`；`cursor.rs` 跳過空的 normalized 目錄名（`"---"`）。
- **`s2m-state`（2H / 2M / 1L）**：`setup.rs` 修正 `parse_plist_summary` 在 `</array>` 先於 `<array>` 時的 panic；`store.rs` 將 `drop_legacy_evidence_unique_index` 重建包進 `unchecked_transaction()`；`pipeline.rs` 以 `!params.dry_run` 閘控所有 `state_store` 寫入；`review.rs` 在 3 處 read-only open 補上 `busy_timeout` + `PRAGMA query_only=1;` 並改用 `BufReader` 串流 `jsonl_preview`；`handoff.rs` 將非數字 `state_*.sqlite` 排在數字檔之後（依 mtime）。
- **`s2m-auto`（3H / 3M / 1L）**：`semantic.rs` 將 `embedder.embed(&[query], true)?` 移至 `has_vectors` 檢查後、迴圈外執行（避免重試風暴並保留 API 錯誤）；`run.rs` 將 `clone_sqlite_to_memory` 包進單一 transaction 並傳遞 schema 錯誤；`files.rs` EXDEV `move_file` 改為 `unique_temp_path` + `sync_all` + rename（一併修正 `compress_verified` 併發暫存競爭）；`console.rs` 預取 topic labels 消除 N+1 並對齊 Python `ok_envelope`/`err_envelope`；`time.rs` 將負值/`NaN` `duration_from_days` clamp 至 0；`store.rs` keyword `search` 補上 UTC-moment tie-breaking。
- **`s2m-cli`（1H / 4M / 1L）**：`commands.rs` / `auto_bridge.rs` 用 `LazyStateStore` 延後 `store_dir`/schema/`StateStore::open` 至取得 `.lock` 之後；`commands.rs` 改在 `run_pipeline` 之後才收集 `adapter.skipped()` 並併入 `manifest.json`；`review_web.rs` 對 `Location`/`href` 的 `review_id` 做 percent-encode 且限制 `POST` 僅限 `/action`；`auto_bridge.rs` / `common.rs` 補上 `PRAGMA query_only=1;`；`review_ui.rs` 調整 raw mode 保護並快取 `default_session_readers()`；`auto_bridge.rs` 輸出可讀 topic 名稱並對齊 `session_start.py` interleaving。

### Cutover 階段額外修正（real-DB 與嚴格 parity）

- `auto console memories` 預設 limit 由 `200` 修正為 `2000`（對齊 Python `cli.py:1100` / `console.py:141`，解決 991 / 2000 筆資料被截斷問題）。
- `AutoStore::search` 改為 cold SQLite `row.get_ref(...)` 零配置串流、分離 `title`/`summary` 欄位避免 C 端字串拼接、CJK token 直接比對 borrowed UTF-8 `&str`（不 `to_lowercase()`）、ASCII token 使用 `contains_ascii_ci`，加上 `u64` bitmask hit tracking。
- 移除 `cli.rs` 中未文件化的 `session-start` alias，使 `session-start --help` 在 Python 與 Rust 皆嚴格 exit `2`（`session-start-hook` 維持支援）。
- 移除 `rust/Cargo.toml` 未使用的 `glob = "0.3"` 依賴。
- 修正 `rust/tests/parity_harness.py` 與 `rust/tests/benchmark.py` 的全部 Ruff lint / E501 問題（202 項）。

### 最終驗證數據

| 驗證命令 | 結果 |
|---|---|
| `cargo test --workspace --quiet` | **61 passed, 0 failed**（`s2m-core`: 12, `s2m-adapters`: 19, `s2m-state`: 11, `s2m-auto`: 11, `s2m-cli`: 8） |
| `cargo clippy --workspace --all-targets -- -D warnings` | **0 warnings, 0 errors** |
| `cargo build --release` | **0 warnings, 0 errors**（`7.86 MB`） |
| `uv run python rust/tests/parity_harness.py` | **39 PASS, 0 FAIL**（含跨 DB SQLite 雙向相容與 HKS ingest/query 相容） |
| `uv run python rust/tests/benchmark.py` | **10/10 PASS**（Size / Speed / RAM 皆 ≥2.0x） |
| `cd apps/mac && swift test` | **43 passed, 0 failures** |
| `uv run pytest tests/test_scripts.py -q` | **3 passed** |
| `uv run ruff check .` | **0 errors** |
| `uv run mypy src/session2memory` | **0 errors**（70 source files） |
| `bash -n` + 8-case `nightly-auto.sh` 隔離 smoke test | **PASS** |
| `/Applications/S2M Console.app` `plutil -lint` & `codesign --verify --deep --strict` | **OK**（`S2MBuiltFrom` = `/Users/waynetu/Agent_code/session2memory`） |

## 4. 正式切換清單與回退（Rollback）方式

### 已修改與新增的 repo 檔案

- `.gitignore`（加入 `rust/target/`）
- `scripts/nightly-auto.sh`
- `scripts/daily-session-memory-to-hks.sh`
- `tests/test_scripts.py`
- `apps/mac/Sources/S2MConsole/Setup.swift`
- `apps/mac/Tests/S2MConsoleTests/ShellTests.swift`
- `apps/mac/README.md`
- `AGENTS.md`
- `CLAUDE.md`
- `docs/rust-rewrite.md`

### 本機 runtime 切換狀態

- **`~/.local/bin/session2memory`**：已改為 symlink 指向 `/Users/waynetu/Agent_code/session2memory/rust/target/release/session2memory`。
- **`/Applications/S2M Console.app`**：已透過 `apps/mac/scripts/make-app.sh --install` 重新編譯、簽章並安裝；會優先執行 checkout 內的 `./rust/target/release/session2memory`，不存在時 fallback 回 `uv run session2memory`。
- **保留的 Python 回退檔**：`~/.local/share/uv/tools/session2memory/bin/session2memory` 完全未動（344 bytes），可供隨時回退。

### 環境變數切換規則

- `SESSION2MEMORY_BIN=/path/to/bin`：強制指定執行檔（`nightly-auto.sh` 需可執行 `-x`，`daily-session-memory-to-hks.sh` 直接採用）；走 Rust 或自訂 binary 時不要求 `PATH` 上有 `uv`。
- `SESSION2MEMORY_USE_PYTHON=1`：強制回退 Python（`uv run session2memory`）。
- `SESSION2MEMORY_AUTO_SEMANTIC=1`（僅 `scripts/nightly-auto.sh`）：若未設定 `SESSION2MEMORY_EMBED_API_URL`（環境變數或 `~/.config/session2memory/env`），會自動回退 Python `uv run --extra semantic` 以使用本機 ONNX `fastembed`。

### 一行回退（Rollback）指令

```bash
# 1) 回退 PATH 上的 session2memory symlink
ln -sfn ~/.local/share/uv/tools/session2memory/bin/session2memory ~/.local/bin/session2memory

# 2) 單次強制 scripts 改走 Python
SESSION2MEMORY_USE_PYTHON=1 scripts/nightly-auto.sh --dry-run
SESSION2MEMORY_USE_PYTHON=1 scripts/daily-session-memory-to-hks.sh --dry-run

# 3) 或直接指定 Python tool 執行檔
SESSION2MEMORY_BIN=~/.local/share/uv/tools/session2memory/bin/session2memory scripts/nightly-auto.sh --dry-run

# 4) 若需讓 S2M Console.app 暫時改走 uv run session2memory（移除 Rust binary 後重開，或在 App「設定」手動指定命令）
mv /Users/waynetu/Agent_code/session2memory/rust/target/release/session2memory /Users/waynetu/Agent_code/session2memory/rust/target/release/session2memory.bak
```

## 5. 刻意保留未動的外部路徑與可選設定

- **`~/.claude/settings.json`（第 319 行）**：Phase 1 時刻意保留未動；已於 **Phase 4**（見第 8 節）先備份至 `~/.claude/settings.json.bak-s2m-rust` 後切換為：
  `'/Users/waynetu/.local/bin/session2memory' session-start-hook --agent claude --openclaw-state-dir /Users/waynetu/openclaw2.0/state`
- **`/Users/waynetu/Agent_code/session2memory-nightly`**：這是 `~/Library/LaunchAgents/com.waynetu.session2memory-auto.plist`（第 27、55 行）實際排程使用的獨立 checkout，此次刻意保留未動以避免未經確認變更夜間排程環境。日後若要切換夜間排程至 Rust，可在該 checkout 更新／同步本分支程式碼並建置 `rust/target/release/session2memory`，或在 plist 中設定 `SESSION2MEMORY_BIN=/Users/waynetu/Agent_code/session2memory/rust/target/release/session2memory`。
- **Local ONNX `fastembed`（可選）**：Rust 版對齊 Python 基礎安裝，不打包約 3 GB 的 ONNX runtime；支援直接讀取既有 `auto_vectors` 做高速 cosine search、keyword fallback，以及透過 `SESSION2MEMORY_EMBED_API_URL` / `SESSION2MEMORY_RERANK_API_URL` 呼叫遠端 API。目前本機 `~/.config/session2memory/env` 已設定 `SESSION2MEMORY_EMBED_API_URL`、`SESSION2MEMORY_EMBED_API_KEY`、`SESSION2MEMORY_EMBED_API_MODEL`（此處不列出任何憑證內容），並已有 44,897 筆 `text-embedding-3-large` 向量。

## 6. Phase 2 進階優化（SQLite 索引、波次並行 LLM/Embedding 與並行增量 Export）

Phase 2 在不動 Python 核心與外部設定的前提下，針對 Rust 版補上 SQLite 覆蓋／部分索引、wave-parallel LLM / embedding 執行與 `rayon` 平行增量 export，並在隔離快照通過完整性與雙向讀取驗證後，對正式 store 執行 `auto optimize`。

### 優化項目與審計修正

1. **5 個 SQLite 性能索引與智慧 `counts()`（`s2m-auto/src/store.rs`、`s2m-cli`）**：
   - `PERF_INDEXES`（於 `AutoStore::new` 冪等建立，並透過新子命令 `session2memory auto optimize [--store PATH] [--json]` 套用與執行 `ANALYZE` / `PRAGMA optimize`）：
     1. `idx_auto_sessions_activity`：`auto_sessions (last_activity DESC, source_key)`
     2. `idx_auto_sessions_project_stats`：`auto_sessions (project, last_activity, digest_version, curated_version)`
     3. `idx_auto_sessions_has_summary`：`auto_sessions (source_key) WHERE summary IS NOT NULL`
     4. `idx_auto_sessions_pending`：`auto_sessions (last_activity DESC, source_key) WHERE digest_version > curated_version`
     5. `idx_auto_memories_scope_status`：`auto_memories (scope, status, last_confirmed_at DESC, memory_id)`
   - 當 `idx_auto_sessions_has_summary` 與 `idx_auto_sessions_pending` 同時存在時，`AutoStore::counts()` 改走 3 個 index-only 查詢，避免掃描 multi-KB `summary`/`digest` pages；未使用大 `mmap_size`，維持低 RSS。
   - `auto optimize` 在 DB 不存在時回傳錯誤並 exit `1`（不建立目錄或 DB）。
2. **Wave-Parallel LLM 與 Embedding（`s2m-auto` + `s2m-cli` + scripts）**：
   - `curate_with_concurrency`、`reconcile_with_concurrency`、`retopic_with_concurrency`、`refile_with_concurrency`：以 `std::thread::scope` 平行呼叫不同 project / group 的 LLM batches（同一 project 絕不並行），主執行緒依固定順序套用寫入並嚴格限制 `max_calls` 上限。
   - `embed_pending_with_concurrency`：多波次並行發送 128-row HTTP embedding batches，每波以單一 `put_vectors` transaction 寫回 SQLite。
   - CLI 新增 `--llm-concurrency` / `--embed-concurrency`（預設 `4`，對應環境變數 `SESSION2MEMORY_AUTO_LLM_CONCURRENCY`、`SESSION2MEMORY_EMBED_CONCURRENCY`）；`auto retopic` 亦支援 `--llm-concurrency`。
   - `scripts/nightly-auto.sh` 會 export 兩個 concurrency 環境變數，且僅在走 Rust binary 分支時加上 `--llm-concurrency`（絕不傳給 Python fallback 或未知的 `SESSION2MEMORY_BIN`）；`scripts/nightly-launchd-plist.sh` 會轉發 `SESSION2MEMORY_AUTO_LLM_CONCURRENCY`、`SESSION2MEMORY_EMBED_CONCURRENCY`、`SESSION2MEMORY_BIN`、`SESSION2MEMORY_USE_PYTHON`。
3. **平行增量 Export（`s2m-auto/src/export.rs`）**：
   - `rayon` 平行 render 與寫入、預先建立不重複父目錄、寫入前先比對檔案長度以跳過未變更檔案、平行清理過期 `.md`。
4. **Phase 2 Bug Hunt 審計修正（3 項：1 HIGH、1 MEDIUM、1 LOW，全數修復並複驗）**：
   - **[HIGH]** `semantic.rs` / `run.rs`：`embed_pending_with_concurrency` 統一 clamp `eff = concurrency.min(embedder.max_concurrency().max(1)).max(1)`；`ApiEmbedder::max_concurrency()` 改回傳 `MAX_API_EMBED_CONCURRENCY`（`32`）以免覆寫顯式 `--embed-concurrency 8`。
   - **[MEDIUM]** `export.rs`：`write_if_changed_fast` 改用 `unique_export_temp` + `ExportTempGuard` + `fs::rename` 原子寫入，並先以 `BTreeMap` 去重 `planned` 路徑後才 `par_iter()`。
   - **[LOW]** `store.rs`：`main_db_file_size()` 計入 `{path}-wal` 大小，使 WAL 模式下的 `OptimizeReport` 體積更準確。

### Phase 2 驗證數據

| 驗證命令 | 結果 |
|---|---|
| `cargo test --workspace --quiet` | **66 passed, 0 failed**（`s2m-core`: 12, `s2m-adapters`: 19, `s2m-state`: 11, `s2m-auto`: 16, `s2m-cli`: 8） |
| `cargo clippy --workspace --all-targets -- -D warnings` | **0 warnings, 0 errors** |
| `cargo build --release` | **0 warnings, 0 errors**（`7.96 MB` stripped, fat LTO） |
| `uv run python rust/tests/parity_harness.py` | **42 PASS, 0 FAIL**（含 `auto optimize` 缺檔 exit 1、5 索引 + `integrity_check`、`--llm-concurrency 4 --embed-concurrency 4 --dry-run`） |
| `uv run python rust/tests/benchmark.py` | **12/12 PASS**（Size / Speed / RAM 皆 ≥2.0x） |
| `uv run pytest tests/test_scripts.py -q` | **5 passed**（含 `nightly-auto.sh` concurrency flag 隔離測試與 plist env 轉發測試） |
| `uv run ruff check .` | **0 errors** |
| `uv run mypy src/session2memory` | **0 errors**（70 source files） |
| `bash -n scripts/*.sh` | **PASS** |
| `cd apps/mac && swift test` | **43 passed, 0 failures** |

### Phase 2 Synthetic Benchmark（`rust/tests/benchmark.py`）

1 warmup + 5 runs 取中位數（`import` / `scan` / `export` 為 3 runs），峰值記憶體由 `/usr/bin/time -l` 量測。

- **Footprint**：Python `247.36 MB`（`.venv` `245.68` + `src/session2memory` `1.68`）vs Rust `7.96 MB` stripped release binary -> **31.1x smaller（-96.8%，目標 ≥2.0x）**

| Workload | Python (ms) | Rust (ms) | Speedup | Python RSS (MB) | Rust RSS (MB) | RSS Ratio | RSS Δ% | Goal (≥2x) |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| Cold CLI `--help` | 143.9 | 10.8 | **13.36x** | 38.02 | 5.19 | **7.33x** | -86.4% | PASS |
| `discover` (isolated HOME) | 100.2 | 11.2 | **8.95x** | 31.25 | 5.58 | **5.60x** | -82.2% | PASS |
| `import` (520 sessions, 120 `.zst`, CJK) | 7949.9 | 89.4 | **88.91x** | 37.41 | 18.62 | **2.01x** | -50.2% | PASS |
| `auto scan` (520 sessions, 120 `.zst`) | 363.8 | 43.5 | **8.37x** | 32.81 | 8.80 | **3.73x** | -73.2% | PASS |
| `auto search` (semantic 7k x 1024d f32) | 506.9 | 78.1 | **6.49x** | 119.27 | 23.80 | **5.01x** | -80.0% | PASS |
| `auto console overview` (7k store) | 148.6 | 16.4 | **9.09x** | 34.14 | 8.73 | **3.91x** | -74.4% | PASS |
| `auto console memories` (2k rows) | 342.8 | 38.8 | **8.83x** | 41.84 | 16.58 | **2.52x** | -60.4% | PASS |
| `auto console sessions` (200/5k) | 277.3 | 23.5 | **11.82x** | 34.30 | 9.12 | **3.76x** | -73.4% | PASS |
| `worklog` (1k candidates) | 189.1 | 17.1 | **11.09x** | 35.83 | 9.08 | **3.95x** | -74.7% | PASS |
| `handoff` (320 codex sessions) | 543.0 | 22.7 | **23.88x** | 32.25 | 8.84 | **3.65x** | -72.6% | PASS |
| `auto export initial` (3k sess / 50 proj) | 560.0 | 267.9 | **2.09x** | 40.48 | 15.38 | **2.63x** | -62.0% | PASS |
| `auto export incr` (3k unchanged) | 223.0 | 58.1 | **3.83x** | 40.38 | 15.34 | **2.63x** | -62.0% | PASS |

### Wave-Parallel `embed`（`auto run --step embed`）

1,056 筆待向量化資料（1,024 sessions + 32 memories = 9 個 128-row batches @ 40ms/batch mock HTTP）：

| Workload | `c=1` (ms) | `c=4` (ms) | Speedup | RSS (`c=1` / `c=4`) | Vectors Parity |
|---|---:|---:|---:|---:|---|
| Rust `auto run --step embed` | 437.4 | 175.4 | **2.49x** | 11.27 / 11.91 MB | PASS (1056 vs 1056) |

### 隔離快照對照與 Live Store 索引化結果

- **隔離快照**（`sqlite3 .backup`，`965.12 MB`）：`auto optimize --json` 耗時 `896.6 ms`（確保 5 個索引），`PRAGMA integrity_check: ok`，8/8 指令 Python↔Rust parity OK：
  - `console sessions (200)`：`177.0 → 12.8 ms`（**13.86x**）
  - `console projects`：`75.0 → 20.8 ms`（**3.60x**）
  - `console memories (openclaw)`：`71.1 → 27.0 ms`（**2.64x**）
  - `console memories (coding)`：`29.8 → 16.9 ms`（**1.76x**）
  - `console overview`：`96.0 → 59.3 ms`（**1.62x**）
- **正式 store**（`/Users/waynetu/.local/share/session2memory/store`）：執行 `auto optimize --json` 耗時 **`990.1 ms`**（`indexes_ensured=5`，`db_bytes_before=1028615960`，`db_bytes_after=1028615960`），**`PRAGMA quick_check: ok`**，共 8 個 `idx_auto_*` 索引。

### Live 47,006-Session Production DB（`auto optimize` 後，1 warmup + 5 runs 中位數）

14/14 指令 parity 通過，**3.12x–14.28x 更快**、**2.71x–11.44x 更省 RAM**：

| Command | Parity | PY (ms) | RS (ms) | Speedup | PY RSS (MB) | RS RSS (MB) | RSS Ratio |
|---|---|---:|---:|---:|---:|---:|---:|
| `auto status` | NUM-EQ | 188.5 | 53.3 | **3.53x** | 38.62 | 13.95 | **2.77x** |
| `console overview` | NUM-EQ | 174.2 | 55.8 | **3.12x** | 37.58 | 12.95 | **2.90x** |
| `console memories` (coding) | JSON-EXACT | 115.4 | 14.3 | **8.04x** | 37.91 | 13.66 | **2.78x** |
| `console memories` (openclaw) | JSON-EXACT | 140.4 | 24.7 | **5.69x** | 60.28 | 22.20 | **2.71x** |
| `console topics` (coding) | JSON-EXACT | 102.5 | 9.0 | **11.43x** | 33.42 | 9.66 | **3.46x** |
| `console topics` (openclaw) | JSON-EXACT | 127.1 | 13.3 | **9.55x** | 35.19 | 10.55 | **3.34x** |
| `console projects` | JSON-EXACT | 110.9 | 15.5 | **7.17x** | 36.67 | 13.16 | **2.79x** |
| `console sessions` (200) | JSON-EXACT | 115.4 | 10.4 | **11.08x** | 34.08 | 9.86 | **3.46x** |
| `console search` (HKS) | JSON-EXACT | 134.0 | 13.6 | **9.88x** | 34.48 | 10.69 | **3.23x** |
| `auto search HKS` (kw) | BYTE-EXACT | 450.4 | 95.7 | **4.71x** | 139.81 | 12.22 | **11.44x** |
| `auto search 記憶` (kw) | BYTE-EXACT | 772.2 | 149.7 | **5.16x** | 139.91 | 12.66 | **11.05x** |
| `auto search HKS ws` (kw) | BYTE-EXACT | 165.9 | 13.7 | **12.08x** | 33.28 | 9.64 | **3.45x** |
| `auto memory` (ws) | BYTE-EXACT | 325.1 | 22.8 | **14.28x** | 33.33 | 9.47 | **3.52x** |
| `auto topics` | BYTE-EXACT | 259.4 | 32.4 | **8.01x** | 35.86 | 11.73 | **3.06x** |

### Phase 2 回退（Rollback）

```sql
-- 若需移除 Phase 2 新增的 5 個 SQLite 索引（非破壞性，隨時可重跑 `auto optimize` 恢復）
DROP INDEX IF EXISTS idx_auto_sessions_activity;
DROP INDEX IF EXISTS idx_auto_sessions_project_stats;
DROP INDEX IF EXISTS idx_auto_sessions_has_summary;
DROP INDEX IF EXISTS idx_auto_sessions_pending;
DROP INDEX IF EXISTS idx_auto_memories_scope_status;
```

若需關閉波次並行，改回循序呼叫：

```bash
SESSION2MEMORY_AUTO_LLM_CONCURRENCY=1 SESSION2MEMORY_EMBED_CONCURRENCY=1 scripts/nightly-auto.sh --dry-run
```

## 7. Phase 3 架構重設計與 CPU／RAM 深度優化

Phase 3 新增第 6 個 crate `s2m-index`，在不更動 Python 核心與外部設定的前提下，以 trigger 驅動的 O(1) 計數、低記憶體硬體 SIMD 向量檢索、倒排子字串索引、chunked manifest export 與常駐 NDJSON daemon 全面壓低延遲、CPU 與 RSS。

### 架構與模組摘要

- **`rust/crates/s2m-index`（新 crate）**：
  - **`stats.rs`**：建立 `auto_stats` 表與 `idx_auto_sessions_pending_v2` 精確部分索引，由標準 `AFTER INSERT`/`AFTER UPDATE`/`AFTER DELETE` triggers 原子維護 7 個計數鍵（`sessions_total`、`sessions_with_summary`、`sessions_pending`、`memories_active`、`memories_superseded`、`memories_retired`、`memories_stale`）與單調遞增的 `vectors_rev` / `search_rev`。任何 Python 或外部 SQLite 原始寫入都會自動遞增 rev，Rust 在每次查詢以 O(1) PK lookup（`<0.05 ms`）驗證 sidecar 新鮮度，過期即無縫退回 SQLite 查詢。
  - **`s2mv.rs`**：`i8` 量化 flat 向量 sidecar（`<store>/index/vectors.<slug>.s2mv`，64B 對齊，`magic = S2MVEC01`）。`MmapVectorIndex` 僅駐留 `[0..vectors_offset]` metadata（約 1.5 MB），絕不 mmap 整塊 `i8` 矩陣；查詢透過 `FileExt::read_exact_at`（striped `pread`，≤8 worker threads × ≤2 MB buffer = ≤16 MB buffer RAM）搭配 ARM64 硬體 SIMD `dot_i8_dotprod`（`vdotq_s32`，64 MACs/iter）＋ `dot_i8_neon` fallback 取出 top-64 candidates，再對 SQLite 精確讀取 `f32` BLOB rerank。
  - **`s2mi.rs`**：exact-superset 倒排 token mmap 索引（`<store>/index/search.s2mi`，`magic = S2MIDX01`，`Advice::Random`）。ASCII 建 2/3-gram、CJK 建 1/2-gram（delta-varint postings，title 與 summary 分離索引），確保任何子字串查詢 **零漏報** 並與 `AutoStore::search` 100% **BYTE-EXACT**。
- **`s2m-auto/src/export.rs`**：新增 chunked manifest `.s2m-export-manifest.tsv`（512 筆/chunk），`len` + `mtime_ns` + `sha256_prefix16` 命中時直接跳過讀檔；以 `BTreeMap` 去重路徑並使用暫存檔 + atomic rename 寫入。
- **`s2m-cli/src/serve.rs` + `S2M Console.app` `PersistentConsole`**：新增 `session2memory auto serve [--store PATH]` 常駐 NDJSON daemon（`PRAGMA cache_size=-4096`，寫入與大查詢後呼叫 `PRAGMA shrink_memory` 維持低 RSS）；`apps/mac/Sources/S2MConsole/Backend.swift` 的 `actor PersistentConsole` 直接啟動 Rust binary（不經 `/bin/zsh -lc`），設定變更或意外退出自動重啟，遇 Python / 舊版 binary 自動回退 `Shell.run`。

### Phase 3 Bug Hunt 審計與修正（5 項：1 HIGH、2 MEDIUM、2 LOW，全數修復並複驗）

- **`s2m-auto`（1H）**：`semantic.rs` 將 `cached_query_vec` 提升至 `s2mv` fast path 與 `visit_vectors` fallback 之外，避免維度不符或篩選後空結果重複呼叫 `embedder.embed`（回歸測試斷言 `emb.calls == 1`）。
- **`s2m-index`（1M）**：`s2mv.rs` 透過 `io_error: AtomicBool` 追蹤 striped `pread` / overflow / worker join 錯誤，失敗時回傳空集合讓上層無縫退回 SQLite `visit_vectors`（含掃描中截斷回歸測試）。
- **`s2m-cli`（1M / 2L）**：`serve.rs` 在 `ErrorKind::BrokenPipe` 時乾淨 exit `0`；畸形 JSON 行回傳 `{"id": null, "ok": false, "error": ...}`；寫入後對 `rw` 與 `ro_store` 皆呼叫 `shrink_memory()`，並在 Unix 追蹤 `(dev, ino)` 以便 DB 被原子替換時自動重開。

### Phase 3 驗證數據

| 驗證命令 | 結果 |
|---|---|
| `cargo test --workspace --quiet` | **72 passed, 0 failed**（`s2m-core`: 12, `s2m-index`: 5 [1 unit + 4 integration], `s2m-adapters`: 19, `s2m-state`: 11, `s2m-auto`: 17, `s2m-cli`: 8） |
| `cargo clippy --workspace --all-targets -- -D warnings` | **0 warnings, 0 errors** |
| `cargo build --release` | **0 warnings, 0 errors**（`8.18 MB` stripped, fat LTO） |
| `uv run python rust/tests/parity_harness.py` | **45 PASS, 0 FAIL**（含 `auto optimize --json` / `--no-sidecars`、`auto_stats` trigger + 過期 `s2mi` fallback、`auto serve` NDJSON RPC） |
| `uv run python rust/tests/benchmark.py` | **11/12 PASS ≥2.0x**（`auto export incr` **7.02x**；`auto export initial` 1.51x 牆鐘 / 3.10x 省 RAM，見下表） |
| `uv run ruff check .` | **0 errors** |
| `cd apps/mac && swift test` | **47 passed, 0 failures, 0 warnings**（含 4 個 `PersistentConsoleTests`） |
| `/Applications/S2M Console.app` | 已重編譯簽章安裝（`9.42s`），`plutil -lint` OK，`codesign --verify --deep --strict` OK |

### Phase 3 Synthetic Benchmark（`rust/tests/benchmark.py`）

- **Footprint**：Python `247.36 MB`（`.venv` `245.68` + `src/session2memory` `1.68`）vs Rust `8.18 MB` stripped release binary -> **30.2x smaller（-96.7%）**
- 1 warmup + 5 runs 取中位數（`import` / `scan` / `export` 為 3 runs），Wall / CPU / Peak RSS 由 `/usr/bin/time -l` 量測（macOS CPU 時間粒度為 10 ms，低於 10 ms 的指令顯示 `0.0`）。

| Workload | PY Wall (ms) | RS Wall (ms) | Speedup | PY CPU (ms) | RS CPU (ms) | PY RSS (MB) | RS RSS (MB) | RSS Ratio | RSS Δ% | Goal (≥2x) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| Cold CLI `--help` | 125.6 | 10.9 | **11.48x** | 110.0 | 0.0 | 37.94 | 5.17 | **7.34x** | -86.4% | PASS |
| `discover` (isolated HOME) | 99.4 | 12.6 | **7.91x** | 80.0 | 0.0 | 31.33 | 5.56 | **5.63x** | -82.2% | PASS |
| `import` (520 sessions, 120 `.zst`, CJK) | 4834.0 | 69.2 | **69.88x** | 4200.0 | 50.0 | 37.81 | 18.56 | **2.04x** | -50.9% | PASS |
| `auto scan` (520 sessions, 120 `.zst`) | 163.2 | 16.8 | **9.70x** | 110.0 | 0.0 | 32.86 | 8.73 | **3.76x** | -73.4% | PASS |
| `auto search` (semantic 7k x 1024d f32) | 170.5 | 36.1 | **4.72x** | 150.0 | 20.0 | 118.81 | 25.17 | **4.72x** | -78.8% | PASS |
| `auto console overview` (7k store) | 87.6 | 8.7 | **10.03x** | 70.0 | 0.0 | 33.84 | 8.69 | **3.90x** | -74.3% | PASS |
| `auto console memories` (2k rows) | 126.9 | 22.1 | **5.74x** | 100.0 | 0.0 | 41.97 | 16.58 | **2.53x** | -60.5% | PASS |
| `auto console sessions` (200/5k) | 109.8 | 14.4 | **7.62x** | 90.0 | 0.0 | 34.00 | 9.09 | **3.74x** | -73.3% | PASS |
| `worklog` (1k candidates) | 175.3 | 16.1 | **10.91x** | 140.0 | 0.0 | 35.81 | 9.00 | **3.98x** | -74.9% | PASS |
| `handoff` (320 codex sessions) | 446.0 | 20.1 | **22.20x** | 360.0 | 0.0 | 32.19 | 8.89 | **3.62x** | -72.4% | PASS |
| `auto export initial` (3k sess / 50 proj) | 435.9 | 289.5 | **1.51x** | 380.0 | 900.0 | 40.62 | 13.11 | **3.10x** | -67.7% | BELOW |
| `auto export incr` (3k unchanged) | 196.9 | 28.0 | **7.02x** | 180.0 | 50.0 | 40.38 | 13.94 | **2.90x** | -65.5% | PASS |

> **誠實備註**：`auto export initial`（3k 全新檔案）因 APFS 上原子暫存檔 + rename 以及 `rayon` 執行緒競爭，牆鐘為 `1.51x`（`289.5 ms` vs Python `435.9 ms`、`900.0 ms` CPU），但 RSS 仍省 **3.10x**（`40.62 → 13.11 MB`）。實務上每天只改動少量檔案，`.s2m-export-manifest.tsv` 讓 `auto export incr` 達 **`28.0 ms`（7.02x 加速、3.6x 省 CPU、2.90x 省 RAM）**。
> - Wave-parallel `embed`（1,056 pending = 9 batches @ 40ms/batch mock HTTP）：`c=1` `415.9 ms`（`11.12 MB`）vs `c=4` **`148.4 ms`**（`11.80 MB`）= **2.80x**，vectors `1056 == 1056`。

### 真實 44,897 × 3072d 向量檢索對照（`text-embedding-3-large`）

`.s2mv` 檔案大小 **`134.26 MB`**（對比 SQLite `f32` BLOB payload **`526.14 MB`**），5/5 query vectors 與 Python / Rust SQLite 精確掃描 **100% 完全一致**：

| 實作方式 | 場景 | Wall (ms) | Speedup (vs PY) | CPU (ms) | Peak RSS (MB) | RSS Ratio (vs PY) | Exact Match |
|---|---|---:|---:|---:|---:|---:|---|
| Python SQLite `f32` 全表掃描 | Snapshot | 901.4 | 1.00x | 850.0 | 1400.75 | 1.00x | baseline |
| Rust SQLite `f32` 全表掃描 | Snapshot | 757.5 | 1.19x | 510.0 | 163.34 | 8.58x | 5/5 |
| Rust `s2mv` NEON + striped `pread` | Snapshot | **40.5** | **22.26x** | **60.0** | **35.48** | **39.48x** | 5/5 |
| Rust `s2mv` NEON + striped `pread` | **Live store** | **22.5** | — | **30.0** | **35.53** | — | 5/5 |

### 隔離快照與正式 store `auto optimize` 結果

- **隔離快照**（`sqlite3 .backup`，`975.75 MB`）：`auto optimize` wall `4509.0 ms`、CPU `2610.0 ms`、peak RSS `135.19 MB`；`PRAGMA integrity_check: ok`；trigger 與 stale-fallback 測試通過（`search_rev 1 → 2 → 3`）；`s2mi` **6/6 BYTE-EXACT**（`HKS` 30.03x、`記憶` 31.50x、`sqlite` 36.84x、`坑` 29.36x、`HKS (ws)` 12.16x、`記憶 (openclaw)` 27.60x）。
- **正式 store**（`/Users/waynetu/.local/share/session2memory/store`）：`auto optimize --json` 完成（`elapsed_ms=7541.4`、`indexes_ensured=5`、`stats_triggers_installed=true`、`search_index_docs=44897` [`45.90 MB`]、`vector_indexes=[44897×3072d, 134.26 MB]`、`sidecar_bytes=188916126` [`180.16 MiB`]）；**`PRAGMA quick_check: ok`**；`auto_stats`：`sessions_total=47006`、`sessions_with_summary=36651`、`sessions_pending=1`、`memories_active=8246`、`memories_superseded=861`、`memories_retired=38`、`memories_stale=0`、`vectors_rev=1`、`search_rev=1`。

### Live 47,006-Session Production DB（Phase 3 `auto optimize` 後，1 warmup + 5 runs 中位數）

14/14 指令 parity 通過，**5.40x–33.57x 更快**、**2.29x–12.96x 更省 RAM**：

| Command | Parity | PY Wall (ms) | RS Wall (ms) | Speedup | PY CPU (ms) | RS CPU (ms) | PY RSS (MB) | RS RSS (MB) | RSS Ratio |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `auto status` | NUM-EQ | 122.9 | 9.4 | **13.02x** | 100.0 | 0.0 | 38.69 | 11.92 | **3.25x** |
| `console overview` | NUM-EQ | 112.7 | 8.4 | **13.38x** | 100.0 | 0.0 | 37.66 | 12.00 | **3.14x** |
| `console memories` (coding) | JSON-EXACT | 111.1 | 14.7 | **7.53x** | 90.0 | 0.0 | 37.86 | 13.62 | **2.78x** |
| `console memories` (openclaw) | JSON-EXACT | 125.4 | 23.2 | **5.40x** | 110.0 | 10.0 | 60.31 | 23.53 | **2.56x** |
| `console topics` (coding) | JSON-EXACT | 84.9 | 8.5 | **9.98x** | 70.0 | 0.0 | 33.62 | 9.70 | **3.47x** |
| `console topics` (openclaw) | JSON-EXACT | 121.0 | 18.2 | **6.63x** | 100.0 | 0.0 | 35.41 | 13.28 | **2.67x** |
| `console projects` | JSON-EXACT | 117.5 | 16.5 | **7.14x** | 100.0 | 0.0 | 36.73 | 16.02 | **2.29x** |
| `console sessions` (200) | JSON-EXACT | 90.5 | 10.3 | **8.79x** | 80.0 | 0.0 | 34.23 | 9.88 | **3.47x** |
| `console search` (HKS) | JSON-EXACT | 93.0 | 11.7 | **7.97x** | 80.0 | 0.0 | 34.59 | 13.36 | **2.59x** |
| `auto search HKS` (kw) | BYTE-EXACT | 315.0 | 9.4 | **33.57x** | 270.0 | 0.0 | 139.89 | 10.80 | **12.96x** |
| `auto search 記憶` (kw) | BYTE-EXACT | 380.8 | 12.4 | **30.79x** | 330.0 | 0.0 | 140.14 | 15.95 | **8.78x** |
| `auto search HKS ws` (kw) | BYTE-EXACT | 134.4 | 11.9 | **11.33x** | 110.0 | 0.0 | 33.53 | 10.62 | **3.16x** |
| `auto memory` (ws) | BYTE-EXACT | 119.6 | 9.2 | **12.98x** | 100.0 | 0.0 | 33.44 | 9.44 | **3.54x** |
| `auto topics` | BYTE-EXACT | 145.0 | 16.5 | **8.77x** | 120.0 | 0.0 | 35.91 | 14.45 | **2.48x** |

### Live `auto serve` NDJSON 常駐延遲與 RSS（10 連續呼叫）

| Request | Latency (ms) | RSS / Note |
|---|---:|---|
| `overview` (first) | 10.78 | `12.00 MB` |
| `overview` (warm) | **1.32** | — |
| `sessions (200)` (first) | **1.87** | `12.88 MB` |
| `sessions (200)` (warm) | 2.80 | — |
| `memories (coding)` | 9.06 | `16.41 MB` |
| `memories (openclaw)` | 19.61 | `25.75 MB` |
| `topics (coding)` | **2.59** | — |
| `topics (openclaw)` | 5.37 | — |
| `projects` | 9.12 | — |
| `search (HKS)` | **4.48** | — |
| **Steady-state live RSS** | — | **`27.66 MB`** |

### Phase 3 回退（Rollback）

移除 sidecar 索引檔（非破壞性；Rust 會自動退回 SQLite 查詢，隨時可重跑 `auto optimize` 重建）：

```bash
rm -rf ~/.local/share/session2memory/store/index
```

移除 `auto_stats` triggers、`auto_stats` 表與 `idx_auto_sessions_pending_v2`（對應 `s2m_index::stats::drop_stats_sql()`）：

```sql
DROP TRIGGER IF EXISTS trg_auto_stats_sess_ins;
DROP TRIGGER IF EXISTS trg_auto_stats_sess_upd;
DROP TRIGGER IF EXISTS trg_auto_stats_sess_del;
DROP TRIGGER IF EXISTS trg_auto_stats_mem_ins;
DROP TRIGGER IF EXISTS trg_auto_stats_mem_upd;
DROP TRIGGER IF EXISTS trg_auto_stats_mem_del;
DROP TRIGGER IF EXISTS trg_auto_stats_vec_ins;
DROP TRIGGER IF EXISTS trg_auto_stats_vec_upd;
DROP TRIGGER IF EXISTS trg_auto_stats_vec_del;
DROP TABLE IF EXISTS auto_stats;
DROP INDEX IF EXISTS idx_auto_sessions_pending_v2;
```

## 8. Phase 4 缺口補齊與真實環境端對端驗證

Phase 4 補齊 Rust 端動態 ONNX Cross-Encoder Reranker、切換 Claude Code `session-start-hook` 至 Rust binary、修復實測抓出的 `session-start-hook` 延遲回歸，並對所有先前未測的真實外部路徑完成隔離端到端驗收（零修改正式 store `/Users/waynetu/.local/share/session2memory/store`，零輸出任何 API key／憑證）。

### 新增與修復項目

- **動態 ONNX Reranker（`s2m-auto/src/local_rerank.rs`）**：
  - 依賴 `ort=2.0.0-rc.15`（`load-dynamic`）與 `tokenizers=0.21.4`（`fancy-regex`），**不打包**約 3 GB 的 ONNX runtime；release binary 為 **`9.33 MiB`**（9,782,608 bytes，stripped, fat LTO）。
  - `find_onnx_dylib()` 依序搜尋 `ORT_DYLIB_PATH`、`~/.local/share/uv/tools/session2memory/lib/python*/site-packages/onnxruntime/capi/libonnxruntime*.{dylib,so}*`、repo `.venv` 與 `/opt/homebrew/lib` / `/usr/local/lib`。
  - `load_reranker()` 優先使用 `SESSION2MEMORY_RERANK_API_URL`（`ApiReranker`），否則自動載入本機快取的 `bge-reranker-v2-m3-int8`（`max_length = 512`、`BatchLongest` padding、原始 logits 與 Python `fastembed` 對齊，`Mutex`-protected `Session`）；缺少 dylib 或模型時安靜回傳 `Ok(None)`。
  - Phase 4 Bug Hunt（3 項：1M / 2L，全數修復並複驗）：`dylib_matches` 排除 `libonnxruntime_providers_shared.*`、`snapshot_dir` 阻擋 `refs/main` 路徑穿越（`/`、`\`、`..`）、`score` 驗證 `enc.len() == seq_len` 並拒絕非有限（`NaN`/`Inf`）logits。
- **Claude Code `session-start-hook` 切換與延遲修復**：
  - 先備份 `~/.claude/settings.json` 至 `~/.claude/settings.json.bak-s2m-rust`（`cp -p`，63,126 bytes），再將第 319 行路徑替換為 `/Users/waynetu/.local/bin/session2memory`（僅 1 行 diff，JSON 驗證通過；`/Users/waynetu/Agent_code/session2memory-nightly` 仍保留未動）。
  - 真實家目錄（20,935 Claude / 25,280 Grok / 9,862 Antigravity / 4,561 Codex 檔）實測抓出並修復兩個效能 bug：
    - `s2m-state/src/session_start.rs`：`claude_cwd()` 改用 `BufReader` 逐行串流（跳過不含 `"cwd"` 的行），`claude_candidates` / `codex_candidates` / `grok_candidates` 在開檔前先以單次 `fs::metadata` mtime 過濾 `since`。
    - `s2m-cli/src/auto_bridge.rs`：移除重複的 `grok` 掃描、`antigravity` 改走索引式 `conversations_of(root, workspace, 8)`，`cursor` / `cursor-cli` / `muse` 先以 mtime 過濾再讀檔。
    - 延遲從 **`8,708 ms / 10,132 ms` 降至 `1,328.5 ms / 1,977.7 ms`**（改善 **6.5x / 5.1x**）。

### Workspace 驗證

- `cargo test --workspace --quiet`：**73 passed, 0 failed**（`s2m-core`: 12, `s2m-index`: 5 [1 unit + 4 integration], `s2m-adapters`: 19, `s2m-state`: 11, `s2m-auto`: 18, `s2m-cli`: 8）。
- `cargo clippy --workspace --all-targets -- -D warnings`：**0 warnings, 0 errors**。
- `cargo build --release`：**0 warnings, 0 errors**（`9.33 MiB` / 9,782,608 bytes）。

### Phase 4 Live E2E 實測結果（8/8 PASS）

| # | 測試項目 | 結果 | 關鍵數據與證據 |
|---|---|---|---|
| 1 | Live `~/.claude/settings.json` `session-start-hook`（第 319 行，隔離 `--seen-dir`，1 warmup + 5 runs） | **PASS**（`json_eq=True`） | 無 openclaw：PY `593.1 ms`（`400 ms` CPU, `42.73 MB`）vs RS `1328.5 ms`（`1120 ms` CPU, `31.14 MB`，**1.37x 省 RAM**，`0.45x` 速度，由 `8,708 ms` 大幅下降）。含 openclaw：PY `788.0 ms`（`470 ms` CPU, `41.92 MB`）vs RS `1977.7 ms`（`1320 ms` CPU, `24.12 MB`，**1.74x 省 RAM**，`0.40x` 速度，由 `10,132 ms` 大幅下降）。 |
| 2 | Live OpenAI Embed API + `s2mv`（`--mode semantic --no-rerank`，44,897 × 3072d） | **PASS** | `HKS`：PY `7336.1 ms`（`1393.22 MB`）vs RS **`655.4 ms`（`37.91 MB`）** = **11.19x 更快、36.75x 省 RAM**。`記憶`：PY `1284.8 ms`（`1402.22 MB`）vs RS **`609.2 ms`（`42.62 MB`）** = **2.11x 更快、32.90x 省 RAM**。 |
| 3 | Live OpenAI Embed API + Local ONNX Reranker（`bge-reranker-v2-m3-int8`，動態 `libonnxruntime.1.32.0.dylib`） | **PASS** | Live `HKS`：PY `3709.7 ms`（`2364.14 MB`）vs RS `3433.4 ms`（`1424.73 MB`）= **1.08x 更快、1.66x 省 RAM**。Live `記憶`：PY `3542.5 ms`（`2363.81 MB`）vs RS `4466.8 ms`（`1434.23 MB`）= `0.79x`、**1.65x 省 RAM**（top-2 一致）。確定性 mock-embed（`SQLite 索引與向量搜尋`）：PY `13487.1 ms`（`1315.00 MB`）vs RS **`5176.3 ms`（`1024.34 MB`）** = **2.61x 更快、1.28x 省 RAM**（top-4 完全一致）。 |
| 4 | Live OpenAI Embed Write（`auto run --step embed`，隔離 2 筆 store） | **PASS** | `rc=0`、`embedded=2`、`model=text-embedding-3-large`、`seconds=0.3`，兩筆皆為 `12288` bytes（`3072d f32`），`auto search "SQLite WAL" --mode semantic --no-rerank` 命中 `True`。 |
| 5 | Live `claude -p --model haiku` curate（`auto run --step curate --max-llm-calls 1`，隔離 store） | **PASS** | `rc=0`、`10691 ms`、`llm_calls=1`、`llm_failures=0`、`input_tokens=2197`、`output_tokens=2099`、`cost_usd=0.0014887`、`sessions_curated=1`、`memories_added=3`、`topics_created=2`，summary 與 3 筆 memories 寫入正常。 |
| 6 | 真實 PTY `review ui` TUI 互動（`j`, `k`, `a`, `q`） | **PASS** | `PTY exit=0`、`captured_bytes=2210`，SQLite 狀態更新為 `[('first TUI test entry.', 'approved'), ('second TUI test entry.', 'pending')]`。 |
| 7 | Live `/Applications/S2M Console.app` GUI + `auto serve` 子行程 | **PASS** | GUI `PID 92993`（`120.03 MB` RSS）拉起子行程 `PID 93037`（`/Users/waynetu/.local/bin/session2memory auto serve --store /Users/waynetu/.local/share/session2memory/store`，**`11.73 MB` RSS**）；`osascript` 正常結束後 **`leftovers after quit: 0`**。 |
| 8 | `parity_harness.py` & `uv run ruff check .` | **PASS** | `parity_harness.py`：**45 PASS, 0 FAIL（exit 0）**；`uv run ruff check .`：**All checks passed!（exit 0）**。 |

### 誠實剩餘效能備註與回退方式

- **`session-start-hook`**：修正後已由 `8.7s / 10.1s` 降至 **`1.33s / 1.98s`**（`json_eq=True`、RSS 較 Python 低 `1.37x–1.74x`），但因在 20k–25k 檔規模下仍同步走訪 `claude`/`codex`/`grok` 目錄，牆鐘仍比 Python（`593 ms / 788 ms`）慢約 `2.2x–2.5x`，可列為後續針對性優化（例如平行目錄走訪或更淺層的 mtime 預篩）。
- **Local ONNX `--rerank`**：功能與排序完全對齊且比 Python `fastembed` 省下約 **930–940 MB RAM**（`1.42 GB` vs `2.36 GB`），速度依 OS cache 與 live API 抖動落在 `0.79x–2.61x`。
- **Python `session2memory.adapters` entry points**：已實測確認 `.venv` 與 `uv tool` 均無安裝任何第三方 adapter plugins（`venv_eps: []`、`uv_tool_eps: []`）。
- **獨立排程 checkout**：`/Users/waynetu/Agent_code/session2memory-nightly` 仍維持在乾淨的 `origin/main`（`def87c5`），刻意保留未動，待使用者決定是否 commit/push 後再切換。
- **回退 `~/.claude/settings.json`**：
  ```bash
  cp -p ~/.claude/settings.json.bak-s2m-rust ~/.claude/settings.json
  ```

## 9. Phase 5: Dreaming, Latency & Quarantine Optimizations

Phase 5 補上壞檔隔離（防止單一損毀 session 卡死 `LAST_SCAN_KEY`）、將 `session-start-hook` 壓進 `<200 ms`、消除首次 `auto export` 的 APFS overhead（讓 `benchmark.py` 達 **12/12 PASS ≥2.0x**）、為 `auto serve` 加入可重用且帶 120s idle TTL 的 `LocalOnnxReranker`，並完成夜間「做夢」reconcile 參數與 HKS `derived_cache` 預熱。

### 優化項目與實測診斷

- **`scan` 壞檔隔離（`s2m-auto/src/scan.rs`、`run.rs`、`s2m-cli/src/auto_bridge.rs`）**：
  - 新增 `SCAN_BAD_FILES_KEY = "scan_bad_files"`（儲存 `{path: mtime_ns}`，上限 `MAX_BAD_FILES = 500` 保留最新 `mtime_ns`）、`error_paths`（上限 `MAX_ERROR_PATHS = 20`）、`quarantined_errors`，並支援 `openclaw-native` per-session 隔離。
  - 檔案損毀且 `mtime_ns` 未變時直接跳過（計入 `quarantined_errors` 而非 `read_errors`），讓 `LAST_SCAN_KEY` 得以在 `read_errors == 0` 時正常推進；`mtime_ns` 改變時自動重試，恢復後清除該筆記錄；`dry_run` 絕不寫入 DB/meta。
  - **實機 `--dry-run --step scan --json` 診斷**（`rc=0`，`68,696.0 ms`，DB `size` / `mtime_ns` 未變）：抓出自 `2026-12-26T19:30:05+00:00` 起卡住 `LAST_SCAN_KEY` 的唯一罪魁（`read_errors: 1`，`files_seen: 3063`，`sessions_new: 550`，`sessions_updated: 23`，`sessions_unchanged: 2488`，`by_tool: {"claude": 108, "codex": 199, "grok": 18, "openclaw-native": 248}`）：
    `/Users/waynetu/.codex/sessions/2026/12/27/rollout-2026-12-27T07-40-03-01a2b4b9-c203-7e62-a3b7-a9d8367f00cc.jsonl`（第 14 行格式損毀）。
  - 隔離 `.jsonl.zst` 損毀檔端對端驗證：第 1 次 `read_errors=1, len(error_paths)=1` → 第 2 次 `read_errors=0, quarantined_errors=1`。
- **`session-start-hook` 延遲優化（`s2m-state/src/session_start.rs`、`s2m-cli/src/auto_bridge.rs`）**：
  - `muse` 改為 depth-pruned `fs::read_dir`（`<root>/YYYY/MM/DD/<sid>/session.jsonl`，略過 dotfile，剪枝嚴格早於 `cutoff - 48h` 以保護時區與跨年邊界如 `2026-12-31` → `2027-01-01`）。
  - `cursor`（2 層 `store.db`）與 `cursor-cli`（`agent-transcripts/*.jsonl` 與巢狀 `<sid>/*.jsonl`）移除無界 `WalkDir`，並與 `antigravity`/`muse` 透過 `std::thread::scope` 並行走訪（`s2m-state` 的 `claude`/`codex`/`grok`/`extra` 亦改為並行）；`--openclaw-state-dir` 本身僅增加約 **`3.0 ms`**（先前 `+650 ms` 為冷快取／背景雜訊）。
  - 加上 Python 對齊的 `MAX_OPENED_SESSIONS = 8`、`MAX_PARSE_BYTES` 過濾與精確 `resolve_non_strict(cwd) == target_ws` 比對。
  - **延遲進展**（1 warmup + 5 runs 中位數，隔離 `--seen-dir`，`json_eq=True`）：從初始 `8,708 / 10,132 ms` → Phase 4 `1,328.5 / 1,977.7 ms` → **Phase 5 post-#136 `182.8 / 196.0 ms`**：

| Variant | Parity | PY Wall / CPU / RSS | RS Wall / CPU / RSS | Speedup | RSS Ratio |
|---|---|---|---|---:|---:|
| `session-start-hook`（無 openclaw） | `json_eq=True` | `323.2 ms` / `270 ms` / `42.73 MB` | **`182.8 ms`** / `250 ms` / `26.25 MB` | **1.77x** | **1.63x** |
| `session-start-hook`（含 openclaw） | `json_eq=True` | `562.6 ms` / `380 ms` / `42.77 MB` | **`196.0 ms`** / `260 ms` / `26.19 MB` | **2.87x** | **1.63x** |

- **首次 `auto export` APFS 優化（`s2m-auto/src/export.rs`）**：
  - 目標檔尚不存在時直接 `fs::write`（既有的覆寫仍保留原子 temp+rename）；`rayon` pool 上限為 `bounded_threads().clamp(1, 4)`。
  - `auto export initial`（3k sess / 50 proj）從 `289.5 ms / 900.0 ms CPU / 1.51x` 進步至 **`157.8 ms / 370.0 ms CPU / 2.45x`（3.00x 省 RAM）**，`benchmark.py` 達成 **12/12 PASS ≥2.0x**。
- **`auto serve` 常駐 `LocalOnnxReranker`（`s2m-cli/src/serve.rs`、`s2m-auto/src/semantic.rs`）**：
  - 新增 `RERANKER_IDLE_TTL = 120s`、`cached_vec`（DB `(dev, ino)` 變更、寫入或 `vectors_rev` 變動時自動失效），並新增 `semantic-search` 與 `unload-reranker` RPC。
  - 實測 44,897 × 3072d（mock embed）：cold `5,049.9 ms`（`1,004.45 MB`）→ warm **`2,916.9 ms`**（**1.73x**，`1,419.20 MB`）；呼叫 `unload-reranker`（`198.3 ms`）後 **`RSS 1,419.20 → 510.97 MB`**（釋放約 **908 MB**）。
- **夜間「做夢」reconcile 調校（保留 `SESSION2MEMORY_AUTO_CURATE_SCOPE=all`）**：
  - `scripts/nightly-auto.sh` 預設值調整為 `SESSION2MEMORY_AUTO_MAX_RECONCILE_CALLS=20`（原 `5`）與 `SESSION2MEMORY_AUTO_MAX_RETOPIC_CALLS=12`（原 `6`）。
  - 備份 `~/Library/LaunchAgents/com.waynetu.session2memory-auto.plist` → `.bak-s2m-reconcile`，寫入上述兩組 env vars（保留 `CURATE_SCOPE=all`、`MAX_LLM_CALLS=80`），`plutil -lint` OK，並完成 `bootout` / `bootstrap` 重載（`launchctl list` 顯示 `- 0 com.waynetu.session2memory-auto`）。
- **HKS `derived_cache` 預熱與乾跑檢查（零修改 `Hybrid-Knowledge-System` 原始碼）**：
  - `ks-session-memory`：`graph=1, wiki_page=244, page_tree=244`，`PRAGMA quick_check: ok`，`ks query "session2memory" --writeback=no` 為 **`1,252.1 ms`**（baseline `1,208.8 ms`）。
  - `ks-session-knowledge`：`graph=1, wiki_page=19,137, page_tree=19,096`，`PRAGMA quick_check: ok`，`ks query "session2memory" --writeback=no` 從 **`9,255.1 ms` 降至 `3,846.8 ms`（2.41x 加速）**。
  - `ks update ~/.local/share/session2memory/store/memory --prune --dry-run`：`rc=0`，`12,444.0 ms`（`unchanged=0, stale=19,058, new=17,890, missing=37, planned=36,985`；下次正式 nightly update 將規劃 36,985 筆）。

### Phase 5 Bug Hunt 與驗證總表

審計共抓出 **2 項問題（1 HIGH、1 MEDIUM）**，全數修正並複驗（0 open bugs）：
- **[HIGH FIXED]** `auto_bridge.rs:604-628`：`openclaw-native` per-session 迴圈補上 `bad_files.get(&key_posix) == Some(&db_mtime)` 前置檢查與恢復後的 `record_recovered(&key_path)`，避免單一損毀 `event_zstd` 永久卡住 `LAST_SCAN_KEY`。
- **[MEDIUM FIXED]** `auto_bridge.rs:1007-1115`：`find_extra_hook_candidates` 的 `matches_ws` 收緊為精確 `resolve_non_strict(cwd) == target_ws`（對齊 Python `_same`），並於 `.take(MAX_OPENED_SESSIONS)` 前加上 `size <= MAX_PARSE_BYTES` 過濾。

| 驗證命令 | 結果 |
|---|---|
| `cargo test --workspace --manifest-path rust/Cargo.toml --quiet` | **78 passed, 0 failed**（`s2m-core`: 12, `s2m-index`: 5, `s2m-adapters`: 19, `s2m-state`: 12, `s2m-auto`: 21, `s2m-cli`: 9） |
| `cargo clippy --workspace --all-targets --manifest-path rust/Cargo.toml -- -D warnings` | **0 warnings, 0 errors** |
| `cargo build --release --manifest-path rust/Cargo.toml` | **0 warnings, 0 errors**（**`9.41 MB`** stripped, fat LTO，較 Python `247.36 MB` 小 **26.3x / -96.2%**） |
| `uv run python rust/tests/parity_harness.py` | **45 PASS, 0 FAIL** |
| `uv run python rust/tests/benchmark.py` | **12/12 PASS ≥2.0x**（見下表） |
| `uv run pytest -q` | **651 passed, 0 failed**（已修復 `tests/test_console.py` 與 `tests/test_auto_pipeline.py` 日期漂移；2 個上游 click/typer deprecation warnings） |
| `uv run ruff check .` | **0 errors** |
| `uv run mypy src/session2memory` | **0 errors**（70 source files） |

### Phase 5 Synthetic Benchmark（`rust/tests/benchmark.py` — 12/12 PASS ≥2.0x）

- **Footprint**：Python `247.36 MB`（`.venv` `245.68` + `src/session2memory` `1.68`）vs Rust **`9.41 MB`** stripped release binary -> **26.3x smaller（-96.2%）**

| Workload | PY Wall (ms) | RS Wall (ms) | Speedup | PY CPU (ms) | RS CPU (ms) | PY RSS (MB) | RS RSS (MB) | RSS Ratio | RSS Δ% | Goal (≥2x) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| Cold CLI `--help` | 206.8 | 13.8 | **15.02x** | 170.0 | 0.0 | 38.16 | 5.44 | **7.02x** | -85.7% | PASS |
| `discover` (isolated HOME) | 158.0 | 12.2 | **12.92x** | 130.0 | 0.0 | 31.42 | 5.86 | **5.36x** | -81.4% | PASS |
| `import` (520 sessions, 120 `.zst`, CJK) | 5282.8 | 73.0 | **72.35x** | 4440.0 | 50.0 | 38.62 | 19.16 | **2.02x** | -50.4% | PASS |
| `auto scan` (520 sessions, 120 `.zst`) | 116.5 | 14.6 | **7.99x** | 100.0 | 0.0 | 32.88 | 9.14 | **3.60x** | -72.2% | PASS |
| `auto search` (semantic 7k x 1024d f32) | 256.5 | 34.7 | **7.38x** | 200.0 | 10.0 | 119.28 | 25.95 | **4.60x** | -78.2% | PASS |
| `auto console overview` (7k store) | 87.5 | 8.6 | **10.21x** | 80.0 | 0.0 | 33.77 | 9.11 | **3.71x** | -73.0% | PASS |
| `auto console memories` (2k rows) | 102.4 | 15.5 | **6.62x** | 90.0 | 0.0 | 42.19 | 16.94 | **2.49x** | -59.9% | PASS |
| `auto console sessions` (200/5k) | 94.1 | 12.0 | **7.86x** | 80.0 | 0.0 | 34.08 | 9.48 | **3.59x** | -72.2% | PASS |
| `worklog` (1k candidates) | 139.8 | 14.6 | **9.55x** | 100.0 | 0.0 | 35.84 | 9.22 | **3.89x** | -74.3% | PASS |
| `handoff` (320 codex sessions) | 299.7 | 17.7 | **16.94x** | 270.0 | 0.0 | 32.11 | 9.03 | **3.56x** | -71.9% | PASS |
| `auto export initial` (3k sess / 50 proj) | 386.8 | 157.8 | **2.45x** | 350.0 | 370.0 | 40.53 | 13.52 | **3.00x** | -66.7% | PASS |
| `auto export incr` (3k unchanged) | 190.9 | 25.9 | **7.36x** | 180.0 | 30.0 | 40.64 | 14.36 | **2.83x** | -64.7% | PASS |

- Wave-parallel `embed`（1,056 pending = 9 batches @ 40ms/batch mock HTTP）：`c=1` `408.9 ms`（`11.52 MB`）vs `c=4` **`148.0 ms`**（`12.28 MB`）= **2.76x**，vectors `1056 == 1056`。

### ChromaDB 舊備份清理指令（待 1–2 次 05:30 排程成功後再手動執行，目前刻意保留！）

兩個 HKS store 的舊 ChromaDB 備份共 **`602 MB`**（`14M + 12M + 270M + 306M`），目前仍完整保留作為回退依據；確認 1–2 次夜間 `05:30` 排程皆順利完成後，再視需要手動刪除：

```bash
rm -rf \
  /Users/waynetu/Agent_code/Hybrid-Knowledge-System/.hks-runs/openai/ks-session-memory/vector/db/chroma.sqlite3 \
  /Users/waynetu/Agent_code/Hybrid-Knowledge-System/.hks-runs/openai/ks-session-memory/vector/db/55179b14-a4ad-4187-937a-4d80c2932238 \
  /Users/waynetu/Agent_code/Hybrid-Knowledge-System/.hks-runs/openai/ks-session-knowledge/vector/db/chroma.sqlite3 \
  /Users/waynetu/Agent_code/Hybrid-Knowledge-System/.hks-runs/openai/ks-session-knowledge/vector/db/1294f5e9-3c8b-4417-870d-8f3900c63f33
```

### 回退 plist 調校（如需還原原 `5`/`6` 上限）

```bash
cp -p ~/Library/LaunchAgents/com.waynetu.session2memory-auto.plist.bak-s2m-reconcile \
      ~/Library/LaunchAgents/com.waynetu.session2memory-auto.plist
launchctl bootout "gui/$(id -u)" ~/Library/LaunchAgents/com.waynetu.session2memory-auto.plist
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.waynetu.session2memory-auto.plist
```
