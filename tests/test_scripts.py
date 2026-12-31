import os
import subprocess
from pathlib import Path


def test_daily_hks_script_uses_dated_output_and_parent_hks_root(tmp_path: Path) -> None:
    script = Path("scripts/daily-session-memory-to-hks.sh")
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    log_path = tmp_path / "uv.log"
    fake_uv = fake_bin / "uv"
    fake_uv.write_text(
        "#!/bin/sh\n"
        "printf '%s ' \"cwd=$PWD\" \"KS_ROOT=$KS_ROOT\" >> \"$UV_LOG\"\n"
        "printf '%s\\n' \"HKS_EMBEDDING_MODEL=$HKS_EMBEDDING_MODEL args=$*\" >> \"$UV_LOG\"\n"
        "case \"$*\" in\n"
        "  *\"session2memory import\"*) "
        "printf 'date=2026-05-28 tools=4 sessions=1 written=1 candidates=1\\n' ;;\n"
        "  *\"ks update\"*) "
        "printf '{\"answer\":\"update ok: 1 completed / 0 failed\"}\\n' ;;\n"
        "  *\"ks source list\"*) printf '{\"answer\":\"source catalog：1 / 1 sources\"}\\n' ;;\n"
        "esac\n",
        encoding="utf-8",
    )
    fake_uv.chmod(0o755)
    hks_repo = tmp_path / "hks"
    hks_repo.mkdir()
    output_root = tmp_path / "out" / "session-memory"
    ks_root = tmp_path / "ks"
    env = {
        **os.environ,
        "PATH": f"{fake_bin}{os.pathsep}{os.environ['PATH']}",
        "UV_LOG": str(log_path),
        "HKS_REPO": str(hks_repo),
        "KS_ROOT": str(ks_root),
        "SESSION2MEMORY_OUTPUT_ROOT": str(output_root),
        "SESSION2MEMORY_USE_PYTHON": "1",
        "HKS_EMBEDDING_MODEL": "simple",
    }

    result = subprocess.run(
        ["bash", str(script), "--date", "2026-05-28"],
        check=False,
        env=env,
        text=True,
        capture_output=True,
    )

    assert result.returncode == 0, result.stderr
    log = log_path.read_text(encoding="utf-8")
    dated_output = output_root / "2026-05-28"
    tool_args = (
        "--tool claude --tool claude-desktop --tool codex --tool cursor "
        "--tool cursor-cli --tool opencode --tool qwen"
    )
    assert (
        f"session2memory import --date 2026-05-28 --output {dated_output} "
        f"{tool_args} --dry-run"
    ) in log
    assert (
        f"session2memory import --date 2026-05-28 --output {dated_output} "
        f"{tool_args}"
    ) in log
    assert f"ks update {output_root}" in log
    assert "ks source list --relpath-query 2026-05-28" in log
    assert f"KS_ROOT={ks_root}" in log


def _write_fake_uv(fake_bin: Path) -> None:
    fake_uv = fake_bin / "uv"
    fake_uv.write_text(
        "#!/bin/sh\n"
        "printf '%s ' \"cwd=$PWD\" \"KS_ROOT=$KS_ROOT\" >> \"$UV_LOG\"\n"
        "printf '%s\\n' \"HKS_EMBEDDING_MODEL=$HKS_EMBEDDING_MODEL args=$*\" >> \"$UV_LOG\"\n"
        "case \"$*\" in\n"
        "  *\"session2memory import\"*) "
        "printf 'date=2026-05-28 tools=4 sessions=1 written=1 candidates=1\\n' ;;\n"
        "  *\"ks update\"*) "
        "printf '{\"answer\":\"update ok: 1 completed / 0 failed\"}\\n' ;;\n"
        "  *\"ks source list\"*) printf '{\"answer\":\"source catalog：1 / 1 sources\"}\\n' ;;\n"
        "esac\n",
        encoding="utf-8",
    )
    fake_uv.chmod(0o755)


