#!/usr/bin/env python3
"""Benchmark suite comparing Python vs Rust `session2memory`.

Measures:
- Artifact footprint / size (Rust stripped release binary vs Python .venv + src/session2memory)
- Median wall-clock latency (ms) over 5 runs after 1 warmup run
- Peak RSS (MB) via `/usr/bin/time -l` (macOS `maximum resident set size`, bytes)

Workloads:
1. Cold CLI `--help`
2. `discover` (isolated HOME with seeded fixtures)
3. Large multi-tool `import` (520 sessions incl. `.jsonl.zst` Codex sessions & CJK text)
4. `auto run --step scan --json` on 520 sessions incl. `.jsonl.zst`
5. `auto search` (semantic 1024-dim f32 cosine + keyword) on 2,000 memories + 5,000 sessions
6. `auto console overview`, `memories`, `sessions` on that large store
7. `worklog` & `handoff`
"""

from __future__ import annotations

import array
import json
import math
import os
import re
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
PY_BIN = REPO_ROOT / ".venv" / "bin" / "session2memory"
RS_BIN = REPO_ROOT / "rust" / "target" / "release" / "session2memory"
ZSTD_BIN = shutil.which("zstd") or "/opt/homebrew/bin/zstd"
TIME_BIN = "/usr/bin/time"

EMBED_MODEL = "intfloat/multilingual-e5-large"
EMBED_DIM = 1024
WARMUP = 1
RUNS = 5


@dataclass
class BenchResult:
    name: str
    py_ms: float
    rs_ms: float
    py_cpu_ms: float
    rs_cpu_ms: float
    py_rss_mb: float
    rs_rss_mb: float

    @property
    def speedup(self) -> float:
        return self.py_ms / self.rs_ms if self.rs_ms > 0 else float("inf")

    @property
    def rss_ratio(self) -> float:
        return self.py_rss_mb / self.rs_rss_mb if self.rs_rss_mb > 0 else float("inf")

    @property
    def speed_pct(self) -> float:
        return (self.speedup - 1.0) * 100.0

    @property
    def rss_reduction_pct(self) -> float:
        return (1.0 - self.rs_rss_mb / self.py_rss_mb) * 100.0 if self.py_rss_mb > 0 else 0.0


def dir_size_bytes(path: Path) -> int:
    total = 0
    if path.is_file():
        return path.stat().st_size
    for dirpath, _dirnames, filenames in os.walk(path):
        for fn in filenames:
            fp = os.path.join(dirpath, fn)
            if not os.path.islink(fp):
                try:
                    total += os.path.getsize(fp)
                except OSError:
                    pass
    return total


def make_env(home: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin:/opt/homebrew/bin"),
        "HOME": str(home),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "LANG": "en_US.UTF-8",
        "LC_ALL": "en_US.UTF-8",
        "TMPDIR": str(home / "tmp"),
        "NO_COLOR": "1",
    }
    (home / "tmp").mkdir(parents=True, exist_ok=True)
    if extra:
        env.update(extra)
    return env


