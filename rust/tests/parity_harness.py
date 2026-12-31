#!/usr/bin/env python3
"""Differential parity harness comparing Python vs Rust `session2memory`.

Runs completely inside an isolated temporary directory & HOME so local state
never pollutes either binary. Exits non-zero if any parity check fails.
"""

from __future__ import annotations

import array
import difflib
import http.client
import json
import math
import os
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
PY_BIN = REPO_ROOT / ".venv" / "bin" / "session2memory"
RS_BIN = REPO_ROOT / "rust" / "target" / "release" / "session2memory"
FIXTURES_DIR = REPO_ROOT / "tests" / "fixtures"
GOLDEN_DAILY = REPO_ROOT / "tests" / "golden" / "daily_2026-05-22_single_entry.md"
GOLDEN_WORKLOG = REPO_ROOT / "tests" / "golden" / "worklog_2026-06-01_2026-06-07.md"
ZSTD_BIN = shutil.which("zstd") or "/opt/homebrew/bin/zstd"

DATE = "2026-05-22"
EMBED_MODEL = "intfloat/multilingual-e5-large"
EMBED_DIM = 1024


@dataclass
class CheckResult:
    name: str
    passed: bool
    detail: str = ""
    owner: str = ""


RESULTS: list[CheckResult] = []


def record(name: str, passed: bool, detail: str = "", owner: str = "") -> None:
    RESULTS.append(CheckResult(name=name, passed=passed, detail=detail, owner=owner))
    tag = "PASS" if passed else "FAIL"
    suffix = f" [{owner}]" if (not passed and owner) else ""
    line = f"[{tag}] {name}{suffix}"
    if detail and (not passed or os.environ.get("PARITY_VERBOSE") == "1"):
        line += f"\n       {detail.replace(chr(10), chr(10) + '       ')}"
    print(line, flush=True)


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


def run_cli(
    binary: Path,
    args: list[str],
    *,
    env: dict[str, str],
    cwd: Path | None = None,
    stdin_text: str | None = None,
    timeout: float = 30.0,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(binary), *args],
        env=env,
        cwd=str(cwd) if cwd else None,
        input=stdin_text,
        text=True,
        capture_output=True,
        timeout=timeout,
        check=False,
    )


def diff_snippet(a: str, b: str, label_a: str = "python", label_b: str = "rust") -> str:
    lines = list(
        difflib.unified_diff(
            a.splitlines(),
            b.splitlines(),
            fromfile=label_a,
            tofile=label_b,
            lineterm="",
        )
    )
    return "\n".join(lines[:40])


def table_schema_map(db_path: Path) -> dict[str, list[tuple[str, str, int, Any, int]]]:
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        tables = [
            row[0]
            for row in conn.execute(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' "
                "ORDER BY name"
            )
        ]
        out: dict[str, list[tuple[str, str, int, Any, int]]] = {}
        for t in tables:
            cols = conn.execute(f"PRAGMA table_info({t})").fetchall()
            out[t] = [(c[1], c[2], c[3], c[4], c[5]) for c in cols]
        return out
    finally:
        conn.close()


def table_row_counts(db_path: Path) -> dict[str, int]:
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        tables = [
            row[0]
            for row in conn.execute(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' "
                "ORDER BY name"
            )
        ]
        return {t: int(conn.execute(f"SELECT count(*) FROM {t}").fetchone()[0]) for t in tables}
    finally:
        conn.close()


def seed_fixtures_into_sources(root: Path, home: Path) -> tuple[dict[str, Path], list[str]]:
    """Copy repo fixtures into isolated source dirs with deterministic paths."""
    src_root = root / "sources"
    paths: dict[str, Path] = {}
    raw_paths: list[str] = []

    for tool in ("codex", "claude", "hermes", "openclaw", "qwen"):
        dst = src_root / tool
        shutil.copytree(FIXTURES_DIR / tool, dst)
        paths[tool] = dst
        for f in dst.rglob("*"):
            if f.is_file():
                raw_paths.append(f.as_posix())

    # Set mtime of hermes/openclaw/qwen fixture logs to 2026-05-22T12:00:00Z
    target_ts = datetime(2026, 5, 22, 12, 0, 0, tzinfo=UTC).timestamp()
    for tool in ("hermes", "openclaw", "qwen"):
        for f in paths[tool].rglob("*"):
            if f.is_file():
                os.utime(f, (target_ts, target_ts))

    # Also copy into standard home locations for `discover`
    codex_home = home / ".codex" / "sessions"
    shutil.copytree(FIXTURES_DIR / "codex", codex_home)
    claude_home = home / ".claude" / "projects"
    shutil.copytree(FIXTURES_DIR / "claude", claude_home)
    qwen_home = home / ".qwen"
    shutil.copytree(FIXTURES_DIR / "qwen", qwen_home)
    hermes_home = home / ".hermes" / "logs"
    shutil.copytree(FIXTURES_DIR / "hermes", hermes_home)
    openclaw_home = home / ".openclaw" / "logs"
    shutil.copytree(FIXTURES_DIR / "openclaw", openclaw_home)

    return paths, raw_paths


def check_discover(home: Path, env: dict[str, str]) -> None:
    py_res = run_cli(PY_BIN, ["discover"], env=env)
    rs_res = run_cli(RS_BIN, ["discover"], env=env)
    if py_res.returncode != rs_res.returncode or py_res.returncode != 0:
        record(
            "discover",
            False,
            f"exit py={py_res.returncode} rs={rs_res.returncode}\n"
            f"py_err={py_res.stderr[:300]}\nrs_err={rs_res.stderr[:300]}",
            owner="@cli-builder",
        )
        return
    # Check both mention key tools discovered in temp HOME
    expected_tools = ["codex", "claude", "qwen", "hermes", "openclaw"]
    py_low = py_res.stdout.lower()
    rs_low = rs_res.stdout.lower()
    missing_py = [t for t in expected_tools if t not in py_low]
    missing_rs = [t for t in expected_tools if t not in rs_low]
    exact = py_res.stdout.strip() == rs_res.stdout.strip()
    if missing_rs or missing_py:
        record(
            "discover",
            False,
            f"missing_py={missing_py} missing_rs={missing_rs}\n"
            f"py={py_res.stdout[:500]}\nrs={rs_res.stdout[:500]}",
            owner="@cli-builder",
        )
        return
    record(
        "discover",
        exact,
        "" if exact else diff_snippet(py_res.stdout, rs_res.stdout),
        owner="@cli-builder",
    )


