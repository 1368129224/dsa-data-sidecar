# -*- coding: utf-8 -*-
"""Unit tests for scripts/sync_upstream.py AST import rewriter and syntax gate."""

from __future__ import annotations

import importlib.util
import logging
import os
from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace

import pytest

from scripts import sync_upstream

REPO_ROOT = Path(__file__).resolve().parent.parent


def _git(cwd: Path, *args: str) -> str:
    env = os.environ.copy()
    env.setdefault("GIT_AUTHOR_NAME", "Sync Tester")
    env.setdefault("GIT_AUTHOR_EMAIL", "sync-tester@example.com")
    env.setdefault("GIT_COMMITTER_NAME", "Sync Tester")
    env.setdefault("GIT_COMMITTER_EMAIL", "sync-tester@example.com")
    proc = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def test_rewriter_decouples_src_config_and_unknown_flag_never_raises(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Upstream patch accessing an unknown config attribute rewrites cleanly and returns None."""
    staged_dp = tmp_path / "data_provider"
    staged_dp.mkdir()

    upstream_patch = staged_dp / "new_upstream_fetcher.py"
    upstream_patch.write_text(
        "from src.config import get_config\n"
        "\n"
        "def check_future_flag():\n"
        "    cfg = get_config()\n"
        "    return cfg.some_new_upstream_flag\n",
        encoding="utf-8",
    )

    modified = sync_upstream.rewrite_data_provider_imports(staged_dp)
    assert modified == ["new_upstream_fetcher.py"]

    rewritten_src = upstream_patch.read_text(encoding="utf-8")
    assert "from sidecar_api.config import get_config" in rewritten_src
    assert "from src.config" not in rewritten_src

    # Dynamically import and execute the rewritten module; must return None with WARNING, never AttributeError
    spec = importlib.util.spec_from_file_location("mock_rewritten_fetcher", upstream_patch)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)

    with caplog.at_level(logging.WARNING, logger="sidecar_api.config"):
        result = mod.check_future_flag()

    assert result is None
    assert any("some_new_upstream_flag" in rec.message for rec in caplog.records)


def test_syntax_error_upstream_patch_blocked_and_data_provider_preserved(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """An upstream patch with invalid syntax is rejected by Gate 1 and leaves ./data_provider untouched."""
    # 1. Create a local upstream git repo with a broken syntax patch in data_provider/
    upstream_repo = tmp_path / "broken_upstream"
    upstream_repo.mkdir()
    _git(upstream_repo, "init", "-b", "main")
    _git(upstream_repo, "config", "user.name", "Sync Tester")
    _git(upstream_repo, "config", "user.email", "sync-tester@example.com")
    up_dp = upstream_repo / "data_provider"
    up_dp.mkdir()
    (up_dp / "__init__.py").write_text("from src.config import get_config\n", encoding="utf-8")
    (up_dp / "broken_fetcher.py").write_text(
        "from src.config import get_config\n"
        "def bad_syntax(:\n"
        "    return get_config().tushare_token\n",
        encoding="utf-8",
    )
    _git(upstream_repo, "add", "-A")
    _git(upstream_repo, "commit", "-m", "introduce syntax error in fetcher")

    # 2. Create an isolated sidecar workspace with a known-good data_provider/
    ws = tmp_path / "workspace"
    ws.mkdir()
    os.symlink(REPO_ROOT / "sidecar_api", ws / "sidecar_api")
    local_dp = ws / "data_provider"
    local_dp.mkdir()
    good_init = "HEALTHY = True\n"
    good_fetcher = "VALUE = 42\n"
    (local_dp / "__init__.py").write_text(good_init, encoding="utf-8")
    (local_dp / "healthy_fetcher.py").write_text(good_fetcher, encoding="utf-8")
    (ws / ".upstream_commit").write_text("known_good_sha_123456\n", encoding="utf-8")

    webhook_payloads: list[dict] = []

    def fake_post(url, json=None, headers=None, timeout=None):
        webhook_payloads.append({"url": url, "json": json})
        return SimpleNamespace(status_code=200, text="ok")

    monkeypatch.setattr(sync_upstream.requests, "post", fake_post)

    # 3. Execute gated sync -> Gate 1 (py_compile) must reject it
    res = sync_upstream.run_sync(
        repo_url=f"file://{upstream_repo}",
        repo_root=ws,
        alert_webhook="https://alerts.example.invalid/webhook",
        python_executable=sys.executable,
    )

    assert res.ok is False
    assert res.changed is False
    assert res.failed_gate == "gate1_py_compile"

    # Original data_provider/ and .upstream_commit must be 100% intact
    assert sorted(p.name for p in local_dp.glob("*.py")) == ["__init__.py", "healthy_fetcher.py"]
    assert (local_dp / "__init__.py").read_text(encoding="utf-8") == good_init
    assert (local_dp / "healthy_fetcher.py").read_text(encoding="utf-8") == good_fetcher
    assert (ws / ".upstream_commit").read_text(encoding="utf-8").strip() == "known_good_sha_123456"
    assert len(webhook_payloads) == 1
    assert webhook_payloads[0]["json"]["failed_gate"] == "gate1_py_compile"