def run_timed(
    cmd: list[str], *, env: dict[str, str], timeout: float = 120.0
) -> tuple[float, float, float]:
    """Run command under `/usr/bin/time -l`, returning (wall_ms, cpu_ms, peak_rss_mb)."""
    t0 = time.perf_counter()
    proc = subprocess.run(
        [TIME_BIN, "-l", *cmd],
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0:
        raise RuntimeError(
            f"cmd failed ({proc.returncode}): {' '.join(cmd)}\nstderr={proc.stderr[-800:]}"
        )
    m = re.search(r"(\d+)\s+maximum resident set size", proc.stderr)
    if not m:
        raise RuntimeError(f"could not parse RSS from /usr/bin/time -l:\n{proc.stderr[-400:]}")
    rss_bytes = int(m.group(1))
    # On macOS `/usr/bin/time -l` reports bytes.
    rss_mb = rss_bytes / (1024.0 * 1024.0)
    mu = re.search(r"([0-9.]+)\s+user", proc.stderr)
    ms = re.search(r"([0-9.]+)\s+sys", proc.stderr)
    cpu_ms = ((float(mu.group(1)) if mu else 0.0) + (float(ms.group(1)) if ms else 0.0)) * 1000.0
    return elapsed_ms, cpu_ms, rss_mb


def bench_workload(
    name: str,
    py_cmd: list[str],
    rs_cmd: list[str],
    *,
    env: dict[str, str],
    before_run=None,
    runs: int = RUNS,
    warmup: int = WARMUP,
) -> BenchResult:
    print(f"Benchmarking: {name} ({warmup} warmup + {runs} runs)...", flush=True)
    for w in range(warmup):
        if before_run:
            before_run("py", f"w{w}")
        run_timed(py_cmd, env=env)
        if before_run:
            before_run("rs", f"w{w}")
        run_timed(rs_cmd, env=env)

    py_times, py_cpus, py_rss = [], [], []
    rs_times, rs_cpus, rs_rss = [], [], []
    for i in range(runs):
        if before_run:
            before_run("py", f"r{i}")
        t_ms, c_ms, rss_mb = run_timed(py_cmd, env=env)
        py_times.append(t_ms)
        py_cpus.append(c_ms)
        py_rss.append(rss_mb)

        if before_run:
            before_run("rs", f"r{i}")
        t_ms, c_ms, rss_mb = run_timed(rs_cmd, env=env)
        rs_times.append(t_ms)
        rs_cpus.append(c_ms)
        rs_rss.append(rss_mb)

    res = BenchResult(
        name=name,
        py_ms=statistics.median(py_times),
        rs_ms=statistics.median(rs_times),
        py_cpu_ms=statistics.median(py_cpus),
        rs_cpu_ms=statistics.median(rs_cpus),
        py_rss_mb=statistics.median(py_rss),
        rs_rss_mb=statistics.median(rs_rss),
    )
    print(
        f"  PY: {res.py_ms:7.1f} ms (cpu {res.py_cpu_ms:6.1f}) | {res.py_rss_mb:6.2f} MB   "
        f"RS: {res.rs_ms:6.1f} ms (cpu {res.rs_cpu_ms:5.1f}) | {res.rs_rss_mb:6.2f} MB   "
        f"({res.speedup:.2f}x faster, {res.rss_ratio:.2f}x less RAM)",
        flush=True,
    )
    return res


def seed_large_sessions(home: Path, root: Path) -> dict[str, Path]:
    """Seed 520 sessions across codex (plain + .jsonl.zst), claude, qwen with CJK text."""
    codex_root = home / ".codex" / "sessions" / "2026" / "05" / "22"
    codex_root.mkdir(parents=True, exist_ok=True)
    claude_root = home / ".claude" / "projects" / "bench-proj"
    claude_root.mkdir(parents=True, exist_ok=True)
    qwen_root = home / ".qwen" / "projects" / "bench-proj" / "chats"
    qwen_root.mkdir(parents=True, exist_ok=True)

    ws = root / "bench_ws"
    ws.mkdir(parents=True, exist_ok=True)
    (ws / ".git").mkdir(exist_ok=True)

    target_ts = datetime(2026, 5, 22, 12, 0, 0, tzinfo=UTC).timestamp()

    # 200 plain Codex sessions + 120 zstd-compressed Codex sessions
    zst_batch_dir = root / "zst_staging"
    zst_batch_dir.mkdir(parents=True, exist_ok=True)
    for i in range(320):
        lines = [
            json.dumps(
                {
                    "type": "session_meta",
                    "payload": {
                        "id": f"bench-codex-{i:04d}",
                        "timestamp": f"2026-05-22T{(i % 24):02d}:{(i % 60):02d}:00Z",
                        "cwd": str(ws),
                    },
                }
            ),
            json.dumps(
                {
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [
                            {
                                "type": "input_text",
                                "text": (
                                    f"Decision: 效能測試 #{i} "
                                    "使用原生 zstd 串流與 SQLite WAL 模式。"
                                ),
                            }
                        ],
                    },
                }
            ),
            json.dumps(
                {
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [
                            {
                                "type": "output_text",
                                "text": (
                                    f"已完成 #{i} 的 benchmark 實作，"
                                    "保留 UTF-8 CJK 安全切片並驗證無路徑外洩。"
                                ),
                            }
                        ],
                    },
                }
            ),
            json.dumps(
                {
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [
                            {
                                "type": "input_text",
                                "text": (
                                    "Constraint: 不要把原始 transcript 路徑寫進 "
                                    f"daily/2026-05-22.md (#{i})。"
                                ),
                            }
                        ],
                    },
                }
            ),
        ]
        body = "\n".join(lines) + "\n"
        if i < 200:
            p = codex_root / f"rollout-{i:04d}.jsonl"
            p.write_text(body, encoding="utf-8")
            os.utime(p, (target_ts, target_ts))
        else:
            p = zst_batch_dir / f"rollout-{i:04d}.jsonl"
            p.write_text(body, encoding="utf-8")
            out_zst = codex_root / f"rollout-{i:04d}.jsonl.zst"
            subprocess.run([ZSTD_BIN, "-q", "-f", str(p), "-o", str(out_zst)], check=True)
            os.utime(out_zst, (target_ts, target_ts))

    # 100 Claude sessions
    for i in range(100):
        lines = [
            json.dumps(
                {
                    "type": "user",
                    "sessionId": f"bench-claude-{i:04d}",
                    "cwd": str(ws),
                    "timestamp": f"2026-05-22T{(i % 24):02d}:{(i % 60):02d}:00Z",
                    "message": {
                        "role": "user",
                        "content": f"Preference: Claude 記憶檢索 #{i} 維持繁體中文摘要。",
                    },
                }
            ),
            json.dumps(
                {
                    "type": "assistant",
                    "sessionId": f"bench-claude-{i:04d}",
                    "cwd": str(ws),
                    "timestamp": f"2026-05-22T{(i % 24):02d}:{(i % 60):02d}:30Z",
                    "message": {
                        "role": "assistant",
                        "content": f"已確認 Claude 對話 #{i} 符合 HKS 輸出格式。",
                    },
                }
            ),
        ]
        p = claude_root / f"claude-{i:04d}.jsonl"
        p.write_text("\n".join(lines) + "\n", encoding="utf-8")
        os.utime(p, (target_ts, target_ts))

    # 100 Qwen sessions (total: 320 + 100 + 100 = 520 sessions)
    for i in range(100):
        lines = [
            json.dumps(
                {
                    "type": "user",
                    "sessionId": f"bench-qwen-{i:04d}",
                    "cwd": str(ws),
                    "timestamp": f"2026-05-22T{(i % 24):02d}:{(i % 60):02d}:00Z",
                    "message": {
                        "role": "user",
                        "content": [{"text": f"Decision: Qwen 測試 #{i} 使用 CJK bigram 搜尋。"}],
                    },
                }
            ),
            json.dumps(
                {
                    "type": "model",
                    "sessionId": f"bench-qwen-{i:04d}",
                    "cwd": str(ws),
                    "timestamp": f"2026-05-22T{(i % 24):02d}:{(i % 60):02d}:30Z",
                    "message": {
                        "role": "model",
                        "content": [{"text": f"Qwen 回覆 #{i} 已完成驗證。"}],
                    },
                }
            ),
        ]
        p = qwen_root / f"qwen-{i:04d}.jsonl"
        p.write_text("\n".join(lines) + "\n", encoding="utf-8")
        os.utime(p, (target_ts, target_ts))

    return {
        "ws": ws,
        "codex": home / ".codex" / "sessions",
        "claude": home / ".claude" / "projects",
        "qwen": home / ".qwen",
    }