def check_import_multitool(
    root: Path, env: dict[str, str], source_dirs: dict[str, Path], raw_paths: list[str]
) -> tuple[Path, Path]:
    py_out = root / "out_py"
    rs_out = root / "out_rs"
    tools = ["codex", "claude", "hermes", "openclaw", "qwen"]
    common_args = [
        "import",
        "--date",
        DATE,
        "--no-agentic-os",
    ]
    for t in tools:
        common_args += ["--tool", t, "--source-root", f"{t}={source_dirs[t]}"]

    py_res = run_cli(PY_BIN, [*common_args, "--output", str(py_out)], env=env)
    rs_res = run_cli(RS_BIN, [*common_args, "--output", str(rs_out)], env=env)

    if py_res.returncode != 0 or rs_res.returncode != 0:
        record(
            "import (multi-tool)",
            False,
            f"exit py={py_res.returncode} rs={rs_res.returncode}\n"
            f"py={py_res.stdout}\n{py_res.stderr}\nrs={rs_res.stdout}\n{rs_res.stderr}",
            owner="@state-engine/@adapters",
        )
        return py_out, rs_out

    # Daily markdown
    py_daily_path = py_out / "daily" / f"{DATE}.md"
    rs_daily_path = rs_out / "daily" / f"{DATE}.md"
    py_daily = py_daily_path.read_text(encoding="utf-8") if py_daily_path.exists() else ""
    rs_daily = rs_daily_path.read_text(encoding="utf-8") if rs_daily_path.exists() else ""
    record(
        "import: daily/*.md byte-exact",
        py_daily == rs_daily and bool(py_daily),
        diff_snippet(py_daily, rs_daily) if py_daily != rs_daily else "",
        owner="@state-engine",
    )

    # Raw path leak check
    py_review_path = py_out / "review" / f"{DATE}.jsonl"
    rs_review_path = rs_out / "review" / f"{DATE}.jsonl"
    rs_review_txt = rs_review_path.read_text(encoding="utf-8") if rs_review_path.exists() else ""
    leaks = [p for p in raw_paths if p in rs_daily or p in rs_review_txt]
    record(
        "import: no raw path leak (daily & review)",
        not leaks,
        f"leaked paths: {leaks}" if leaks else "",
        owner="@state-engine",
    )

    # Evidence index comparison
    py_ev_path = py_out / "evidence" / "index.jsonl"
    rs_ev_path = rs_out / "evidence" / "index.jsonl"
    py_ev = (
        [
            json.loads(line)
            for line in py_ev_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        if py_ev_path.exists()
        else []
    )
    rs_ev = (
        [
            json.loads(line)
            for line in rs_ev_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        if rs_ev_path.exists()
        else []
    )
    py_ev_sorted = sorted(py_ev, key=lambda r: (r.get("evidence_id", ""), r.get("tool", "")))
    rs_ev_sorted = sorted(rs_ev, key=lambda r: (r.get("evidence_id", ""), r.get("tool", "")))
    ev_match = py_ev_sorted == rs_ev_sorted
    ev_detail = ""
    if not ev_match:
        ev_detail = diff_snippet(
            json.dumps(py_ev_sorted, ensure_ascii=False, indent=2, sort_keys=True),
            json.dumps(rs_ev_sorted, ensure_ascii=False, indent=2, sort_keys=True),
        )
    record("import: evidence/index.jsonl", ev_match, ev_detail, owner="@state-engine/@adapters")

    # Review JSONL comparison
    py_rev = (
        [
            json.loads(line)
            for line in py_review_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        if py_review_path.exists()
        else []
    )
    rs_rev = [json.loads(line) for line in rs_review_txt.splitlines() if line.strip()]
    py_rev_sorted = sorted(py_rev, key=lambda r: r.get("id", ""))
    rs_rev_sorted = sorted(rs_rev, key=lambda r: r.get("id", ""))
    rev_match = py_rev_sorted == rs_rev_sorted
    rev_detail = ""
    if not rev_match:
        rev_detail = diff_snippet(
            json.dumps(py_rev_sorted, ensure_ascii=False, indent=2, sort_keys=True),
            json.dumps(rs_rev_sorted, ensure_ascii=False, indent=2, sort_keys=True),
        )
    record("import: review/*.jsonl", rev_match, rev_detail, owner="@state-engine")

    # DB schema & row counts
    py_db = py_out / "session2memory.db"
    rs_db = rs_out / "session2memory.db"
    py_schema = table_schema_map(py_db)
    rs_schema = table_schema_map(rs_db)
    schema_ok = py_schema == rs_schema
    record(
        "import: session2memory.db schema parity",
        schema_ok,
        ""
        if schema_ok
        else diff_snippet(
            json.dumps(py_schema, indent=2, sort_keys=True),
            json.dumps(rs_schema, indent=2, sort_keys=True),
        ),
        owner="@state-engine",
    )

    py_counts = table_row_counts(py_db)
    rs_counts = table_row_counts(rs_db)
    counts_ok = py_counts == rs_counts
    record(
        "import: session2memory.db row counts",
        counts_ok,
        "" if counts_ok else f"py={py_counts}\nrs={rs_counts}",
        owner="@state-engine/@adapters",
    )

    # Compare candidates table rows (ignoring nothing except ordering)
    def fetch_candidates(db: Path) -> list[dict[str, Any]]:
        conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        conn.row_factory = sqlite3.Row
        try:
            return [
                dict(r)
                for r in conn.execute("SELECT * FROM candidates ORDER BY candidate_id").fetchall()
            ]
        finally:
            conn.close()

    py_cands = fetch_candidates(py_db)
    rs_cands = fetch_candidates(rs_db)
    cands_ok = py_cands == rs_cands
    record(
        "import: candidates table exact rows",
        cands_ok,
        ""
        if cands_ok
        else diff_snippet(
            json.dumps(py_cands, ensure_ascii=False, indent=2, sort_keys=True),
            json.dumps(rs_cands, ensure_ascii=False, indent=2, sort_keys=True),
        ),
        owner="@state-engine/@adapters",
    )
    return py_out, rs_out


def check_golden_outputs(root: Path, env: dict[str, str]) -> None:
    # 1. Golden daily: single entry matching tests/golden/daily_2026-05-22_single_entry.md
    # Note: golden uses fixed workspace_id=repo-123 and evidence_id=e000001; compare
    # Python vs Rust on a synthetic single-entry Codex import and check golden layout.
    codex_dir = root / "golden_codex" / "2026" / "05" / "22"
    codex_dir.mkdir(parents=True)
    (codex_dir / "session.jsonl").write_text(
        "\n".join(
            [
                json.dumps(
                    {
                        "type": "session_meta",
                        "payload": {
                            "id": "s1",
                            "timestamp": "2026-05-22T01:00:00Z",
                            "cwd": str(root / "repo"),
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
                                {"type": "input_text", "text": "Decision: P0 不用 LLM 摘要。"}
                            ],
                        },
                    }
                ),
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    py_g = root / "golden_py"
    rs_g = root / "golden_rs"
    for b, o in ((PY_BIN, py_g), (RS_BIN, rs_g)):
        res = run_cli(
            b,
            [
                "import",
                "--date",
                "2026-05-22",
                "--tool",
                "codex",
                "--source-root",
                f"codex={root / 'golden_codex'}",
                "--no-agentic-os",
                "--output",
                str(o),
            ],
            env=env,
        )
        if res.returncode != 0:
            record(
                "golden: daily single entry",
                False,
                f"{b.name}: {res.stderr}",
                owner="@state-engine",
            )
            return
    py_md = (py_g / "daily" / "2026-05-22.md").read_text(encoding="utf-8")
    rs_md = (rs_g / "daily" / "2026-05-22.md").read_text(encoding="utf-8")
    # Also normalize workspace_id & evidence_id to compare layout against checked-in golden
    golden_txt = GOLDEN_DAILY.read_text(encoding="utf-8")
    def norm(s: str) -> str:
        return re.sub(
            r"evidence_id=e_[0-9a-f]+",
            "evidence_id=e000001",
            re.sub(
                r"workspace_id=[^ }]+",
                "workspace_id=repo-123",
                re.sub(r"### [^\n]+", "### repo-123", s),
            ),
        )
    ok = (py_md == rs_md) and (norm(rs_md).strip() == golden_txt.strip())
    detail = ""
    if py_md != rs_md:
        detail += "py vs rs:\n" + diff_snippet(py_md, rs_md)
    if norm(rs_md).strip() != golden_txt.strip():
        detail += "\ngolden vs norm(rs):\n" + diff_snippet(
            golden_txt, norm(rs_md), "golden", "norm(rs)"
        )
    record("golden: daily single entry", ok, detail, owner="@state-engine")

    # 2. Golden worklog: seed 3 candidates matching golden worklog fixture.
    wl_py = root / "wl_py"
    wl_rs = root / "wl_rs"
    wl_py.mkdir()
    wl_rs.mkdir()
    schema_sql = (REPO_ROOT / "src" / "session2memory" / "state" / "schema.sql").read_text(
        encoding="utf-8"
    )
    rows = [
        (
            "c1",
            "2026-06-01",
            "repo-123",
            "completed",
            "Shipped auth fix.",
            "shipped auth fix.",
            "marker",
            None,
            None,
            1,
            "e_ab2004ba3553",
            "r1",
            "pending",
            "",
            "codex",
            "s-a",
            "/tmp/a.jsonl",
            2,
            2,
            "sha256:aaa",
            "/repo",
            None,
        ),
        (
            "c2",
            "2026-06-02",
            "repo-123",
            "decision",
            "Use SQLite for state.",
            "use sqlite for state.",
            "marker",
            None,
            None,
            1,
            "e_17ee560c1aa6",
            "r2",
            "pending",
            "",
            "codex",
            "s-b",
            "/tmp/b.jsonl",
            2,
            2,
            "sha256:bbb",
            "/repo",
            None,
        ),
        (
            "c3",
            "2026-06-07",
            "repo-123",
            "verification",
            "pytest green.",
            "pytest green.",
            "marker",
            None,
            None,
            1,
            "e_d8f7451b7b12",
            "r3",
            "pending",
            "",
            "codex",
            "s-c",
            "/tmp/c.jsonl",
            2,
            2,
            "sha256:ccc",
            "/repo",
            None,
        ),
    ]
    for d in (wl_py, wl_rs):
        conn = sqlite3.connect(d / "session2memory.db")
        conn.executescript(schema_sql)
        conn.executemany(
            "INSERT INTO candidates VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            rows,
        )
        conn.commit()
        conn.close()

    py_r = run_cli(
        PY_BIN,
        ["worklog", "--from", "2026-06-01", "--to", "2026-06-07", "--output", str(wl_py)],
        env=env,
    )
    rs_r = run_cli(
        RS_BIN,
        ["worklog", "--from", "2026-06-01", "--to", "2026-06-07", "--output", str(wl_rs)],
        env=env,
    )
    if py_r.returncode != 0 or rs_r.returncode != 0:
        record(
            "golden: worklog exact match",
            False,
            f"exit py={py_r.returncode} rs={rs_r.returncode}\n{py_r.stderr}\n{rs_r.stderr}",
            owner="@state-engine",
        )
        return
    golden_wl = GOLDEN_WORKLOG.read_text(encoding="utf-8")
    py_wl_file = next((wl_py / "worklogs").glob("*.md"), None)
    rs_wl_file = next((wl_rs / "worklogs").glob("*.md"), None)
    py_wl = py_wl_file.read_text(encoding="utf-8") if py_wl_file else ""
    rs_wl = rs_wl_file.read_text(encoding="utf-8") if rs_wl_file else ""
    ok = (py_wl == golden_wl) and (rs_wl == golden_wl)
    detail = ""
    if rs_wl != golden_wl:
        detail = diff_snippet(golden_wl, rs_wl, "golden", "rust")
    elif py_wl != golden_wl:
        detail = diff_snippet(golden_wl, py_wl, "golden", "python")
    record("golden: worklog exact match", ok, detail, owner="@state-engine")


def check_review_memory_sync(root: Path, env: dict[str, str]) -> None:
    """Run review lifecycle, conflict block exit 2, memory ops, distill/validate/solidify, sync."""

    # Seed a Codex session containing two conflicting decisions and one non-conflicting preference
    def seed_review_env(tag: str) -> tuple[Path, Path, Path]:
        base = root / f"rev_{tag}"
        codex_dir = base / "codex" / "2026" / "05" / "22"
        codex_dir.mkdir(parents=True)
        ws = base / "ws"
        ws.mkdir(parents=True)
        (ws / ".git").mkdir()
        (codex_dir / "s1.jsonl").write_text(
            "\n".join(
                [
                    json.dumps(
                        {
                            "type": "session_meta",
                            "payload": {
                                "id": "rev-s1",
                                "timestamp": "2026-05-22T01:00:00Z",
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
                                        "text": "Decision: use SQLite for local state.",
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
                                        "text": "Preference: keep CLI flags concise.",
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
                                        "text": "Constraint: never leak raw transcript paths.",
                                    }
                                ],
                            },
                        }
                    ),
                ]
            )
            + "\n",
            encoding="utf-8",
        )
        # Second session with same normalized text (different casing/ws) -> promote conflict!
        (codex_dir / "s1b.jsonl").write_text(
            "\n".join(
                [
                    json.dumps(
                        {
                            "type": "session_meta",
                            "payload": {
                                "id": "rev-s1b",
                                "timestamp": "2026-05-22T02:00:00Z",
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
                                        "text": "Decision:  use  SQLite  for  local  state.",
                                    }
                                ],
                            },
                        }
                    ),
                ]
            )
            + "\n",
            encoding="utf-8",
        )
        out = base / "out"
        return base / "codex", ws, out

    def run_flow(binary: Path, tag: str) -> dict[str, Any]:
        codex_src, ws, out = seed_review_env(tag)
        res_imp = run_cli(
            binary,
            [
                "import",
                "--date",
                DATE,
                "--tool",
                "codex",
                "--source-root",
                f"codex={codex_src}",
                "--no-agentic-os",
                "--output",
                str(out),
            ],
            env=env,
        )
        assert res_imp.returncode == 0, f"import failed: {res_imp.stderr}"

        rev_list = run_cli(
            binary, ["review", "list", "--date", DATE, "--output", str(out)], env=env
        )
        rev_rows = [
            json.loads(line)
            for line in (out / "review" / f"{DATE}.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        first_id = rev_rows[0]["id"]
        inspect_res = run_cli(
            binary, ["review", "inspect", first_id, "--date", DATE, "--output", str(out)], env=env
        )

        # Approve/reject using matched rows (handle text stripping/matching cleanly)
        def find_ids(substr: str) -> list[str]:
            found = [r["id"] for r in rev_rows if substr.lower() in r["text"].lower()]
            if not found:
                raise KeyError(f"{substr!r} not in {[r['text'] for r in rev_rows]}")
            return found

        dup_ids = find_ids("use SQLite for local state")
        id_con = find_ids("never leak raw transcript paths")[0]
        id_extra = next(
            (r["id"] for r in rev_rows if r["id"] not in dup_ids and r["id"] != id_con), id_con
        )

        app_bulk_args = [
            "review",
            "approve-bulk",
            "--date",
            DATE,
            "--output",
            str(out),
            "--durable",
        ]
        for did in dup_ids:
            app_bulk_args += ["--id", did]
        app_bulk = run_cli(binary, app_bulk_args, env=env)
        rej_res = run_cli(
            binary,
            [
                "review",
                "reject",
                id_con,
                "--date",
                DATE,
                "--output",
                str(out),
                "--note",
                "test reject",
            ],
            env=env,
        )
        app_res = (
            run_cli(
                binary,
                ["review", "approve", id_extra, "--date", DATE, "--output", str(out), "--durable"],
                env=env,
            )
            if id_extra != id_con
            else rej_res
        )
        conflicts_res = run_cli(
            binary, ["review", "conflicts", "--date", DATE, "--output", str(out)], env=env
        )

        # Promote WITHOUT --resolve must block with exit 2 if conflict exists
        prom_blocked = run_cli(
            binary, ["review", "promote", "--date", DATE, "--output", str(out)], env=env
        )
        prom_ok = run_cli(
            binary,
            ["review", "promote", "--date", DATE, "--output", str(out), "--resolve", "keep-new"],
            env=env,
        )

        # Check reject-bulk on fresh extra row? We can test reject-bulk --dry-run
        rej_bulk = run_cli(
            binary,
            [
                "review",
                "reject-bulk",
                "--date",
                DATE,
                "--output",
                str(out),
                "--status",
                "rejected",
                "--dry-run",
            ],
            env=env,
        )

        # Memory revoke & supersede
        conn = sqlite3.connect(out / "session2memory.db")
        mem_ids = [
            r[0]
            for r in conn.execute(
                "SELECT memory_entry_id FROM memory_entries ORDER BY memory_entry_id"
            ).fetchall()
        ]
        conn.close()
        revoke_rc = -1
        supersede_rc = -1
        if len(mem_ids) >= 2:
            revoke_rc = run_cli(
                binary, ["memory", "revoke", mem_ids[0], "--output", str(out)], env=env
            ).returncode
            supersede_rc = run_cli(
                binary,
                [
                    "memory",
                    "supersede",
                    "--old",
                    mem_ids[1],
                    "--new",
                    mem_ids[0],
                    "--output",
                    str(out),
                ],
                env=env,
            ).returncode
        elif len(mem_ids) == 1:
            revoke_rc = run_cli(
                binary, ["memory", "revoke", mem_ids[0], "--output", str(out)], env=env
            ).returncode

        # Re-promote or check sync with active memory (add a clean active entry via fresh session)
        codex_dir2 = out.parent / "codex2" / "2026" / "05" / "23"
        codex_dir2.mkdir(parents=True)
        (codex_dir2 / "s2.jsonl").write_text(
            "\n".join(
                [
                    json.dumps(
                        {
                            "type": "session_meta",
                            "payload": {
                                "id": "rev-s2",
                                "timestamp": "2026-05-23T01:00:00Z",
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
                                        "text": "Constraint: always run ruff check before handoff.",
                                    }
                                ],
                            },
                        }
                    ),
                ]
            )
            + "\n",
            encoding="utf-8",
        )
        run_cli(
            binary,
            [
                "import",
                "--date",
                "2026-05-23",
                "--tool",
                "codex",
                "--source-root",
                f"codex={out.parent / 'codex2'}",
                "--no-agentic-os",
                "--output",
                str(out),
            ],
            env=env,
        )
        rev2 = [
            json.loads(line)
            for line in (out / "review" / "2026-05-23.jsonl")
            .read_text(encoding="utf-8")
            .splitlines()
            if line.strip()
        ]
        r2_id = rev2[0]["id"]
        run_cli(
            binary,
            ["review", "approve", r2_id, "--date", "2026-05-23", "--output", str(out), "--durable"],
            env=env,
        )

        # distill / validate / solidify
        distill_res = run_cli(
            binary, ["distill", "--date", "2026-05-23", "--output", str(out)], env=env
        )
        distill_dir = out / "distill" / "2026-05-23"
        validate_res = (
            run_cli(binary, ["validate", "--distill", str(distill_dir)], env=env)
            if distill_dir.exists()
            else None
        )
        solidify_res = (
            run_cli(binary, ["solidify", "--distill", str(distill_dir)], env=env)
            if distill_dir.exists()
            else None
        )

        run_cli(
            binary, ["review", "promote", "--date", "2026-05-23", "--output", str(out)], env=env
        )

        # sync managed blocks
        sync_res = run_cli(binary, ["sync", "--workspace", str(ws), "--output", str(out)], env=env)
        synced = {}
        for rel in ("AGENTS.md", "CLAUDE.md", ".cursor/rules/session2memory-memory.mdc"):
            p = ws / rel
            synced[rel] = p.read_text(encoding="utf-8") if p.exists() else None

        return {
            "rev_list_rc": rev_list.returncode,
            "inspect_rc": inspect_res.returncode,
            "inspect_has_text": "sqlite" in inspect_res.stdout.lower()
            or "use " in inspect_res.stdout.lower(),
            "app_bulk_rc": app_bulk.returncode,
            "rej_rc": rej_res.returncode,
            "app_rc": app_res.returncode,
            "conflicts_rc": conflicts_res.returncode,
            "prom_blocked_rc": prom_blocked.returncode,
            "prom_ok_rc": prom_ok.returncode,
            "rej_bulk_rc": rej_bulk.returncode,
            "mem_count": len(mem_ids),
            "revoke_rc": revoke_rc,
            "supersede_rc": supersede_rc,
            "distill_rc": distill_res.returncode,
            "validate_rc": validate_res.returncode if validate_res else -1,
            "solidify_rc": solidify_res.returncode if solidify_res else -1,
            "sync_rc": sync_res.returncode,
            "synced": synced,
            "distill_err": distill_res.stderr[:200],
            "validate_err": validate_res.stderr[:200] if validate_res else "",
            "solidify_err": solidify_res.stderr[:200] if solidify_res else "",
            "sync_err": sync_res.stderr[:200],
        }

    try:
        py = run_flow(PY_BIN, "py")
        rs = run_flow(RS_BIN, "rs")
    except Exception as exc:
        record(
            "review/memory/distill/sync flow", False, repr(exc), owner="@state-engine/@cli-builder"
        )
        return

    keys_basic = [
        "rev_list_rc",
        "inspect_rc",
        "app_bulk_rc",
        "rej_rc",
        "app_rc",
        "conflicts_rc",
        "prom_blocked_rc",
        "prom_ok_rc",
        "rej_bulk_rc",
    ]
    mismatch = {k: (py[k], rs[k]) for k in keys_basic if py[k] != rs[k]}
    record(
        "review: list/inspect/approve/reject/bulk/conflicts/promote (exit 2)",
        not mismatch and py["prom_blocked_rc"] == 2 and rs["prom_blocked_rc"] == 2,
        f"mismatch={mismatch} "
        f"py_blocked={py['prom_blocked_rc']} rs_blocked={rs['prom_blocked_rc']}",
        owner="@state-engine/@cli-builder",
    )

    mem_ok = (
        (py["mem_count"] == rs["mem_count"])
        and (py["revoke_rc"] == rs["revoke_rc"] == 0)
        and (py["supersede_rc"] == rs["supersede_rc"])
    )
    record(
        "memory: revoke & supersede",
        mem_ok,
        f"py=(n={py['mem_count']},rev={py['revoke_rc']},sup={py['supersede_rc']}) "
        f"rs=(n={rs['mem_count']},rev={rs['revoke_rc']},sup={rs['supersede_rc']})",
        owner="@state-engine/@cli-builder",
    )

    dvs_ok = (py["distill_rc"], py["validate_rc"], py["solidify_rc"]) == (
        rs["distill_rc"],
        rs["validate_rc"],
        rs["solidify_rc"],
    )
    record(
        "distill / validate / solidify",
        dvs_ok,
        f"py=({py['distill_rc']},{py['validate_rc']},{py['solidify_rc']}) err={py['distill_err']} "
        f"rs=({rs['distill_rc']},{rs['validate_rc']},{rs['solidify_rc']}) err={rs['distill_err']}",
        owner="@state-engine/@cli-builder",
    )

    # Normalize timestamps/ids slightly if workspace hash differs (different tmp path)
    def norm_sync(txt: str | None) -> str | None:
        if txt is None:
            return None
        return re.sub(
            r"m_[0-9a-f]+",
            "m_ID",
            re.sub(r"e_[0-9a-f]+", "e_ID", re.sub(r"ws_[0-9a-f]+", "ws_ID", txt)),
        )

    sync_diffs = {}
    for k in py["synced"]:
        if norm_sync(py["synced"][k]) != norm_sync(rs["synced"][k]):
            sync_diffs[k] = diff_snippet(
                norm_sync(py["synced"][k]) or "", norm_sync(rs["synced"][k]) or ""
            )
    record(
        "sync: managed blocks (AGENTS/CLAUDE/Cursor)",
        py["sync_rc"] == rs["sync_rc"] == 0 and not sync_diffs,
        f"rc py={py['sync_rc']} rs={rs['sync_rc']} diffs={sync_diffs} rs_err={rs['sync_err']}",
        owner="@state-engine",
    )


def check_handoff_and_hooks(root: Path, home: Path, env: dict[str, str]) -> None:
    ws = root / "handoff_ws"
    ws.mkdir()
    (ws / ".git").mkdir()
    codex_dir = home / ".codex" / "sessions" / "2026" / "11" / "15"
    codex_dir.mkdir(parents=True, exist_ok=True)
    session_file = codex_dir / "rollout-2026-11-15-handoff.jsonl"
    session_file.write_text(
        "\n".join(
            [
                json.dumps(
                    {
                        "type": "session_meta",
                        "payload": {
                            "id": "ho-1",
                            "timestamp": "2026-11-15T10:00:00Z",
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
                                        "Implement parity harness for Rust rewrite "
                                        "and verify HKS compat."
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
                                        "Added parity_harness.py and ran all "
                                        "differential checks."
                                    ),
                                }
                            ],
                        },
                    }
                ),
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    os.utime(session_file, None)

    py_ho = run_cli(PY_BIN, ["handoff", "--workspace", str(ws)], env=env)
    rs_ho = run_cli(RS_BIN, ["handoff", "--workspace", str(ws)], env=env)
    ho_ok = (
        py_ho.returncode == rs_ho.returncode == 0 and py_ho.stdout.strip() == rs_ho.stdout.strip()
    )
    record(
        "handoff",
        ho_ok,
        ""
        if ho_ok
        else f"rc py={py_ho.returncode} rs={rs_ho.returncode}\n"
        + diff_snippet(py_ho.stdout, rs_ho.stdout),
        owner="@state-engine/@cli-builder",
    )

    # Extract ref from packet for handoff-show (format: [tool:session#line:N])
    m = re.search(r"\[([a-z0-9_-]+:[^\s\]#]+#[^\s\]]+)\]", py_ho.stdout)
    if m:
        ref = m.group(1)
        py_hs = run_cli(PY_BIN, ["handoff-show", ref, "--workspace", str(ws)], env=env)
        rs_hs = run_cli(RS_BIN, ["handoff-show", ref, "--workspace", str(ws)], env=env)
        hs_ok = (
            py_hs.returncode == rs_hs.returncode == 0
            and py_hs.stdout.strip() == rs_hs.stdout.strip()
        )
        record(
            "handoff-show",
            hs_ok,
            ""
            if hs_ok
            else f"rc py={py_hs.returncode} rs={rs_hs.returncode}\n"
            + diff_snippet(py_hs.stdout, rs_hs.stdout),
            owner="@state-engine/@cli-builder",
        )
    else:
        record(
            "handoff-show",
            False,
            f"no handoff-show ref in py output:\n{py_ho.stdout[:400]}",
            owner="@state-engine",
        )

    # session-start-hook & alias session-start
    payload = json.dumps(
        {"session_id": "ss-test-1", "cwd": str(ws), "hook_event_name": "SessionStart"}
    )
    py_ss = run_cli(
        PY_BIN,
        ["session-start-hook", "--agent", "claude", "--seen-dir", str(root / "seen_py")],
        env=env,
        stdin_text=payload,
    )
    rs_ss = run_cli(
        RS_BIN,
        ["session-start-hook", "--agent", "claude", "--seen-dir", str(root / "seen_rs")],
        env=env,
        stdin_text=payload,
    )
    ss_ok = py_ss.returncode == rs_ss.returncode == 0
    detail = ""
    if ss_ok:
        try:
            pj = json.loads(py_ss.stdout) if py_ss.stdout.strip() else {}
            rj = json.loads(rs_ss.stdout) if rs_ss.stdout.strip() else {}
            if pj != rj:
                ss_ok = False
                detail = diff_snippet(
                    json.dumps(pj, ensure_ascii=False, indent=2),
                    json.dumps(rj, ensure_ascii=False, indent=2),
                )
        except json.JSONDecodeError:
            if py_ss.stdout.strip() != rs_ss.stdout.strip():
                ss_ok = False
                detail = diff_snippet(py_ss.stdout, rs_ss.stdout)
    else:
        detail = (
            f"rc py={py_ss.returncode} rs={rs_ss.returncode}\npy={py_ss.stderr}\nrs={rs_ss.stderr}"
        )
    record("session-start-hook", ss_ok, detail, owner="@state-engine/@cli-builder")

    # Check alias `session-start` strict parity (Python lacks alias, exits 2)
    py_alias = run_cli(PY_BIN, ["session-start", "--help"], env=env)
    rs_alias = run_cli(RS_BIN, ["session-start", "--help"], env=env)
    record(
        "session-start alias parity (strict: exit 2)",
        py_alias.returncode == rs_alias.returncode and py_alias.returncode != 0,
        f"py_rc={py_alias.returncode} rs_rc={rs_alias.returncode}",
        owner="@cli-builder",
    )

    # hook-install (dry-run)
    settings_path = root / "claude_settings.json"
    py_hi = run_cli(
        PY_BIN, ["hook-install", "--agent", "claude", "--settings", str(settings_path)], env=env
    )
    rs_hi = run_cli(
        RS_BIN, ["hook-install", "--agent", "claude", "--settings", str(settings_path)], env=env
    )
    hi_ok = py_hi.returncode == rs_hi.returncode == 0 and not settings_path.exists()
    record(
        "hook-install (dry-run)",
        hi_ok,
        f"rc py={py_hi.returncode} rs={rs_hi.returncode} "
        f"created={settings_path.exists()}\n"
        f"py={py_hi.stdout[:200]}\nrs={rs_hi.stdout[:200]}",
        owner="@state-engine/@cli-builder",
    )

    # setup (dry-run)
    py_su = run_cli(PY_BIN, ["setup"], env=env)
    rs_su = run_cli(RS_BIN, ["setup"], env=env)
    su_ok = py_su.returncode == rs_su.returncode == 0
    record(
        "setup (dry-run)",
        su_ok,
        f"rc py={py_su.returncode} rs={rs_su.returncode}\n"
        f"py={py_su.stderr[:200]}\nrs={rs_su.stderr[:200]}",
        owner="@state-engine/@cli-builder",
    )


def make_unit_vec(seed: int, dim: int = EMBED_DIM) -> list[float]:
    v = [
        math.sin((seed + 1) * (i + 1) * 0.013) + math.cos((seed + 3) * (i + 1) * 0.007)
        for i in range(dim)
    ]
    norm = math.sqrt(sum(x * x for x in v)) or 1.0
    return [x / norm for x in v]


def vec_to_blob(vec: list[float]) -> bytes:
    arr = array.array("f", vec)
    if sys.byteorder != "little":
        arr.byteswap()
    return arr.tobytes()


def seed_auto_store_db(store_dir: Path, *, with_vectors: bool = True) -> dict[str, Any]:
    """Create an auto store DB using Python's exact schema for search & console tests."""
    store_dir.mkdir(parents=True, exist_ok=True)
    db_path = store_dir / "session2memory.db"
    # Use Python store schema directly via inline import so schema is guaranteed canonical
    code = f"""
import sys
from pathlib import Path
from session2memory.auto.store import AutoStore
from session2memory.state.store import StateStore
s = StateStore.open(Path({str(db_path)!r}))
s.close()
a = AutoStore.open(Path({str(db_path)!r}))
a.close()
"""
    res = subprocess.run(
        [str(REPO_ROOT / ".venv" / "bin" / "python"), "-c", code],
        check=True,
        capture_output=True,
        text=True,
    )
    assert res.returncode == 0

    conn = sqlite3.connect(db_path)
    now = "2026-11-15T08:00:00+00:00"
    conn.execute("INSERT OR REPLACE INTO auto_meta VALUES ('embed_model', ?)", (EMBED_MODEL,))
    conn.execute(
        "INSERT OR REPLACE INTO auto_topics "
        "(topic_id, scope, name, name_norm, description, created_at, updated_at) "
        "VALUES (?,?,?,?,?,?,?)",
        ("t_rust", "coding", "Rust rewrite", "rust rewrite", "Rust port notes", now, now),
    )
    conn.execute(
        "INSERT OR REPLACE INTO auto_topics "
        "(topic_id, scope, name, name_norm, description, created_at, updated_at) "
        "VALUES (?,?,?,?,?,?,?)",
        ("t_other", "coding", "Other topic", "other topic", "Misc notes", now, now),
    )
    conn.execute(
        "INSERT OR REPLACE INTO auto_topics "
        "(topic_id, scope, name, name_norm, description, created_at, updated_at) "
        "VALUES (?,?,?,?,?,?,?)",
        ("t_oc_agent", "openclaw", "helper", "helper", "Ops team", now, now),
    )

    # 3 sessions (2 coding, 1 openclaw)
    sessions = [
        (
            "codex:s-1",
            "codex",
            "s-1",
            None,
            "coding",
            "/repo/alpha",
            "Rust rewrite plan",
            "Ported session2memory to Rust workspace with native zstd.",
            "llm",
            "digest text 1",
            1,
            1,
            "2026-11-15T07:00:00+00:00",
            now,
        ),
        (
            "codex:s-2",
            "codex",
            "s-2",
            None,
            "coding",
            "/repo/alpha",
            "中文檢索筆記",
            "調整向量搜尋的 CJK bigram 與 per-kind interleaving。",
            "llm",
            "digest text 2",
            2,
            1,
            "2026-11-15T06:00:00+00:00",
            now,
        ),
        (
            "openclaw-native:oc-1",
            "openclaw-native",
            "oc-1",
            "helper",
            "openclaw",
            "/repo/oc",
            "OpenClaw ops",
            "OpenClaw agent private operational summary.",
            "llm",
            "digest text 3",
            1,
            1,
            "2026-11-14T12:00:00+00:00",
            now,
        ),
    ]
    conn.executemany(
        "INSERT OR REPLACE INTO auto_sessions VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        sessions,
    )

    # 3 memories
    mems = [
        (
            "m_rust_1",
            "/repo/alpha",
            "coding",
            "decision",
            "Use native zstd crate in Rust instead of spawning subprocess.",
            "use native zstd crate in rust instead of spawning subprocess.",
            "active",
            now,
            now,
            now,
            None,
            json.dumps(["codex:s-1"]),
            "t_rust",
        ),
        (
            "m_cjk_1",
            "/repo/alpha",
            "coding",
            "constraint",
            "向量搜尋必須分開排序 memory 與 session summary。",
            "向量搜尋必須分開排序 memory 與 session summary。",
            "active",
            now,
            now,
            now,
            None,
            json.dumps(["codex:s-2"]),
            "t_rust",
        ),
        (
            "m_oc_1",
            "/repo/oc",
            "openclaw",
            "fact",
            "OpenClaw helper monitors nightly cron.",
            "openclaw helper monitors nightly cron.",
            "active",
            now,
            now,
            now,
            None,
            json.dumps(["openclaw-native:oc-1"]),
            "t_oc_agent",
        ),
    ]
    # Check if topic_id column exists
    cols = [c[1] for c in conn.execute("PRAGMA table_info(auto_memories)").fetchall()]
    if "topic_id" in cols:
        conn.executemany(
            (
                "INSERT OR REPLACE INTO auto_memories "
                "(memory_id, project, scope, kind, text, text_norm, status, "
                "created_at, updated_at, last_confirmed_at, supersedes_id, "
                "evidence_json, topic_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)"
            ),
            mems,
        )
    else:
        conn.executemany(
            (
                "INSERT OR REPLACE INTO auto_memories "
                "(memory_id, project, scope, kind, text, text_norm, status, "
                "created_at, updated_at, last_confirmed_at, supersedes_id, "
                "evidence_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)"
            ),
            [m[:-1] for m in mems],
        )

    conn.execute(
        (
            "INSERT INTO auto_runs VALUES "
            "('run_001', '2026-11-15T07:50:00+00:00', '2026-11-15T07:55:00+00:00', ?)"
        ),
        (json.dumps({"scan": {"seen": 3}}),),
    )

    if with_vectors:
        for idx, ref in enumerate(
            ["m_rust_1", "m_cjk_1", "m_oc_1", "codex:s-1", "codex:s-2", "openclaw-native:oc-1"]
        ):
            blob = vec_to_blob(make_unit_vec(idx))
            conn.execute(
                (
                    "INSERT OR REPLACE INTO auto_vectors "
                    "(ref, model, text_digest, vector) VALUES (?,?,?,?)"
                ),
                (ref, EMBED_MODEL, f"sha256:{idx:064x}", blob),
            )
    conn.commit()
    conn.close()
    return {"db_path": db_path, "embed_model": EMBED_MODEL}


def check_auto_and_console(root: Path, home: Path, env: dict[str, str]) -> tuple[Path, Path]:
    # 1. Dry-run MUST NOT create store_dir!
    dry_store_py = root / "auto_dry_py"
    dry_store_rs = root / "auto_dry_rs"
    py_dry = run_cli(
        PY_BIN,
        ["auto", "run", "--dry-run", "--step", "scan", "--json", "--store", str(dry_store_py)],
        env=env,
    )
    rs_dry = run_cli(
        RS_BIN,
        ["auto", "run", "--dry-run", "--step", "scan", "--json", "--store", str(dry_store_rs)],
        env=env,
    )
    py_dry_j = json.loads(py_dry.stdout) if py_dry.returncode == 0 else {}
    rs_dry_j = json.loads(rs_dry.stdout) if rs_dry.returncode == 0 else {}
    py_dry_scan = py_dry_j.get("scan", {}) if isinstance(py_dry_j, dict) else {}
    rs_dry_scan = rs_dry_j.get("scan", {}) if isinstance(rs_dry_j, dict) else {}
    dry_ok = (
        py_dry.returncode == 0
        and rs_dry.returncode == 0
        and not dry_store_py.exists()
        and not dry_store_rs.exists()
        and "skipped" not in rs_dry_scan
        and py_dry_scan.get("files_seen") == rs_dry_scan.get("files_seen")
        and py_dry_scan.get("sessions_new") == rs_dry_scan.get("sessions_new")
        and py_dry_scan.get("by_tool") == rs_dry_scan.get("by_tool")
    )
    detail = ""
    if not dry_ok:
        detail = (
            f"rc py={py_dry.returncode} rs={rs_dry.returncode} "
            f"py_exists={dry_store_py.exists()} rs_exists={dry_store_rs.exists()}\n"
            f"py_scan={py_dry_scan}\nrs_scan={rs_dry_scan}\n"
            f"rs_err={rs_dry.stderr[:300]}"
        )
    record(
        "auto run --dry-run (no store_dir, real scan counts)",
        dry_ok,
        detail,
        owner="@auto-engine/@cli-builder",
    )

    # 2. Real scan with plain .jsonl AND .jsonl.zst!
    scan_home = root / "auto_scan_home"
    scan_codex = scan_home / ".codex" / "sessions" / "2026" / "11" / "15"
    scan_codex.mkdir(parents=True)
    plain_jsonl = scan_codex / "rollout-plain.jsonl"
    plain_jsonl.write_text(
        "\n".join(
            [
                json.dumps(
                    {
                        "type": "session_meta",
                        "payload": {
                            "id": "auto-plain-1",
                            "timestamp": "2026-11-15T01:00:00Z",
                            "cwd": "/repo/auto",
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
                                    "text": "Plain session about Rust performance 效能測試",
                                }
                            ],
                        },
                    }
                ),
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    zst_src = scan_codex / "rollout-comp.jsonl"
    zst_src.write_text(
        "\n".join(
            [
                json.dumps(
                    {
                        "type": "session_meta",
                        "payload": {
                            "id": "auto-zst-1",
                            "timestamp": "2026-11-15T02:00:00Z",
                            "cwd": "/repo/auto",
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
                                    "text": "Compressed zst session 中文壓縮測試",
                                }
                            ],
                        },
                    }
                ),
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    zst_file = scan_codex / "rollout-comp.jsonl.zst"
    subprocess.run([ZSTD_BIN, "-q", "-f", str(zst_src), "-o", str(zst_file)], check=True)
    zst_src.unlink()

    scan_env = make_env(scan_home)
    py_store = root / "auto_store_py"
    rs_store = root / "auto_store_rs"
    py_scan = run_cli(
        PY_BIN, ["auto", "run", "--step", "scan", "--json", "--store", str(py_store)], env=scan_env
    )
    rs_scan = run_cli(
        RS_BIN, ["auto", "run", "--step", "scan", "--json", "--store", str(rs_store)], env=scan_env
    )
    scan_ok = py_scan.returncode == rs_scan.returncode == 0
    scan_detail = ""
    if scan_ok:
        py_j = json.loads(py_scan.stdout.strip())
        rs_j = json.loads(rs_scan.stdout.strip())
        py_c = table_row_counts(py_store / "session2memory.db")
        rs_c = table_row_counts(rs_store / "session2memory.db")
        if (
            py_c.get("auto_sessions") != rs_c.get("auto_sessions")
            or py_c.get("auto_sessions", 0) < 2
        ):
            scan_ok = False
            scan_detail = (
                f"auto_sessions mismatch py={py_c} rs={rs_c}\npy_json={py_j}\nrs_json={rs_j}"
            )
        elif table_schema_map(py_store / "session2memory.db") != table_schema_map(
            rs_store / "session2memory.db"
        ):
            scan_ok = False
            scan_detail = diff_snippet(
                json.dumps(
                    table_schema_map(py_store / "session2memory.db"), indent=2, sort_keys=True
                ),
                json.dumps(
                    table_schema_map(rs_store / "session2memory.db"), indent=2, sort_keys=True
                ),
            )
    else:
        scan_detail = (
            f"rc py={py_scan.returncode} rs={rs_scan.returncode}\n"
            f"py={py_scan.stderr}\nrs={rs_scan.stderr}"
        )
    record(
        "auto run --step scan --json (incl. .jsonl.zst)",
        scan_ok,
        scan_detail,
        owner="@auto-engine/@adapters",
    )

    # 3. auto status, search (keyword + semantic cosine via mock server), topics, memory
    stat_py = run_cli(PY_BIN, ["auto", "status", "--store", str(py_store)], env=scan_env)
    stat_rs = run_cli(RS_BIN, ["auto", "status", "--store", str(rs_store)], env=scan_env)
    record(
        "auto status",
        stat_py.returncode == stat_rs.returncode == 0 and bool(stat_rs.stdout.strip()),
        f"rc py={stat_py.returncode} rs={stat_rs.returncode}\n"
        f"py={stat_py.stdout[:200]}\nrs={stat_rs.stdout[:200]}",
        owner="@auto-engine/@cli-builder",
    )

    # Seed rich auto stores for search + console parity
    con_py_store = root / "con_py"
    con_rs_store = root / "con_rs"
    seed_auto_store_db(con_py_store, with_vectors=True)
    seed_auto_store_db(con_rs_store, with_vectors=True)

    # Keyword search parity (Latin + CJK + openclaw isolation)
    for label, q_args in [
        ("auto search (keyword latin)", ["auto", "search", "zstd", "--mode", "keyword", "--store"]),
        (
            "auto search (keyword CJK)",
            ["auto", "search", "向量搜尋", "--mode", "keyword", "--store"],
        ),
        (
            "auto search (openclaw isolation)",
            ["auto", "search", "zstd", "--mode", "keyword", "--reader", "openclaw", "--store"],
        ),
    ]:
        p = run_cli(PY_BIN, [*q_args, str(con_py_store)], env=env)
        r = run_cli(RS_BIN, [*q_args, str(con_rs_store)], env=env)
        ok = p.returncode == r.returncode == 0 and p.stdout.strip() == r.stdout.strip()
        record(
            label,
            ok,
            ""
            if ok
            else f"rc py={p.returncode} rs={r.returncode}\n" + diff_snippet(p.stdout, r.stdout),
            owner="@auto-engine/@cli-builder",
        )

    # Semantic search with mock embeddings server (1024-dim f32 cosine + interleaving a1c949c)
    check_semantic_search_interleaving(root, env)

    # auto topics & auto memory
    tp = run_cli(PY_BIN, ["auto", "topics", "--store", str(con_py_store)], env=env)
    tr = run_cli(RS_BIN, ["auto", "topics", "--store", str(con_rs_store)], env=env)
    record(
        "auto topics",
        tp.returncode == tr.returncode == 0 and tp.stdout.strip() == tr.stdout.strip(),
        "" if tp.stdout.strip() == tr.stdout.strip() else diff_snippet(tp.stdout, tr.stdout),
        owner="@auto-engine/@cli-builder",
    )

    mp = run_cli(
        PY_BIN,
        ["auto", "memory", "--workspace", "/repo/alpha", "--store", str(con_py_store)],
        env=env,
    )
    mr = run_cli(
        RS_BIN,
        ["auto", "memory", "--workspace", "/repo/alpha", "--store", str(con_rs_store)],
        env=env,
    )
    record(
        "auto memory",
        mp.returncode == mr.returncode == 0 and mp.stdout.strip() == mr.stdout.strip(),
        "" if mp.stdout.strip() == mr.stdout.strip() else diff_snippet(mp.stdout, mr.stdout),
        owner="@auto-engine/@cli-builder",
    )

    # 4. auto console: EVERY view & mutation matching Models.swift
    def call_console(binary: Path, store: Path, args: list[str]) -> tuple[int, dict[str, Any]]:
        res = run_cli(binary, ["auto", "console", *args, "--store", str(store)], env=env)
        try:
            data = json.loads(res.stdout.strip().splitlines()[-1])
        except Exception:
            data = {"_raw": res.stdout, "_err": res.stderr}
        return res.returncode, data

    views: list[tuple[str, list[str], set[str] | None]] = [
        ("overview", ["overview"], {"store", "counts", "last_run"}),
        ("projects", ["projects"], None),
        ("memories", ["memories", "--scope", "coding", "--status", "active"], None),
        (
            "memory",
            ["memory", "--id", "m_rust_1"],
            {
                "id",
                "project",
                "scope",
                "kind",
                "text",
                "status",
                "created_at",
                "last_confirmed_at",
                "supersedes_id",
                "evidence",
                "replaced_by",
                "restorable",
                "events",
                "evidence_sessions",
                "topic",
            },
        ),
        ("sessions", ["sessions", "--limit", "50"], None),
        ("search", ["search", "--query", "zstd", "--status", "active"], None),
        (
            "session",
            ["session", "--key", "codex:s-1"],
            {
                "key",
                "tool",
                "session_id",
                "agent",
                "scope",
                "project",
                "title",
                "summary",
                "summary_origin",
                "last_activity",
                "pending",
                "digest",
                "memories",
                "curation",
            },
        ),
        ("runs", ["runs", "--limit", "10"], None),
        ("topics", ["topics", "--scope", "coding"], None),
    ]
    bad_views = []
    extra_error_null_views = []
    for vname, vargs, expected_keys in views:
        prc, pj = call_console(PY_BIN, con_py_store, vargs)
        rrc, rj = call_console(RS_BIN, con_rs_store, vargs)
        # Normalize store path for overview comparison
        if vname == "overview":
            if isinstance(pj.get("data"), dict):
                pj["data"]["store"] = "<STORE>"
            if isinstance(rj.get("data"), dict):
                rj["data"]["store"] = "<STORE>"
        if rj.get("ok") is True and "error" in rj and rj["error"] is None and "error" not in pj:
            extra_error_null_views.append(vname)
            rj_cmp = {k: v for k, v in rj.items() if k != "error"}
        else:
            rj_cmp = rj
        if prc != rrc or prc != 0 or pj != rj_cmp:
            bad_views.append(
                f"{vname}: rc=({prc},{rrc})\n"
                + diff_snippet(
                    json.dumps(pj, ensure_ascii=False, indent=2, sort_keys=True),
                    json.dumps(rj_cmp, ensure_ascii=False, indent=2, sort_keys=True),
                )
            )
        elif expected_keys and isinstance(rj.get("data"), dict):
            missing = expected_keys - set(rj["data"].keys())
            if missing:
                bad_views.append(f"{vname}: missing keys {missing}")
    record(
        "auto console (read views data parity)",
        not bad_views,
        "\n".join(bad_views[:3]),
        owner="@auto-engine/@cli-builder",
    )
    record(
        "auto console (exact ok envelope omits error:null)",
        not extra_error_null_views,
        f"Rust ok envelopes include extra 'error': null (Python omits it) "
        f"on views: {extra_error_null_views}"
        if extra_error_null_views
        else "",
        owner="@auto-engine",
    )

    # Mutations (compare envelope shape + ok + keys; ignore dynamic timestamps/ids)
    def norm_mut(obj: dict[str, Any]) -> dict[str, Any]:
        txt = json.dumps(obj, ensure_ascii=False, sort_keys=True)
        txt = re.sub(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(\+00:00|Z)", "<TS>", txt)
        txt = re.sub(r"m_[0-9a-f]{10,}", "<MID>", txt)
        txt = re.sub(r"t_[0-9a-f]{8,}", "<TID>", txt)
        return json.loads(txt)

    mutations: list[tuple[str, list[str]]] = [
        ("retire", ["retire", "--id", "m_cjk_1", "--reason", "obsolete"]),
        ("restore", ["restore", "--id", "m_cjk_1", "--reason", "needed again"]),
        (
            "edit",
            [
                "edit",
                "--id",
                "m_rust_1",
                "--text",
                "Use native zstd crate exclusively.",
                "--reason",
                "tighten",
            ],
        ),
        (
            "add",
            [
                "add",
                "--topic",
                "t_rust",
                "--kind",
                "fact",
                "--text",
                "Added via parity harness.",
                "--reason",
                "manual",
            ],
        ),
        (
            "topic-add",
            ["topic-add", "--scope", "coding", "--name", "Perf", "--description", "Bench notes"],
        ),
        (
            "topic-edit",
            ["topic-edit", "--topic", "t_other", "--name", "Misc", "--description", "Updated misc"],
        ),
        ("move", ["move", "--id", "m_cjk_1", "--topic", "t_other", "--reason", "refile"]),
        (
            "topic-merge",
            ["topic-merge", "--topic", "t_other", "--into", "t_rust", "--reason", "consolidate"],
        ),
        ("requeue", ["requeue", "--key", "codex:s-1"]),
        ("skip", ["skip", "--key", "codex:s-2"]),
    ]
    bad_muts = []
    for mname, margs in mutations:
        prc, pj = call_console(PY_BIN, con_py_store, margs)
        rrc, rj = call_console(RS_BIN, con_rs_store, margs)
        if prc != rrc or pj.get("ok") != rj.get("ok"):
            bad_muts.append(
                f"{mname}: rc=({prc},{rrc}) ok=({pj.get('ok')},{rj.get('ok')}) "
                f"py_err={pj.get('error')} rs_err={rj.get('error')}"
            )
        elif isinstance(pj.get("data"), dict) and isinstance(rj.get("data"), dict):
            pk = set(pj["data"].keys())
            rk = set(rj["data"].keys())
            if pk != rk:
                bad_muts.append(f"{mname}: keys py_only={pk - rk} rs_only={rk - pk}")
    record(
        "auto console (all mutations)",
        not bad_muts,
        "\n".join(bad_muts[:4]),
        owner="@auto-engine/@cli-builder",
    )

    # Verify default `auto console memories` limit is 2000 (not truncated to 200)
    lim_py_store = root / "con_lim_py"
    lim_rs_store = root / "con_lim_rs"
    for d in (lim_py_store, lim_rs_store):
        seed_auto_store_db(d, with_vectors=False)
        conn = sqlite3.connect(d / "session2memory.db")
        now = "2026-11-15T08:00:00+00:00"
        cols = [c[1] for c in conn.execute("PRAGMA table_info(auto_memories)").fetchall()]
        has_topic = "topic_id" in cols
        extra = []
        for i in range(250):
            row = (
                f"m_lim_{i:04d}",
                "/repo/alpha",
                "coding",
                "fact",
                f"Limit regression memory {i}",
                f"limit regression memory {i}",
                "active",
                now,
                now,
                now,
                None,
                json.dumps(["codex:s-1"]),
            )
            if has_topic:
                row = (*row, "t_rust")
            extra.append(row)
        if has_topic:
            conn.executemany(
                (
                    "INSERT INTO auto_memories "
                    "(memory_id, project, scope, kind, text, text_norm, status, "
                    "created_at, updated_at, last_confirmed_at, supersedes_id, "
                    "evidence_json, topic_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)"
                ),
                extra,
            )
        else:
            conn.executemany(
                (
                    "INSERT INTO auto_memories "
                    "(memory_id, project, scope, kind, text, text_norm, status, "
                    "created_at, updated_at, last_confirmed_at, supersedes_id, "
                    "evidence_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)"
                ),
                extra,
            )
        conn.commit()
        conn.close()
    prc_l, pj_l = call_console(
        PY_BIN, lim_py_store, ["memories", "--scope", "coding", "--status", "active"]
    )
    rrc_l, rj_l = call_console(
        RS_BIN, lim_rs_store, ["memories", "--scope", "coding", "--status", "active"]
    )
    py_n = len(pj_l.get("data", [])) if isinstance(pj_l.get("data"), list) else -1
    rs_n = len(rj_l.get("data", [])) if isinstance(rj_l.get("data"), list) else -1
    record(
        "auto console memories (default limit >200)",
        prc_l == rrc_l == 0 and py_n == rs_n and rs_n >= 250,
        f"rc=({prc_l},{rrc_l}) count py={py_n} rs={rs_n}",
        owner="@cli-builder/@auto-engine",
    )

    # Phase 2: `auto optimize` (missing store fails w/o creating; existing adds 5 indexes)
    missing_opt = root / "missing_opt_store"
    opt_miss = run_cli(RS_BIN, ["auto", "optimize", "--store", str(missing_opt)], env=env)
    record(
        "auto optimize (missing store exit 1, no create)",
        opt_miss.returncode == 1 and not missing_opt.exists(),
        f"rc={opt_miss.returncode} exists={missing_opt.exists()} err={opt_miss.stderr[:160]}",
        owner="@cli-builder",
    )

    opt_ok = run_cli(
        RS_BIN, ["auto", "optimize", "--store", str(lim_rs_store), "--json"], env=env
    )
    opt_detail = ""
    opt_passed = False
    if opt_ok.returncode == 0:
        try:
            opt_j = json.loads(opt_ok.stdout)
            conn = sqlite3.connect(lim_rs_store / "session2memory.db")
            idx_names = {
                r[0]
                for r in conn.execute(
                    "SELECT name FROM sqlite_master WHERE type='index'"
                ).fetchall()
            }
            integ = conn.execute("PRAGMA integrity_check").fetchone()[0]
            conn.close()
            expected_idx = {
                "idx_auto_sessions_activity",
                "idx_auto_sessions_project_stats",
                "idx_auto_sessions_has_summary",
                "idx_auto_sessions_pending",
                "idx_auto_memories_scope_status",
            }
            missing_idx = expected_idx - idx_names
            py_after_opt = run_cli(
                PY_BIN, ["auto", "status", "--store", str(lim_rs_store)], env=env
            )
            opt_passed = (
                not missing_idx
                and integ == "ok"
                and opt_j.get("indexes_ensured", 0) >= 5
                and opt_j.get("stats_triggers_installed") is True
                and isinstance(opt_j.get("search_index_docs"), int)
                and isinstance(opt_j.get("vector_indexes"), list)
                and opt_j.get("sidecar_bytes", 0) > 0
                and py_after_opt.returncode == 0
            )
            if not opt_passed:
                opt_detail = (
                    f"missing={missing_idx} integ={integ} "
                    f"json={opt_j} py_rc={py_after_opt.returncode}"
                )
        except Exception as exc:
            opt_detail = f"parse/check err: {exc} out={opt_ok.stdout[:200]}"
    else:
        opt_detail = f"rc={opt_ok.returncode} err={opt_ok.stderr[:200]}"
    record(
        "auto optimize (5 indexes + stats + sidecars + py)",
        opt_passed,
        opt_detail,
        "@auto-engine",
    )

    # Phase 3: `auto optimize --no-sidecars --json` must not create search.s2mi
    noside_store = root / "noside_store"
    seed_auto_store_db(noside_store, with_vectors=False)
    noside_res = run_cli(
        RS_BIN,
        ["auto", "optimize", "--no-sidecars", "--store", str(noside_store), "--json"],
        env=env,
    )
    noside_s2mi = noside_store / "index" / "search.s2mi"
    noside_ok = False
    noside_detail = ""
    if noside_res.returncode == 0:
        ns_j = json.loads(noside_res.stdout)
        noside_ok = (
            ns_j.get("stats_triggers_installed") is True
            and ns_j.get("search_index_docs") == 0
            and not noside_s2mi.exists()
        )
        if not noside_ok:
            noside_detail = f"json={ns_j} s2mi_exists={noside_s2mi.exists()}"
    else:
        noside_detail = f"rc={noside_res.returncode} err={noside_res.stderr[:200]}"
    record("auto optimize --no-sidecars (no search.s2mi)", noside_ok, noside_detail, "@cli-builder")

    # Phase 3: raw Python sqlite3 write bumps auto_stats triggers & stale fallback stays exact
    trig_ok = False
    trig_detail = ""
    try:
        conn = sqlite3.connect(lim_rs_store / "session2memory.db")
        before_stats = dict(conn.execute("SELECT key, val FROM auto_stats").fetchall())
        conn.execute(
            "INSERT INTO auto_sessions VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (
                "codex:trig-1",
                "codex",
                "trig-1",
                None,
                "coding",
                "/repo/alpha",
                "Trigger test 觸發測試",
                "Unique phrase zzyzxtrigger for stale fallback check.",
                "llm",
                "d",
                1,
                1,
                "2026-11-16T01:00:00+00:00",
                "2026-11-16T01:00:00+00:00",
            ),
        )
        conn.commit()
        after_stats = dict(conn.execute("SELECT key, val FROM auto_stats").fetchall())
        conn.close()
        rs_stale_search = run_cli(
            RS_BIN,
            ["auto", "search", "zzyzxtrigger", "--mode", "keyword", "--store", str(lim_rs_store)],
            env=env,
        )
        trig_ok = (
            after_stats.get("sessions_total", 0) == before_stats.get("sessions_total", 0) + 1
            and after_stats.get("search_rev", 0) > before_stats.get("search_rev", 0)
            and rs_stale_search.returncode == 0
            and "zzyzxtrigger" in rs_stale_search.stdout
        )
        if not trig_ok:
            trig_detail = (
                f"before={before_stats} after={after_stats} "
                f"rc={rs_stale_search.returncode} out={rs_stale_search.stdout[:180]}"
            )
    except Exception as exc:
        trig_detail = repr(exc)
    record("auto_stats triggers + stale s2mi fallback", trig_ok, trig_detail, "@index-engine")

    # Phase 3: `auto serve` NDJSON RPC (reads + write visible immediately + malformed JSON + EOF)
    serve_reqs = [
        json.dumps({"id": 1, "args": ["overview"]}),
        json.dumps(
            {
                "id": 2,
                "args": [
                    "add",
                    "--topic",
                    "t_rust",
                    "--kind",
                    "fact",
                    "--text",
                    "Serve RPC live write check.",
                    "--reason",
                    "parity",
                ],
            }
        ),
        json.dumps({"id": 3, "args": ["search", "--query", "Serve RPC", "--status", "active"]}),
        "{not valid json",
        json.dumps({"id": 4, "args": ["topics", "--scope", "coding"]}),
    ]
    srv_res = run_cli(
        RS_BIN,
        ["auto", "serve", "--store", str(lim_rs_store)],
        env=env,
        stdin_text="\n".join(serve_reqs) + "\n",
    )
    srv_ok = False
    srv_detail = ""
    if srv_res.returncode == 0:
        lines = [json.loads(ln) for ln in srv_res.stdout.splitlines() if ln.strip()]
        srv_ok = (
            len(lines) == 5
            and lines[0].get("id") == 1
            and lines[0].get("ok") is True
            and lines[1].get("id") == 2
            and lines[1].get("ok") is True
            and lines[2].get("id") == 3
            and lines[2].get("ok") is True
            and "Serve RPC live write check." in json.dumps(lines[2].get("data"))
            and lines[3].get("id") is None
            and lines[3].get("ok") is False
            and lines[4].get("id") == 4
            and lines[4].get("ok") is True
        )
        if not srv_ok:
            srv_detail = f"lines={lines}"
    else:
        srv_detail = f"rc={srv_res.returncode} err={srv_res.stderr[:200]}"
    record("auto serve NDJSON RPC (read/write/bad-json/EOF)", srv_ok, srv_detail, "@cli-builder")

    # Phase 2: `auto run --llm-concurrency 4 --embed-concurrency 4 --dry-run`
    conc_dry = root / "conc_dry_store"
    conc_res = run_cli(
        RS_BIN,
        [
            "auto",
            "run",
            "--dry-run",
            "--step",
            "scan",
            "--llm-concurrency",
            "4",
            "--embed-concurrency",
            "4",
            "--json",
            "--store",
            str(conc_dry),
        ],
        env=env,
    )
    record(
        "auto run --llm-concurrency 4 --dry-run (no create)",
        conc_res.returncode == 0 and not conc_dry.exists(),
        f"rc={conc_res.returncode} exists={conc_dry.exists()} err={conc_res.stderr[:160]}",
        owner="@cli-builder",
    )

    return py_store, rs_store


def check_semantic_search_interleaving(root: Path, env: dict[str, str]) -> None:
    """Serve 1024-dim f32 vectors over loopback HTTP; verify cosine + interleaving (a1c949c)."""
    import threading
    from http.server import BaseHTTPRequestHandler, HTTPServer

    q_vec = make_unit_vec(99)

    # Build DB where session summaries sit slightly closer to q_vec than memories
    # so single ranking buries memories; per-kind interleaving puts them in alternating slots.
    def blend(base: list[float], other: list[float], alpha: float) -> list[float]:
        v = [alpha * a + (1.0 - alpha) * b for a, b in zip(base, other, strict=True)]
        n = math.sqrt(sum(x * x for x in v)) or 1.0
        return [x / n for x in v]

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length))
            inputs = body.get("input", [])
            data = [{"embedding": q_vec, "index": i} for i in range(len(inputs))]
            out = json.dumps({"data": data}).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)

        def log_message(self, *args: Any) -> None:
            pass

    srv = HTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        py_dir = root / "sem_py"
        rs_dir = root / "sem_rs"
        for d in (py_dir, rs_dir):
            seed_auto_store_db(d, with_vectors=False)
            conn = sqlite3.connect(d / "session2memory.db")
            now = "2026-11-15T08:00:00+00:00"
            # Replace with 6 sessions (high sim: 0.99..0.94) + 3 memories (lower sim: 0.80..0.70)
            conn.execute("DELETE FROM auto_sessions")
            conn.execute("DELETE FROM auto_memories")
            conn.execute("DELETE FROM auto_vectors")
            for i in range(6):
                sk = f"codex:sem-s-{i}"
                conn.execute(
                    "INSERT INTO auto_sessions VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    (
                        sk,
                        "codex",
                        f"sem-s-{i}",
                        None,
                        "coding",
                        "/repo/sem",
                        f"Session {i}",
                        f"Summary {i}",
                        "llm",
                        "d",
                        1,
                        1,
                        now,
                        now,
                    ),
                )
                v = blend(q_vec, make_unit_vec(10 + i), 0.95 - i * 0.03)
                conn.execute(
                    "INSERT INTO auto_vectors VALUES (?,?,?,?)",
                    (sk, EMBED_MODEL, f"d{i}", vec_to_blob(v)),
                )
            for i in range(3):
                mid = f"m_sem_{i}"
                conn.execute(
                    (
                    "INSERT INTO auto_memories "
                    "(memory_id, project, scope, kind, text, text_norm, status, "
                    "created_at, updated_at, last_confirmed_at, supersedes_id, "
                    "evidence_json, topic_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)"
                ),
                    (
                        mid,
                        "/repo/sem",
                        "coding",
                        "decision",
                        f"Memory item {i}",
                        f"memory item {i}",
                        "active",
                        now,
                        now,
                        now,
                        None,
                        json.dumps([f"codex:sem-s-{i}"]),
                        "t_rust",
                    ),
                )
                v = blend(q_vec, make_unit_vec(40 + i), 0.70 - i * 0.05)
                conn.execute(
                    "INSERT INTO auto_vectors VALUES (?,?,?,?)",
                    (mid, EMBED_MODEL, f"m{i}", vec_to_blob(v)),
                )
            conn.commit()
            conn.close()

        sem_env = dict(env)
        sem_env["SESSION2MEMORY_EMBED_API_URL"] = f"http://127.0.0.1:{port}/v1/embeddings"
        sem_env["SESSION2MEMORY_EMBED_API_KEY"] = "test-key"
        sem_env["SESSION2MEMORY_EMBED_API_MODEL"] = EMBED_MODEL
        sem_env["SESSION2MEMORY_EMBED_MODEL"] = EMBED_MODEL

        p = run_cli(
            PY_BIN,
            [
                "auto",
                "search",
                "unrelated query",
                "--mode",
                "semantic",
                "--no-rerank",
                "--limit",
                "6",
                "--store",
                str(py_dir),
            ],
            env=sem_env,
        )
        r = run_cli(
            RS_BIN,
            [
                "auto",
                "search",
                "unrelated query",
                "--mode",
                "semantic",
                "--no-rerank",
                "--limit",
                "6",
                "--store",
                str(rs_dir),
            ],
            env=sem_env,
        )
        ok = p.returncode == r.returncode == 0 and p.stdout.strip() == r.stdout.strip()
        record(
            "auto search (semantic 1024-dim f32 + a1c949c interleaving)",
            ok,
            ""
            if ok
            else f"rc py={p.returncode} rs={r.returncode}\n"
            f"py_err={p.stderr[:200]}\nrs_err={r.stderr[:200]}\n"
            + diff_snippet(p.stdout, r.stdout),
            owner="@auto-engine",
        )
    finally:
        srv.shutdown()
        srv.server_close()