def test_daily_hks_script_uses_session2memory_bin_override(tmp_path: Path) -> None:
    script = Path("scripts/daily-session-memory-to-hks.sh")
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    _write_fake_uv(fake_bin)
    uv_log = tmp_path / "uv.log"
    s2m_log = tmp_path / "s2m.log"
    fake_s2m = fake_bin / "custom-s2m"
    fake_s2m.write_text(
        "#!/bin/sh\n"
        "printf '%s\\n' \"bin=$0 args=$*\" >> \"$S2M_LOG\"\n",
        encoding="utf-8",
    )
    fake_s2m.chmod(0o755)
    hks_repo = tmp_path / "hks"
    hks_repo.mkdir()
    output_root = tmp_path / "out" / "session-memory"
    env = {
        **os.environ,
        "PATH": f"{fake_bin}{os.pathsep}{os.environ['PATH']}",
        "UV_LOG": str(uv_log),
        "S2M_LOG": str(s2m_log),
        "HKS_REPO": str(hks_repo),
        "KS_ROOT": str(tmp_path / "ks"),
        "SESSION2MEMORY_OUTPUT_ROOT": str(output_root),
        "SESSION2MEMORY_BIN": str(fake_s2m),
    }

    result = subprocess.run(
        ["bash", str(script), "--date", "2026-05-28"],
        check=False,
        env=env,
        text=True,
        capture_output=True,
    )

    assert result.returncode == 0, result.stderr
    s2m_calls = s2m_log.read_text(encoding="utf-8")
    uv_calls = uv_log.read_text(encoding="utf-8")
    dated_output = output_root / "2026-05-28"
    assert f"bin={fake_s2m} args=import --date 2026-05-28 --output {dated_output}" in s2m_calls
    assert "session2memory import" not in uv_calls
    assert f"ks update {output_root}" in uv_calls