def seed_large_vector_store(store_dir: Path) -> list[float]:
    """Pre-populate 2,000 memories + 5,000 session summaries with 1024-dim f32 vectors."""
    store_dir.mkdir(parents=True, exist_ok=True)
    db_path = store_dir / "session2memory.db"
    code = f"""
from pathlib import Path
from session2memory.auto.store import AutoStore
from session2memory.state.store import StateStore
s = StateStore.open(Path({str(db_path)!r}))
s.close()
a = AutoStore.open(Path({str(db_path)!r}))
a.close()
"""
    subprocess.run([str(REPO_ROOT / ".venv" / "bin" / "python"), "-c", code], check=True)

    # Generate 64 orthogonal-ish basis vectors quickly and reuse shifted combinations
    # for fast seeding while still keeping genuine 1024-dim f32 blobs.
    def make_vec(seed: int) -> bytes:
        base = seed % 64
        phase = (seed // 64) * 0.17
        vals = [math.sin((base + 1) * (j + 1) * 0.011 + phase) for j in range(EMBED_DIM)]
        norm = math.sqrt(sum(x * x for x in vals)) or 1.0
        arr = array.array("f", (x / norm for x in vals))
        if sys.byteorder != "little":
            arr.byteswap()
        return arr.tobytes()

    q_vals = [math.sin(7 * (j + 1) * 0.011 + 0.34) for j in range(EMBED_DIM)]
    q_norm = math.sqrt(sum(x * x for x in q_vals)) or 1.0
    q_vec = [x / q_norm for x in q_vals]

    conn = sqlite3.connect(db_path)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA synchronous=OFF")
    now = "2026-11-15T08:00:00+00:00"
    conn.execute("INSERT OR REPLACE INTO auto_meta VALUES ('embed_model', ?)", (EMBED_MODEL,))
    topics = [
        (f"t_{i:02d}", "coding", f"Topic {i}", f"topic {i}", f"Topic description {i}", now, now)
        for i in range(10)
    ]
    conn.executemany("INSERT OR REPLACE INTO auto_topics VALUES (?,?,?,?,?,?,?)", topics)

    sessions = []
    vectors = []
    for i in range(5000):
        sk = f"codex:vec-s-{i:05d}"
        proj = f"/repo/proj-{i % 12}"
        ts = (datetime(2026, 11, 1, tzinfo=UTC) + timedelta(minutes=i * 3)).isoformat()
        sessions.append(
            (
                sk,
                "codex",
                f"vec-s-{i:05d}",
                None,
                "coding",
                proj,
                f"Session title {i} 效能最佳化",
                f"Summary {i}: tuned SQLite WAL vector scan and zstd decompression pipeline.",
                "llm",
                f"digest {i}",
                1,
                1,
                ts,
                now,
            )
        )
        vectors.append((sk, EMBED_MODEL, f"sd{i:05d}", make_vec(i)))

    conn.executemany("INSERT INTO auto_sessions VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)", sessions)

    cols = [c[1] for c in conn.execute("PRAGMA table_info(auto_memories)").fetchall()]
    has_topic = "topic_id" in cols
    mems = []
    kinds = ("decision", "constraint", "pitfall", "fact", "preference", "procedure")
    for i in range(2000):
        mid = f"m_vec_{i:05d}"
        proj = f"/repo/proj-{i % 12}"
        ts = (datetime(2026, 11, 1, tzinfo=UTC) + timedelta(minutes=i * 5)).isoformat()
        row = (
            mid,
            proj,
            "coding",
            kinds[i % len(kinds)],
            f"Memory {i}: prefer native zstd and per-kind vector ranking 向量檢索策略 #{i}.",
            f"memory {i}: prefer native zstd and per-kind vector ranking 向量檢索策略 #{i}.",
            "active",
            ts,
            ts,
            ts,
            None,
            json.dumps([f"codex:vec-s-{i:05d}"]),
        )
        if has_topic:
            row = (*row, f"t_{i % 10:02d}")
        mems.append(row)
        vectors.append((mid, EMBED_MODEL, f"md{i:05d}", make_vec(i + 5000)))

    if has_topic:
        conn.executemany(
            (
                "INSERT INTO auto_memories "
                "(memory_id, project, scope, kind, text, text_norm, status, "
                "created_at, updated_at, last_confirmed_at, supersedes_id, "
                "evidence_json, topic_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)"
            ),
            mems,
        )
    else:
        conn.executemany(
            (
                "INSERT INTO auto_memories "
                "(memory_id, project, scope, kind, text, text_norm, status, "
                "created_at, updated_at, last_confirmed_at, supersedes_id, "
                "evidence_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)"
            ),
            mems,
        )

    conn.executemany("INSERT INTO auto_vectors VALUES (?,?,?,?)", vectors)

    # Also seed 1,000 candidates for `worklog` benchmark
    cand_rows = [
        (
            f"c_{i:05d}",
            f"2026-05-{(i % 28) + 1:02d}",
            f"repo-{i % 8}",
            "decision" if i % 2 == 0 else "completed",
            f"Benchmark candidate entry #{i} 中文工作紀錄",
            f"benchmark candidate entry #{i} 中文工作紀錄",
            "marker",
            None,
            None,
            1,
            f"e_{i:012x}",
            f"r_{i:012x}",
            "pending",
            "",
            "codex",
            f"s-{i:05d}",
            f"/tmp/fake_{i}.jsonl",
            1,
            1,
            f"sha256:{i:064x}",
            f"/repo/proj-{i % 8}",
            None,
        )
        for i in range(1000)
    ]
    conn.executemany(
        "INSERT INTO candidates VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", cand_rows
    )

    conn.execute(
        (
            "INSERT INTO auto_runs VALUES "
            "('run_bench', '2026-11-15T07:50:00+00:00', '2026-11-15T07:55:00+00:00', ?)"
        ),
        (json.dumps({"scan": {"seen": 5000}}),),
    )
    conn.commit()
    conn.close()
    return q_vec


def start_mock_embed_server(q_vec: list[float]) -> tuple[HTTPServer, int]:
    body_bytes = json.dumps({"data": [{"embedding": q_vec, "index": 0}]}).encode("utf-8")

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            _ = self.rfile.read(length)
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body_bytes)))
            self.end_headers()
            self.wfile.write(body_bytes)

        def log_message(self, *args: Any) -> None:
            pass

    srv = HTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, port