def check_review_web(root: Path, env: dict[str, str]) -> None:
    base = root / "web_test"
    codex_dir = base / "codex" / "2026" / "05" / "22"
    codex_dir.mkdir(parents=True)
    (codex_dir / "w1.jsonl").write_text(
        "\n".join(
            [
                json.dumps(
                    {
                        "type": "session_meta",
                        "payload": {
                            "id": "web-s1",
                            "timestamp": "2026-05-22T01:00:00Z",
                            "cwd": str(base / "ws"),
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
                                    "text": "Decision: web review loopback test.",
                                }
                            ],
                        },
                    }
                ),
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    out = base / "out"
    imp = run_cli(
        RS_BIN,
        [
            "import",
            "--date",
            DATE,
            "--tool",
            "codex",
            "--source-root",
            f"codex={base / 'codex'}",
            "--no-agentic-os",
            "--output",
            str(out),
        ],
        env=env,
    )
    assert imp.returncode == 0

    # 1. Non-loopback host MUST be rejected
    bad_host = run_cli(
        RS_BIN,
        ["review", "web", "--date", DATE, "--output", str(out), "--host", "0.0.0.0", "--port", "0"],
        env=env,
        timeout=5,
    )
    non_loopback_rejected = bad_host.returncode != 0

    # 2. Pick ephemeral port and start server
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]

    proc = subprocess.Popen(
        [
            str(RS_BIN),
            "review",
            "web",
            "--date",
            DATE,
            "--output",
            str(out),
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
        ],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        # Wait for server to listen
        html = ""
        for _ in range(30):
            try:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
                conn.request("GET", "/", headers={"Host": f"127.0.0.1:{port}"})
                resp = conn.getresponse()
                html = resp.read().decode("utf-8")
                get_status = resp.status
                conn.close()
                break
            except Exception:
                time.sleep(0.1)
        else:
            record(
                "review web (loopback/GET/POST/CSRF)",
                False,
                "server did not start listening",
                owner="@cli-builder",
            )
            return

        m_csrf = re.search(r'name="csrf_token"\s+value="([^"]+)"', html)
        m_id = re.search(r'name="review_id"\s+value="([^"]+)"', html)
        if not m_csrf or not m_id:
            record(
                "review web (loopback/GET/POST/CSRF)",
                False,
                f"missing csrf/review_id in HTML: {html[:300]}",
                owner="@cli-builder",
            )
            return
        csrf = m_csrf.group(1)
        rid = m_id.group(1)

        # Invalid CSRF must be rejected (403)
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        body_bad = urllib.parse.urlencode(
            {"action": "approve", "review_id": rid, "csrf_token": "wrong-token"}
        )
        conn.request(
            "POST",
            "/action",
            body=body_bad,
            headers={
                "Content-Type": "application/x-www-form-urlencoded",
                "Host": f"127.0.0.1:{port}",
            },
        )
        bad_csrf_status = conn.getresponse().status
        conn.close()

        # Host mismatch (DNS rebinding) must be rejected (403/400)
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        conn.request("GET", "/", headers={"Host": f"evil.example:{port}"})
        bad_host_hdr_status = conn.getresponse().status
        conn.close()

        # Valid POST must succeed (303)
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        body_ok = urllib.parse.urlencode(
            {"action": "approve", "review_id": rid, "csrf_token": csrf, "durable": "on"}
        )
        conn.request(
            "POST",
            "/action",
            body=body_ok,
            headers={
                "Content-Type": "application/x-www-form-urlencoded",
                "Host": f"127.0.0.1:{port}",
            },
        )
        ok_post_status = conn.getresponse().status
        conn.close()

        ok = (
            non_loopback_rejected
            and get_status == 200
            and bad_csrf_status == 403
            and bad_host_hdr_status == 421
            and ok_post_status == 303
        )
        record(
            "review web (loopback/GET/POST/CSRF)",
            ok,
            f"non_loopback_rejected={non_loopback_rejected} get={get_status} "
            f"bad_csrf={bad_csrf_status} bad_host_hdr={bad_host_hdr_status} "
            f"ok_post={ok_post_status}",
            owner="@cli-builder",
        )
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()


def check_cross_db_compat(
    env: dict[str, str], py_out: Path, rs_out: Path, py_auto: Path, rs_auto: Path
) -> None:
    # 1. Python reads Rust's session2memory.db
    py_wl = run_cli(
        PY_BIN,
        ["worklog", "--from", "2026-05-01", "--to", "2026-05-31", "--output", str(rs_out)],
        env=env,
    )
    py_rev = run_cli(PY_BIN, ["review", "list", "--date", DATE, "--output", str(rs_out)], env=env)
    record(
        "cross-DB: Python reads Rust session2memory.db",
        py_wl.returncode == 0 and py_rev.returncode == 0,
        f"wl_rc={py_wl.returncode} rev_rc={py_rev.returncode} "
        f"err={py_wl.stderr[:200]} {py_rev.stderr[:200]}",
        owner="@state-engine",
    )

    # 2. Rust reads Python's session2memory.db
    rs_wl = run_cli(
        RS_BIN,
        ["worklog", "--from", "2026-05-01", "--to", "2026-05-31", "--output", str(py_out)],
        env=env,
    )
    rs_rev = run_cli(RS_BIN, ["review", "list", "--date", DATE, "--output", str(py_out)], env=env)
    record(
        "cross-DB: Rust reads Python session2memory.db",
        rs_wl.returncode == 0 and rs_rev.returncode == 0,
        f"wl_rc={rs_wl.returncode} rev_rc={rs_rev.returncode} "
        f"err={rs_wl.stderr[:200]} {rs_rev.stderr[:200]}",
        owner="@state-engine",
    )

    # 3. Python reads Rust's auto.db (session2memory.db)
    py_ast = run_cli(PY_BIN, ["auto", "console", "sessions", "--store", str(rs_auto)], env=env)
    py_as = run_cli(PY_BIN, ["auto", "status", "--store", str(rs_auto)], env=env)
    record(
        "cross-DB: Python reads Rust auto store",
        py_ast.returncode == 0
        and py_as.returncode == 0
        and '"ok":true' in py_ast.stdout.replace(" ", ""),
        f"console_rc={py_ast.returncode} status_rc={py_as.returncode} "
        f"err={py_ast.stderr[:200]} {py_as.stderr[:200]}",
        owner="@auto-engine",
    )

    # 4. Rust reads Python's auto.db (session2memory.db)
    rs_ast = run_cli(RS_BIN, ["auto", "console", "sessions", "--store", str(py_auto)], env=env)
    rs_as = run_cli(RS_BIN, ["auto", "status", "--store", str(py_auto)], env=env)
    record(
        "cross-DB: Rust reads Python auto store",
        rs_ast.returncode == 0
        and rs_as.returncode == 0
        and '"ok":true' in rs_ast.stdout.replace(" ", ""),
        f"console_rc={rs_ast.returncode} status_rc={rs_as.returncode} "
        f"err={rs_ast.stderr[:200]} {rs_ast.stderr[:200]}",
        owner="@auto-engine",
    )


def check_hks_compat(root: Path, env: dict[str, str]) -> None:
    adjacent = REPO_ROOT.parent
    candidates = [adjacent / "Hybrid-Knowledge-System", adjacent / "hks"]
    hks_root = next((p for p in candidates if (p / "pyproject.toml").exists()), None)
    if hks_root is None:
        record("HKS compatibility (Rust output)", True, "SKIP: adjacent HKS not found")
        return

    memory_text = "use HKS generated docs only."
    source_root = root / "hks_codex"
    sdir = source_root / "2026" / "05" / "22"
    sdir.mkdir(parents=True)
    raw_path = sdir / "session.jsonl"
    raw_path.write_text(
        "\n".join(
            [
                json.dumps(
                    {
                        "type": "session_meta",
                        "payload": {
                            "id": "codex-hks-compat",
                            "timestamp": "2026-05-22T01:00:00Z",
                            "cwd": str(root / "hks_repo"),
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "response_item",
                        "payload": {
                            "type": "message",
                            "role": "user",
                            "content": [{"type": "input_text", "text": f"Decision: {memory_text}"}],
                        },
                    }
                ),
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    out = root / "hks_session_memory"
    imp = run_cli(
        RS_BIN,
        [
            "import",
            "--date",
            "2026-05-22",
            "--tool",
            "codex",
            "--source-root",
            f"codex={source_root}",
            "--no-agentic-os",
            "--output",
            str(out),
        ],
        env=env,
    )
    if imp.returncode != 0:
        record(
            "HKS compatibility (Rust output)",
            False,
            f"rust import failed: {imp.stderr}",
            owner="@state-engine",
        )
        return

    ks_env = os.environ.copy()
    ks_env["HKS_EMBEDDING_MODEL"] = "simple"
    ks_root = root / "ks_root"
    ks_env["KS_ROOT"] = str(ks_root)

    ingest = subprocess.run(
        ["uv", "run", "ks", "ingest", str(out)],
        cwd=hks_root,
        env=ks_env,
        text=True,
        capture_output=True,
        check=False,
    )
    if ingest.returncode != 0:
        record(
            "HKS compatibility (Rust output)",
            False,
            f"ks ingest failed: {ingest.stdout}\n{ingest.stderr}",
            owner="@state-engine",
        )
        return

    src_list = subprocess.run(
        ["uv", "run", "ks", "source", "list"],
        cwd=hks_root,
        env=ks_env,
        text=True,
        capture_output=True,
        check=False,
    )
    query = subprocess.run(
        ["uv", "run", "ks", "query", "HKS generated docs", "--writeback=no"],
        cwd=hks_root,
        env=ks_env,
        text=True,
        capture_output=True,
        check=False,
    )
    daily = (out / "daily" / "2026-05-22.md").read_text(encoding="utf-8")

    payload = json.loads(src_list.stdout)
    detail = payload["trace"]["steps"][0]["detail"]
    relpaths = [s["relpath"] for s in detail["sources"]]
    query_txt = json.dumps(json.loads(query.stdout), ensure_ascii=False)
    ok = (
        src_list.returncode == 0
        and query.returncode == 0
        and relpaths == ["daily/2026-05-22.md"]
        and memory_text in daily
        and raw_path.as_posix() not in src_list.stdout
        and raw_path.as_posix() not in daily
        and memory_text in query_txt
        and "daily/2026-05-22.md" in query_txt
    )
    record(
        "HKS compatibility (Rust output)",
        ok,
        ""
        if ok
        else f"relpaths={relpaths} mem_in_daily={memory_text in daily} "
        f"mem_in_q={memory_text in query_txt} "
        f"leak={raw_path.as_posix() in daily or raw_path.as_posix() in src_list.stdout}",
        owner="@state-engine",
    )


def main() -> int:
    if not PY_BIN.exists():
        print(f"ERROR: Python binary not found: {PY_BIN}", file=sys.stderr)
        return 2
    if not RS_BIN.exists():
        print(f"ERROR: Rust binary not found: {RS_BIN}", file=sys.stderr)
        return 2

    with tempfile.TemporaryDirectory(prefix="s2m_parity_") as td:
        root = Path(td).resolve()
        home = root / "home"
        home.mkdir()
        env = make_env(home)
        source_dirs, raw_paths = seed_fixtures_into_sources(root, home)

        print(f"Python: {PY_BIN}")
        print(f"Rust:   {RS_BIN}")
        print(f"Temp:   {root}\n")

        check_discover(home, env)
        py_out, rs_out = check_import_multitool(root, env, source_dirs, raw_paths)
        check_golden_outputs(root, env)
        check_review_memory_sync(root, env)
        check_handoff_and_hooks(root, home, env)
        py_auto, rs_auto = check_auto_and_console(root, home, env)
        check_review_web(root, env)
        check_cross_db_compat(env, py_out, rs_out, py_auto, rs_auto)
        check_hks_compat(root, env)

    passed = sum(1 for r in RESULTS if r.passed)
    failed = sum(1 for r in RESULTS if not r.passed)
    print(f"\n=== SUMMARY: {passed} PASS, {failed} FAIL (total {len(RESULTS)}) ===")
    if failed:
        print("Failed checks:")
        for r in RESULTS:
            if not r.passed:
                print(f"  - {r.name} ({r.owner})")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
