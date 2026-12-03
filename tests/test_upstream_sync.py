# -*- coding: utf-8 -*-
"""Tests for gated upstream synchronization, daemon scheduler, and workflow YAML."""

from __future__ import annotations

import os
from pathlib import Path
import signal
import subprocess
import sys
import time
from types import SimpleNamespace

import pytest
import yaml

from scripts import sync_upstream
from scripts import upstream_sync_daemon
from sidecar_api.config import reset_config

REPO_ROOT = Path(__file__).resolve().parent.parent


def _git(cwd: Path, *args: str) -> str:
    env = os.environ.copy()
    env.setdefault("GIT_AUTHOR_NAME", "Test Bot")
    env.setdefault("GIT_AUTHOR_EMAIL", "test@example.com")
    env.setdefault("GIT_COMMITTER_NAME", "Test Bot")
    env.setdefault("GIT_COMMITTER_EMAIL", "test@example.com")
    proc = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _create_fake_upstream_repo(tmp_path: Path, files: dict[str, str]) -> tuple[Path, str]:
    repo = tmp_path / "upstream_repo"
    repo.mkdir(parents=True, exist_ok=True)
    _git(repo, "init", "-b", "main")
    _git(repo, "config", "user.name", "Test Bot")
    _git(repo, "config", "user.email", "test@example.com")
    # Also include an unrelated src/ file that sparse checkout should NOT copy
    (repo / "src").mkdir(exist_ok=True)
    (repo / "src" / "llm.py").write_text("raise RuntimeError('must never be copied')\n", encoding="utf-8")
    dp = repo / "data_provider"
    dp.mkdir(exist_ok=True)
    for rel, content in files.items():
        (dp / rel).write_text(content, encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-m", "initial upstream commit")
    sha = _git(repo, "rev-parse", "HEAD")
    return repo, sha


def _commit_upstream_change(repo: Path, files: dict[str, str], msg: str) -> str:
    dp = repo / "data_provider"
    for rel, content in files.items():
        (dp / rel).write_text(content, encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-m", msg)
    return _git(repo, "rev-parse", "HEAD")


def _create_fake_workspace(tmp_path: Path, old_sha: str, contract_test_code: str | None = None) -> Path:
    ws = tmp_path / "sidecar_ws"
    ws.mkdir(parents=True, exist_ok=True)
    # Symlink real sidecar_api so staged data_provider imports real SidecarConfig / utils
    os.symlink(REPO_ROOT / "sidecar_api", ws / "sidecar_api")
    dp = ws / "data_provider"
    dp.mkdir()
    (dp / "__init__.py").write_text("MARKER = 'old_version'\n", encoding="utf-8")
    (ws / ".upstream_commit").write_text(f"{old_sha}\n", encoding="utf-8")
    if contract_test_code is not None:
        tests_dir = ws / "tests"
        tests_dir.mkdir()
        (tests_dir / "test_sidecar_contracts.py").write_text(contract_test_code, encoding="utf-8")
    return ws


# ======================================================================
# 1. AST Rewriter Tests
# ======================================================================

def test_ast_import_rewriter_preserves_formatting_and_docstrings(tmp_path: Path) -> None:
    dp = tmp_path / "dp"
    dp.mkdir()
    sample = (
        '"""Docstring mentioning src.data.stock_mapping must stay intact."""\n'
        "from src.config import get_config\n"
        "from src.core.stock_execution_context import (\n"
        "    get_current_stock_cancellation,\n"
        "    is_current_stock_cancelled,\n"
        ")\n"
        "import src.core.trading_calendar as tc\n"
        "import src.config\n"
        "\n"
        "def helper():\n"
        "    from src.config import get_config as _gc\n"
        "    return src.config.get_config(), _gc(), tc\n"
    )
    f = dp / "sample.py"
    f.write_text(sample, encoding="utf-8")

    modified = sync_upstream.rewrite_data_provider_imports(dp)
    assert modified == ["sample.py"]

    rewritten = f.read_text(encoding="utf-8")
    assert '"""Docstring mentioning src.data.stock_mapping must stay intact."""' in rewritten
    assert "from sidecar_api.config import get_config" in rewritten
    assert "from sidecar_api.utils import (\n    get_current_stock_cancellation," in rewritten
    assert "import sidecar_api.utils as tc" in rewritten
    assert "import sidecar_api.config\n" in rewritten
    assert "    from sidecar_api.config import get_config as _gc" in rewritten
    assert "return sidecar_api.config.get_config(), _gc(), tc" in rewritten


# ======================================================================
# 2. End-to-End Gated Sync (No-op, Dry-Run, Happy Path, Backups, Reload)
# ======================================================================

def test_sync_noop_dry_run_apply_backup_pruning_and_reload(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    upstream_files = {
        "__init__.py": (
            "from src.config import get_config\n"
            "from src.utils.mini_racer_guard import ensure_mini_racer_thread_safety\n"
            "ensure_mini_racer_thread_safety()\n"
            "VERSION = 'v2'\n"
            "def read_cfg():\n"
            "    return get_config()\n"
        )
    }
    upstream_repo, sha1 = _create_fake_upstream_repo(tmp_path, upstream_files)
    contract_code = (
        "import data_provider\n"
        "def test_contract():\n"
        "    assert data_provider.VERSION == 'v2'\n"
        "    assert data_provider.read_cfg().unknown_future_field is None\n"
    )
    ws = _create_fake_workspace(tmp_path, old_sha=sha1, contract_test_code=contract_code)

    # 1. No-op when SHA matches .upstream_commit
    res_noop = sync_upstream.run_sync(
        repo_url=f"file://{upstream_repo}",
        repo_root=ws,
        python_executable=sys.executable,
    )
    assert res_noop.ok is True
    assert res_noop.changed is False
    assert "old_version" in (ws / "data_provider" / "__init__.py").read_text(encoding="utf-8")

    # Push a new upstream commit
    sha2 = _commit_upstream_change(
        upstream_repo,
        {
            "__init__.py": upstream_files["__init__.py"] + "# patched\n",
        },
        "anti-crawl fix",
    )

    # 2. Dry-run passes all 3 gates without modifying ./data_provider or .upstream_commit
    res_dry = sync_upstream.run_sync(
        dry_run=True,
        repo_url=f"file://{upstream_repo}",
        repo_root=ws,
        python_executable=sys.executable,
    )
    assert res_dry.ok is True
    assert res_dry.changed is True
    assert res_dry.dry_run is True
    assert res_dry.new_commit == sha2
    assert "old_version" in (ws / "data_provider" / "__init__.py").read_text(encoding="utf-8")
    assert (ws / ".upstream_commit").read_text(encoding="utf-8").strip() == sha1

    # 3. Pre-populate 6 stale backups to verify retention keeps only the 5 most recent
    backup_root = ws / ".backup"
    backup_root.mkdir()
    for idx in range(6):
        b = backup_root / f"old_backup_{idx}"
        b.mkdir()
        (b / "marker.txt").write_text(str(idx), encoding="utf-8")
        # Stagger mtimes deterministically
        ts = 1_700_000_000 + idx * 10
        os.utime(b, (ts, ts))

    reload_calls: list[dict] = []

    def fake_post(url, headers=None, json=None, timeout=None):
        reload_calls.append({"url": url, "headers": headers, "json": json, "timeout": timeout})
        return SimpleNamespace(status_code=200, text='{"ok": true}', json=lambda: {"ok": True})

    monkeypatch.setattr(sync_upstream.requests, "post", fake_post)

    res_apply = sync_upstream.run_sync(
        dry_run=False,
        reload_url="http://127.0.0.1:8088/internal/reload",
        internal_token="my-reload-secret",
        repo_url=f"file://{upstream_repo}",
        repo_root=ws,
        python_executable=sys.executable,
    )
    assert res_apply.ok is True
    assert res_apply.changed is True
    assert res_apply.reloaded is True
    assert res_apply.new_commit == sha2

    # Verify atomic replacement & rewritten imports & updated .upstream_commit
    new_init = (ws / "data_provider" / "__init__.py").read_text(encoding="utf-8")
    assert "from sidecar_api.config import get_config" in new_init
    assert "from sidecar_api.utils import ensure_mini_racer_thread_safety" in new_init
    assert "from src." not in new_init
    assert (ws / ".upstream_commit").read_text(encoding="utf-8").strip() == sha2

    # Verify backup created & pruned to <= 5
    remaining_backups = sorted(p.name for p in backup_root.iterdir() if p.is_dir())
    assert len(remaining_backups) == 5
    assert sha1 in remaining_backups
    assert "old_backup_0" not in remaining_backups
    assert "old_backup_1" not in remaining_backups

    # Verify reload call carried SIDECAR_INTERNAL_TOKEN
    assert len(reload_calls) == 1
    assert reload_calls[0]["url"] == "http://127.0.0.1:8088/internal/reload"
    assert reload_calls[0]["headers"]["X-Internal-Token"] == "my-reload-secret"


# ======================================================================
# 3. Security Gate Failures: Rollback Guarantee + Webhook Alerting
# ======================================================================

@pytest.mark.parametrize(
    ("case", "bad_code", "contract_code", "expected_gate"),
    [
        (
            "syntax_error",
            "def broken(:\n    pass\n",
            None,
            "gate1_py_compile",
        ),
        (
            "missing_third_party_dep",
            "import totally_missing_upstream_lib_xyz_987\n",
            None,
            "gate2_import_smoke",
        ),
        (
            "contract_regression",
            "VERSION = 'broken_contract'\n",
            "import data_provider\ndef test_contract():\n    assert data_provider.VERSION == 'expected_ok'\n",
            "gate3_contract_tests",
        ),
    ],
)
def test_sync_gate_failure_preserves_workspace_and_alerts_webhook(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    case: str,
    bad_code: str,
    contract_code: str | None,
    expected_gate: str,
) -> None:
    upstream_repo, sha_bad = _create_fake_upstream_repo(tmp_path / case, {"__init__.py": bad_code})
    ws = _create_fake_workspace(tmp_path / case, old_sha="000000000000", contract_test_code=contract_code)

    alerts: list[dict] = []

    def fake_post(url, json=None, headers=None, timeout=None):
        alerts.append({"url": url, "json": json})
        return SimpleNamespace(status_code=200, text="ok")

    monkeypatch.setattr(sync_upstream.requests, "post", fake_post)

    res = sync_upstream.run_sync(
        repo_url=f"file://{upstream_repo}",
        repo_root=ws,
        alert_webhook="https://hooks.example.invalid/sync-alert",
        python_executable=sys.executable,
    )
    assert res.ok is False
    assert res.changed is False
    assert res.failed_gate == expected_gate
    assert res.new_commit == sha_bad

    # Existing ./data_provider and .upstream_commit MUST be completely untouched
    assert (ws / "data_provider" / "__init__.py").read_text(encoding="utf-8") == "MARKER = 'old_version'\n"
    assert (ws / ".upstream_commit").read_text(encoding="utf-8").strip() == "000000000000"

    # Webhook alert must be delivered with structured diagnostics
    assert len(alerts) == 1
    assert alerts[0]["url"] == "https://hooks.example.invalid/sync-alert"
    assert alerts[0]["json"]["failed_gate"] == expected_gate
    assert alerts[0]["json"]["new_commit"] == sha_bad


# ======================================================================
# 4. Daemon Scheduler & Graceful SIGTERM Shutdown
# ======================================================================

def test_daemon_schedule_config_and_graceful_sigterm(monkeypatch: pytest.MonkeyPatch) -> None:
    reset_config()
    monkeypatch.delenv("SYNC_CRON_HOUR", raising=False)
    monkeypatch.delenv("SYNC_CRON_MINUTE", raising=False)
    assert upstream_sync_daemon._resolve_cron_schedule() == (3, 30)

    monkeypatch.setenv("SYNC_CRON_HOUR", "5")
    monkeypatch.setenv("SYNC_CRON_MINUTE", "15")
    assert upstream_sync_daemon._resolve_cron_schedule() == (5, 15)

    scheduler = upstream_sync_daemon.build_scheduler(hour=3, minute=30)
    assert str(scheduler.timezone) == "Asia/Shanghai"
    jobs = scheduler.get_jobs()
    assert len(jobs) == 1
    assert jobs[0].id == "daily_upstream_sync"
    assert jobs[0].kwargs["reload_url"] == "http://dsa-sidecar:8000/internal/reload"

    # End-to-end graceful SIGTERM test on the actual daemon process
    proc = subprocess.Popen(
        [sys.executable, str(REPO_ROOT / "scripts" / "upstream_sync_daemon.py")],
        cwd=str(REPO_ROOT),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        time.sleep(0.8)
        assert proc.poll() is None, "Daemon exited prematurely"
        proc.send_signal(signal.SIGTERM)
        ret = proc.wait(timeout=10)
        assert ret == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
    reset_config()


# ======================================================================
# 5. GitHub Actions Workflow YAML Validation
# ======================================================================

def test_github_workflow_yaml_contract() -> None:
    wf_path = REPO_ROOT / ".github" / "workflows" / "sync-upstream.yml"
    assert wf_path.is_file()
    doc = yaml.safe_load(wf_path.read_text(encoding="utf-8"))

    # YAML parses unquoted `on:` as boolean True
    triggers = doc.get("on") or doc.get(True)
    assert triggers is not None
    assert {"cron": "30 19 * * *"} in triggers["schedule"]
    assert "workflow_dispatch" in triggers

    steps = doc["jobs"]["sync"]["steps"]
    run_blocks = "\n".join(str(s.get("run", "")) for s in steps)
    assert "scripts/sync_upstream.py" in run_blocks
    assert ".upstream_commit" in run_blocks
    assert any("create-pull-request" in str(s.get("uses", "")) for s in steps)