def _seed_export_store(store_dir: Path, *, n_sessions: int, n_projects: int) -> None:
    """Seed store with `n_sessions` summarized sessions & memories across `n_projects`."""
    store_dir.mkdir(parents=True, exist_ok=True)
    db_path = store_dir / "session2memory.db"
    code = f"""
from pathlib import Path
from session2memory.auto.store import AutoStore
from session2memory.state.store import StateStore
s = StateStore.open(Path({str(db_path)!r}))
s.close()
a = AutoStore.open(Path({str(db_path)!r}))
a.close()
"""
    subprocess.run([str(REPO_ROOT / ".venv" / "bin" / "python"), "-c", code], check=True)
    conn = sqlite3.connect(db_path)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA synchronous=OFF")
    now = "2026-11-15T08:00:00+00:00"
    sessions = []
    for i in range(n_sessions):
        proj = f"/repo/exp-proj-{i % n_projects:02d}"
        ts = (datetime(2026, 11, 1, tzinfo=UTC) + timedelta(minutes=i)).isoformat()
        sessions.append(
            (
                f"codex:exp-s-{i:05d}",
                "codex",
                f"exp-s-{i:05d}",
                None,
                "coding",
                proj,
                f"Export session {i} 匯出測試",
                f"Summary {i}: incremental export benchmark with CJK 內容與穩定輸出。",
                "llm",
                f"digest {i}",
                1,
                1,
                ts,
                now,
            )
        )
    conn.executemany(
        "INSERT INTO auto_sessions VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)", sessions
    )
    cols = [c[1] for c in conn.execute("PRAGMA table_info(auto_memories)").fetchall()]
    has_topic = "topic_id" in cols
    mems = []
    for i in range(n_projects * 4):
        proj = f"/repo/exp-proj-{i % n_projects:02d}"
        row = (
            f"m_exp_{i:04d}",
            proj,
            "coding",
            "decision",
            f"Export memory {i}: prefer deterministic markdown output.",
            f"export memory {i}: prefer deterministic markdown output.",
            "active",
            now,
            now,
            now,
            None,
            json.dumps([f"codex:exp-s-{i:05d}"]),
        )
        if has_topic:
            row = (*row, None)
        mems.append(row)
    if has_topic:
        conn.executemany(
            (
                "INSERT INTO auto_memories "
                "(memory_id, project, scope, kind, text, text_norm, status, "
                "created_at, updated_at, last_confirmed_at, supersedes_id, "
                "evidence_json, topic_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)"
            ),
            mems,
        )
    else:
        conn.executemany(
            (
                "INSERT INTO auto_memories "
                "(memory_id, project, scope, kind, text, text_norm, status, "
                "created_at, updated_at, last_confirmed_at, supersedes_id, "
                "evidence_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)"
            ),
            mems,
        )
    conn.commit()
    conn.close()


