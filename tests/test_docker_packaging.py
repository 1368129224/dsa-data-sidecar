# -*- coding: utf-8 -*-
"""Contract tests for Dockerfile, .dockerignore, docker-compose.yml, and bind-mount sync."""

from __future__ import annotations

import errno
import os
from pathlib import Path

import pytest
import yaml

from scripts import sync_upstream

REPO_ROOT = Path(__file__).resolve().parent.parent


def test_dockerfile_contract() -> None:
    content = (REPO_ROOT / "Dockerfile").read_text(encoding="utf-8")
    assert "FROM python:3.11-slim" in content
    assert "TZ=Asia/Shanghai" in content
    assert "PYTHONUTF8=1" in content
    assert "PYTHONDONTWRITEBYTECODE=1" in content
    for pkg in ("git", "ca-certificates", "curl", "tzdata"):
        assert pkg in content
    assert "rm -rf /var/lib/apt/lists/*" in content
    # Layer caching: COPY requirements.txt & pip install must appear before copying app code
    req_pos = content.index("COPY requirements.txt")
    pip_pos = content.index("pip install")
    app_pos = content.index("COPY --chown=sidecar:sidecar sidecar_api")
    assert req_pos < pip_pos < app_pos
    # Non-root user 1000:1000 with writable paths
    assert "groupadd -g 1000 sidecar" in content
    assert "useradd -m -u 1000 -g 1000" in content
    assert "USER sidecar" in content
    for path in ("/app/data_provider", "/app/.backup", "/app/logs", "/app/.upstream_commit"):
        assert path in content


def test_dockerignore_excludes_local_secrets_and_caches() -> None:
    lines = [
        line.strip()
        for line in (REPO_ROOT / ".dockerignore").read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.strip().startswith("#")
    ]
    for pattern in (".git", ".venv", "__pycache__", ".env", ".backup", "logs"):
        assert pattern in lines
    assert "!.env.example" in lines
    assert ".upstream_commit" not in lines


def test_docker_compose_contract() -> None:
    doc = yaml.safe_load((REPO_ROOT / "docker-compose.yml").read_text(encoding="utf-8"))
    services = doc["services"]
    assert set(services.keys()) == {"dsa-sidecar", "dsa-sync-daemon"}

    sidecar = services["dsa-sidecar"]
    daemon = services["dsa-sync-daemon"]

    # Shared image and exact 4 persistence volumes (never mounting .env as a volume)
    assert sidecar["image"] == daemon["image"]
    expected_volumes = [
        "./data_provider:/app/data_provider",
        "./.upstream_commit:/app/.upstream_commit",
        "./.backup:/app/.backup",
        "./logs:/app/logs",
    ]
    assert sidecar["volumes"] == expected_volumes
    assert daemon["volumes"] == expected_volumes
    for svc in (sidecar, daemon):
        assert ".env" in svc["env_file"]
        assert all(".env" not in v for v in svc["volumes"])

    # Sidecar command, loopback-only port binding, and /health healthcheck
    cmd_str = " ".join(str(x) for x in sidecar["command"])
    assert "uvicorn sidecar_api.main:app --host 0.0.0.0 --port 8000 --workers 1" == cmd_str
    assert sidecar["ports"] == ["127.0.0.1:18080:8000"]
    hc_test = " ".join(sidecar["healthcheck"]["test"])
    assert "/health" in hc_test

    # Sync daemon waits for healthy sidecar and calls upstream_sync_daemon.py
    assert daemon["depends_on"]["dsa-sidecar"]["condition"] == "service_healthy"
    assert daemon["command"] == ["python", "scripts/upstream_sync_daemon.py"]
    assert daemon["environment"]["SYNC_RELOAD_URL"] == "http://dsa-sidecar:8000/internal/reload"


def test_sync_upstream_handles_docker_bind_mount_ebusy(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """When /app/data_provider or /app/.upstream_commit is a Docker bind mount (EBUSY), sync still succeeds."""
    ws = tmp_path / "ws"
    ws.mkdir()
    dp = ws / "data_provider"
    dp.mkdir()
    (dp / "old_only.py").write_text("X = 1\n", encoding="utf-8")
    (dp / "__init__.py").write_text("VER = 'old'\n", encoding="utf-8")
    (ws / ".upstream_commit").write_text("oldsha111\n", encoding="utf-8")

    staged = tmp_path / "staged_dp"
    staged.mkdir()
    (staged / "__init__.py").write_text("VER = 'new'\n", encoding="utf-8")
    (staged / "added.py").write_text("Y = 2\n", encoding="utf-8")

    orig_rename = os.rename
    orig_replace = os.replace

    def fake_rename(src, dst):
        if Path(src) == dp:
            raise OSError(errno.EBUSY, "Device or resource busy")
        return orig_rename(src, dst)

    def fake_replace(src, dst):
        if Path(dst) == ws / ".upstream_commit":
            raise OSError(errno.EBUSY, "Device or resource busy")
        return orig_replace(src, dst)

    monkeypatch.setattr(sync_upstream.os, "rename", fake_rename)
    monkeypatch.setattr(sync_upstream.os, "replace", fake_replace)

    backup_dir = sync_upstream.atomic_replace_data_provider(staged, ws, "oldsha111")
    sync_upstream.write_local_commit_atomic(ws, "newsha222")

    assert (dp / "__init__.py").read_text(encoding="utf-8") == "VER = 'new'\n"
    assert (dp / "added.py").read_text(encoding="utf-8") == "Y = 2\n"
    assert not (dp / "old_only.py").exists()
    assert (backup_dir / "old_only.py").exists()
    assert (ws / ".upstream_commit").read_text(encoding="utf-8").strip() == "newsha222"