def test_daily_hks_script_prefers_rust_binary_and_respects_python_fallback(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    scripts_dir = repo / "scripts"
    scripts_dir.mkdir(parents=True)
    script = scripts_dir / "daily-session-memory-to-hks.sh"
    script.write_text(
        Path("scripts/daily-session-memory-to-hks.sh").read_text(encoding="utf-8"),
        encoding="utf-8",
    )
    script.chmod(0o755)
    rust_bin = repo / "rust" / "target" / "release" / "session2memory"
    rust_bin.parent.mkdir(parents=True)
    rust_bin.write_text(
        "#!/bin/sh\n"
        "printf '%s\\n' \"rust=$0 args=$*\" >> \"$RUST_LOG\"\n",
        encoding="utf-8",
    )
    rust_bin.chmod(0o755)

    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    _write_fake_uv(fake_bin)
    hks_repo = tmp_path / "hks"
    hks_repo.mkdir()
    output_root = tmp_path / "out" / "session-memory"
    base_env = {
        **os.environ,
        "PATH": f"{fake_bin}{os.pathsep}{os.environ['PATH']}",
        "HKS_REPO": str(hks_repo),
        "KS_ROOT": str(tmp_path / "ks"),
        "SESSION2MEMORY_OUTPUT_ROOT": str(output_root),
    }
    base_env.pop("SESSION2MEMORY_BIN", None)
    base_env.pop("SESSION2MEMORY_USE_PYTHON", None)

    rust_log = tmp_path / "rust.log"
    uv_log_auto = tmp_path / "uv-auto.log"
    res_auto = subprocess.run(
        ["bash", str(script), "--date", "2026-05-28"],
        check=False,
        env={**base_env, "RUST_LOG": str(rust_log), "UV_LOG": str(uv_log_auto)},
        text=True,
        capture_output=True,
    )
    assert res_auto.returncode == 0, res_auto.stderr
    assert f"rust={rust_bin} args=import --date 2026-05-28" in rust_log.read_text(encoding="utf-8")
    assert "session2memory import" not in uv_log_auto.read_text(encoding="utf-8")

    rust_log_py = tmp_path / "rust-py.log"
    uv_log_py = tmp_path / "uv-py.log"
    res_py = subprocess.run(
        ["bash", str(script), "--date", "2026-05-28"],
        check=False,
        env={
            **base_env,
            "SESSION2MEMORY_USE_PYTHON": "1",
            "RUST_LOG": str(rust_log_py),
            "UV_LOG": str(uv_log_py),
        },
        text=True,
        capture_output=True,
    )
    assert res_py.returncode == 0, res_py.stderr
    assert not rust_log_py.exists()
    assert "session2memory import --date 2026-05-28" in uv_log_py.read_text(encoding="utf-8")


def test_nightly_auto_passes_llm_concurrency_only_to_rust_binary(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    scripts_dir = repo / "scripts"
    scripts_dir.mkdir(parents=True)
    script = scripts_dir / "nightly-auto.sh"
    script.write_text(
        Path("scripts/nightly-auto.sh").read_text(encoding="utf-8"),
        encoding="utf-8",
    )
    script.chmod(0o755)
    rust_bin = repo / "rust" / "target" / "release" / "session2memory"
    rust_bin.parent.mkdir(parents=True)
    rust_bin.write_text(
        "#!/bin/sh\n"
        "printf 'llm=%s embed=%s args=%s\\n' "
        "\"$SESSION2MEMORY_AUTO_LLM_CONCURRENCY\" \"$SESSION2MEMORY_EMBED_CONCURRENCY\" \"$*\"\n",
        encoding="utf-8",
    )
    rust_bin.chmod(0o755)

    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    fake_uv = fake_bin / "uv"
    fake_uv.write_text(
        "#!/bin/sh\n"
        "printf 'llm=%s embed=%s args=%s\\n' "
        "\"$SESSION2MEMORY_AUTO_LLM_CONCURRENCY\" \"$SESSION2MEMORY_EMBED_CONCURRENCY\" \"$*\"\n",
        encoding="utf-8",
    )
    fake_uv.chmod(0o755)
    custom_bin = fake_bin / "custom-s2m"
    custom_bin.write_text(
        "#!/bin/sh\n"
        "printf 'llm=%s embed=%s args=%s\\n' "
        "\"$SESSION2MEMORY_AUTO_LLM_CONCURRENCY\" \"$SESSION2MEMORY_EMBED_CONCURRENCY\" \"$*\"\n",
        encoding="utf-8",
    )
    custom_bin.chmod(0o755)

    home = tmp_path / "home"
    home.mkdir()
    store = tmp_path / "store"
    base_env = {
        "HOME": str(home),
        "PATH": f"{fake_bin}{os.pathsep}/usr/bin:/bin",
        "SESSION2MEMORY_AUTO_STORE": str(store),
    }

    def run_and_read(extra_env: dict[str, str]) -> str:
        res = subprocess.run(
            ["bash", str(script)],
            check=False,
            env={**base_env, **extra_env},
            text=True,
            capture_output=True,
        )
        assert res.returncode == 0, res.stderr
        report_path = Path(res.stdout.strip().split()[0].split("=", 1)[1])
        return report_path.read_text(encoding="utf-8").strip()

    rust_default = run_and_read({})
    assert rust_default.startswith("llm=4 embed=4 args=auto run "), rust_default
    assert "--llm-concurrency 4" in rust_default

    rust_custom = run_and_read(
        {"SESSION2MEMORY_AUTO_LLM_CONCURRENCY": "6", "SESSION2MEMORY_EMBED_CONCURRENCY": "3"}
    )
    assert rust_custom.startswith("llm=6 embed=3 args=auto run "), rust_custom
    assert "--llm-concurrency 6" in rust_custom

    py_fallback = run_and_read({"SESSION2MEMORY_USE_PYTHON": "1"})
    assert py_fallback.startswith("llm=4 embed=4 args=run session2memory auto run "), py_fallback
    assert "--llm-concurrency" not in py_fallback

    bin_override = run_and_read({"SESSION2MEMORY_BIN": str(custom_bin)})
    assert bin_override.startswith("llm=4 embed=4 args=auto run "), bin_override
    assert "--llm-concurrency" not in bin_override


def test_nightly_launchd_plist_forwards_phase2_env_vars(tmp_path: Path) -> None:
    script = Path("scripts/nightly-launchd-plist.sh")
    env = {
        **os.environ,
        "SESSION2MEMORY_AUTO_STORE": str(tmp_path / "store"),
        "SESSION2MEMORY_AUTO_LLM_CONCURRENCY": "6",
        "SESSION2MEMORY_EMBED_CONCURRENCY": "3",
        "SESSION2MEMORY_BIN": "/opt/bin/session2memory",
        "SESSION2MEMORY_USE_PYTHON": "1",
    }
    res = subprocess.run(
        ["bash", str(script)],
        check=False,
        env=env,
        text=True,
        capture_output=True,
    )
    assert res.returncode == 0, res.stderr
    for key, val in [
        ("SESSION2MEMORY_AUTO_LLM_CONCURRENCY", "6"),
        ("SESSION2MEMORY_EMBED_CONCURRENCY", "3"),
        ("SESSION2MEMORY_BIN", "/opt/bin/session2memory"),
        ("SESSION2MEMORY_USE_PYTHON", "1"),
    ]:
        assert f"<key>{key}</key>\n    <string>{val}</string>" in res.stdout