def _bench_wave_embed(root: Path, env: dict[str, str]) -> str:
    """Compare Rust `embed` concurrency=1 vs concurrency=4 against 40ms/batch mock server."""
    from http.server import ThreadingHTTPServer

    dim = 16
    latency_s = 0.04
    base_vec = [1.0 / math.sqrt(dim)] * dim

    class DelayedEmbedHandler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length))
            inputs = body.get("input", [])
            time.sleep(latency_s)
            data = [{"embedding": base_vec, "index": i} for i in range(len(inputs))]
            out = json.dumps({"data": data}).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)

        def log_message(self, *args: Any) -> None:
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), DelayedEmbedHandler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()

    try:
        print(
            "Benchmarking: wave-parallel embed (1,024 pending = 8x128 batches, 40ms/batch)...",
            flush=True,
        )
        src_store = root / "embed_src"
        _seed_export_store(src_store, n_sessions=1024, n_projects=8)
        emb_env = dict(env)
        emb_env["SESSION2MEMORY_EMBED_API_URL"] = f"http://127.0.0.1:{port}/v1/embeddings"
        emb_env["SESSION2MEMORY_EMBED_API_KEY"] = "bench"
        emb_env["SESSION2MEMORY_EMBED_API_MODEL"] = "mock-embed"

        timings: dict[int, float] = {}
        counts: dict[int, int] = {}
        for conc in (1, 4):
            run_dir = root / f"embed_c{conc}"
            shutil.copytree(src_store, run_dir)
            ms, cpu_ms, rss = run_timed(
                [
                    str(RS_BIN),
                    "auto",
                    "run",
                    "--step",
                    "embed",
                    "--embed-concurrency",
                    str(conc),
                    "--store",
                    str(run_dir),
                ],
                env=emb_env,
            )
            conn = sqlite3.connect(run_dir / "session2memory.db")
            n_vec = int(conn.execute("SELECT count(*) FROM auto_vectors").fetchone()[0])
            conn.close()
            timings[conc] = ms
            counts[conc] = n_vec
            print(
                f"  RS embed c={conc}: {ms:7.1f} ms (cpu {cpu_ms:5.1f}) "
                f"| {rss:5.2f} MB | vectors={n_vec}",
                flush=True,
            )

        sp = timings[1] / timings[4] if timings[4] > 0 else float("inf")
        eq = counts[1] == counts[4]
        return (
            f"| Workload | `c=1` (ms) | `c=4` (ms) | Speedup | Vectors Parity |\n"
            f"|---|---:|---:|---:|---|\n"
            f"| Rust `auto run --step embed` (1,024 rows / 8 batches @ 40ms) "
            f"| {timings[1]:.1f} | {timings[4]:.1f} | **{sp:.2f}x** "
            f"| {'PASS' if eq else 'FAIL'} ({counts[1]} vs {counts[4]}) |"
        )
    finally:
        srv.shutdown()
        srv.server_close()


def main() -> int:
    if not PY_BIN.exists() or not RS_BIN.exists():
        print("ERROR: missing Python or Rust binary", file=sys.stderr)
        return 2

    # 0. Footprint / Size
    py_venv_bytes = dir_size_bytes(REPO_ROOT / ".venv")
    py_src_bytes = dir_size_bytes(REPO_ROOT / "src" / "session2memory")
    py_total_bytes = py_venv_bytes + py_src_bytes
    rs_bin_bytes = RS_BIN.stat().st_size
    size_ratio = py_total_bytes / rs_bin_bytes
    size_red_pct = (1.0 - rs_bin_bytes / py_total_bytes) * 100.0
    print(
        f"Footprint: Python (.venv + src) = {py_total_bytes / (1024 * 1024):.2f} MB "
        f"({py_venv_bytes / (1024 * 1024):.2f} + {py_src_bytes / (1024 * 1024):.2f}), "
        f"Rust stripped release binary = {rs_bin_bytes / (1024 * 1024):.2f} MB "
        f"({size_ratio:.1f}x smaller, -{size_red_pct:.1f}%)\n",
        flush=True,
    )

    results: list[BenchResult] = []
    with tempfile.TemporaryDirectory(prefix="s2m_bench_") as td:
        root = Path(td).resolve()
        home = root / "home"
        home.mkdir()
        env = make_env(home)

        print("Seeding 520 multi-tool sessions (incl. 120 .jsonl.zst + CJK)...", flush=True)
        paths = seed_large_sessions(home, root)
        print("Seeding 2,000 memories + 5,000 sessions with 1024-dim f32 vectors...", flush=True)
        vec_store = root / "vec_store"
        q_vec = seed_large_vector_store(vec_store)
        srv, port = start_mock_embed_server(q_vec)

        try:
            # 1. Cold CLI --help
            results.append(
                bench_workload(
                    "Cold CLI --help",
                    [str(PY_BIN), "--help"],
                    [str(RS_BIN), "--help"],
                    env=env,
                )
            )

            # 2. discover
            results.append(
                bench_workload(
                    "discover (isolated HOME)",
                    [str(PY_BIN), "discover"],
                    [str(RS_BIN), "discover"],
                    env=env,
                )
            )

            # 3. Large multi-tool import (520 sessions incl. 120 .jsonl.zst)
            imp_py = root / "imp_py"
            imp_rs = root / "imp_rs"
            imp_args = [
                "import",
                "--date",
                "2026-05-22",
                "--no-agentic-os",
                "--tool",
                "codex",
                "--source-root",
                f"codex={paths['codex']}",
                "--tool",
                "claude",
                "--source-root",
                f"claude={paths['claude']}",
                "--tool",
                "qwen",
                "--source-root",
                f"qwen={paths['qwen']}",
            ]

            def clean_imp(side: str, _tag: str) -> None:
                d = imp_py if side == "py" else imp_rs
                if d.exists():
                    shutil.rmtree(d)

            results.append(
                bench_workload(
                    "import (520 sessions, 120 .zst, CJK)",
                    [str(PY_BIN), *imp_args, "--output", str(imp_py)],
                    [str(RS_BIN), *imp_args, "--output", str(imp_rs)],
                    env=env,
                    before_run=clean_imp,
                    runs=3,
                    warmup=1,
                )
            )

            # 4. auto run --step scan --json on 520 sessions incl. .jsonl.zst
            scan_py = root / "scan_py"
            scan_rs = root / "scan_rs"

            def clean_scan(side: str, _tag: str) -> None:
                d = scan_py if side == "py" else scan_rs
                if d.exists():
                    shutil.rmtree(d)

            results.append(
                bench_workload(
                    "auto scan (520 sessions, 120 .zst)",
                    [
                        str(PY_BIN),
                        "auto",
                        "run",
                        "--step",
                        "scan",
                        "--json",
                        "--store",
                        str(scan_py),
                    ],
                    [
                        str(RS_BIN),
                        "auto",
                        "run",
                        "--step",
                        "scan",
                        "--json",
                        "--store",
                        str(scan_rs),
                    ],
                    env=env,
                    before_run=clean_scan,
                    runs=3,
                    warmup=1,
                )
            )

            # 5. auto search (semantic 1024-dim f32 cosine on 2k mems + 5k sessions)
            sem_env = dict(env)
            sem_env["SESSION2MEMORY_EMBED_API_URL"] = f"http://127.0.0.1:{port}/v1/embeddings"
            sem_env["SESSION2MEMORY_EMBED_API_KEY"] = "bench"
            sem_env["SESSION2MEMORY_EMBED_API_MODEL"] = EMBED_MODEL
            sem_env["SESSION2MEMORY_EMBED_MODEL"] = EMBED_MODEL
            results.append(
                bench_workload(
                    "auto search (semantic 7k x 1024d f32)",
                    [
                        str(PY_BIN),
                        "auto",
                        "search",
                        "zstd vector ranking 向量",
                        "--mode",
                        "semantic",
                        "--no-rerank",
                        "--limit",
                        "10",
                        "--store",
                        str(vec_store),
                    ],
                    [
                        str(RS_BIN),
                        "auto",
                        "search",
                        "zstd vector ranking 向量",
                        "--mode",
                        "semantic",
                        "--no-rerank",
                        "--limit",
                        "10",
                        "--store",
                        str(vec_store),
                    ],
                    env=sem_env,
                )
            )

            # 6. auto console overview / memories / sessions
            results.append(
                bench_workload(
                    "auto console overview (7k store)",
                    [str(PY_BIN), "auto", "console", "overview", "--store", str(vec_store)],
                    [str(RS_BIN), "auto", "console", "overview", "--store", str(vec_store)],
                    env=env,
                )
            )
            results.append(
                bench_workload(
                    "auto console memories (2k rows)",
                    [
                        str(PY_BIN),
                        "auto",
                        "console",
                        "memories",
                        "--scope",
                        "coding",
                        "--status",
                        "active",
                        "--limit",
                        "2000",
                        "--store",
                        str(vec_store),
                    ],
                    [
                        str(RS_BIN),
                        "auto",
                        "console",
                        "memories",
                        "--scope",
                        "coding",
                        "--status",
                        "active",
                        "--limit",
                        "2000",
                        "--store",
                        str(vec_store),
                    ],
                    env=env,
                )
            )
            results.append(
                bench_workload(
                    "auto console sessions (200/5k)",
                    [
                        str(PY_BIN),
                        "auto",
                        "console",
                        "sessions",
                        "--limit",
                        "200",
                        "--store",
                        str(vec_store),
                    ],
                    [
                        str(RS_BIN),
                        "auto",
                        "console",
                        "sessions",
                        "--limit",
                        "200",
                        "--store",
                        str(vec_store),
                    ],
                    env=env,
                )
            )

            # 7. worklog & handoff
            results.append(
                bench_workload(
                    "worklog (1k candidates)",
                    [
                        str(PY_BIN),
                        "worklog",
                        "--from",
                        "2026-05-01",
                        "--to",
                        "2026-05-31",
                        "--output",
                        str(vec_store),
                    ],
                    [
                        str(RS_BIN),
                        "worklog",
                        "--from",
                        "2026-05-01",
                        "--to",
                        "2026-05-31",
                        "--output",
                        str(vec_store),
                    ],
                    env=env,
                )
            )
            results.append(
                bench_workload(
                    "handoff (320 codex sessions)",
                    [str(PY_BIN), "handoff", "--workspace", str(paths["ws"])],
                    [str(RS_BIN), "handoff", "--workspace", str(paths["ws"])],
                    env=env,
                )
            )

            # 8. Phase 2: Parallel incremental export (3,000 sessions + 50 projects)
            exp_store = root / "exp_store"
            _seed_export_store(exp_store, n_sessions=3000, n_projects=50)
            exp_mem_dir = exp_store / "memory"

            def clean_exp(_side: str, _tag: str) -> None:
                if exp_mem_dir.exists():
                    shutil.rmtree(exp_mem_dir)

            results.append(
                bench_workload(
                    "auto export initial (3k sess/50 proj)",
                    [str(PY_BIN), "auto", "run", "--step", "export", "--store", str(exp_store)],
                    [str(RS_BIN), "auto", "run", "--step", "export", "--store", str(exp_store)],
                    env=env,
                    before_run=clean_exp,
                    runs=3,
                    warmup=1,
                )
            )
            # Ensure export dir is populated before unchanged incremental re-export
            run_timed(
                [str(RS_BIN), "auto", "run", "--step", "export", "--store", str(exp_store)],
                env=env,
            )
            results.append(
                bench_workload(
                    "auto export incr (3k unchanged)",
                    [str(PY_BIN), "auto", "run", "--step", "export", "--store", str(exp_store)],
                    [str(RS_BIN), "auto", "run", "--step", "export", "--store", str(exp_store)],
                    env=env,
                    runs=3,
                    warmup=1,
                )
            )

            # 9. Phase 2: Wave-parallel embed_pending (8 x 128 = 1,024 rows, 40ms/batch mock HTTP)
            embed_wave_summary = _bench_wave_embed(root, env)
        finally:
            srv.shutdown()
            srv.server_close()

    # Print markdown summary table
    print("\n## Benchmark Summary (Python vs Rust)\n")
    print(
        f"- **Footprint**: Python `{py_total_bytes / (1024 * 1024):.2f} MB` "
        f"(`.venv` + `src/session2memory`) vs Rust `{rs_bin_bytes / (1024 * 1024):.2f} MB` "
        f"stripped release binary -> **{size_ratio:.1f}x smaller** "
        f"(`-{size_red_pct:.1f}%`, target >=2.0x)"
    )
    print()
    print(
        "| Workload | PY Wall (ms) | RS Wall (ms) | Speedup | PY CPU (ms) | RS CPU (ms) "
        "| PY RSS (MB) | RS RSS (MB) | RSS Ratio | RSS Δ% | Goal (≥2x) |"
    )
    print("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|")
    below_target: list[str] = []
    if size_ratio < 2.0:
        below_target.append("Footprint/Size")
    for r in results:
        ok = r.speedup >= 2.0 and r.rss_ratio >= 2.0
        if not ok:
            below_target.append(f"{r.name} (speed={r.speedup:.2f}x, rss={r.rss_ratio:.2f}x)")
        flag = "PASS" if ok else "BELOW"
        print(
            f"| {r.name} | {r.py_ms:.1f} | {r.rs_ms:.1f} | **{r.speedup:.2f}x** "
            f"| {r.py_cpu_ms:.1f} | {r.rs_cpu_ms:.1f} "
            f"| {r.py_rss_mb:.2f} | {r.rs_rss_mb:.2f} | **{r.rss_ratio:.2f}x** "
            f"| -{r.rss_reduction_pct:.1f}% | {flag} |"
        )

    if embed_wave_summary:
        print("\n## Phase 2: Wave-Parallel `embed` (`auto run --step embed`)\n")
        print(embed_wave_summary)

    if below_target:
        print("\nBelow ≥2.0x (≥100%) target:")
        for b in below_target:
            print(f"  - {b}")
        return 1
    print(
        "\nAll workloads meet or exceed the ≥2.0x (≥100%) improvement target "
        "across Size, Speed, and RAM."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
