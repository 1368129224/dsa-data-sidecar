#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Gated upstream synchronization tool for ``daily_stock_analysis/data_provider``.

Workflow:
1. Sparse shallow clone (``git clone --depth 1 --filter=blob:none --sparse``) of
   upstream ``data_provider/`` into an isolated temporary directory.
2. Compare latest upstream commit SHA against local ``.upstream_commit`` (unless
   ``--force`` is set).
3. Rewrite all ``src.*`` imports in the staged ``data_provider/*.py`` to
   ``sidecar_api.config`` / ``sidecar_api.utils`` using AST-guided spans.
4. Execute three isolated subprocess security gates with staging first in
   ``PYTHONPATH``:
   - Gate 1: ``py_compile`` across all staged ``data_provider/*.py``
   - Gate 2: ``python3 -c "import data_provider"`` smoke check
   - Gate 3: ``pytest tests/test_sidecar_contracts.py`` (when present)
5. On full pass (and not ``--dry-run``): back up current ``./data_provider`` to
   ``.backup/<old_sha>`` (retaining the latest 5 backups), atomically replace
   ``./data_provider``, update ``.upstream_commit``, and optionally invoke
   ``POST <reload_url>`` with ``SIDECAR_INTERNAL_TOKEN``.
6. On any failure: never touch ``./data_provider`` or ``.upstream_commit``, log
   detailed diagnostics, and send a JSON alert to ``SYNC_ALERT_WEBHOOK`` if set.
"""

from __future__ import annotations

import argparse
import ast
from dataclasses import dataclass, field
from datetime import datetime, timezone
import errno
import logging
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any, Optional

import requests

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from sidecar_api.config import get_config  # noqa: E402

logger = logging.getLogger("sync_upstream")

MAX_BACKUPS = 5
GATE_TIMEOUT_SECONDS = 180
CLONE_TIMEOUT_SECONDS = 180


@dataclass
class SyncResult:
    """Outcome summary returned by :func:`run_sync`."""

    ok: bool
    changed: bool
    dry_run: bool = False
    old_commit: Optional[str] = None
    new_commit: Optional[str] = None
    rewritten_files: list[str] = field(default_factory=list)
    backup_path: Optional[str] = None
    reloaded: bool = False
    failed_gate: Optional[str] = None
    error: Optional[str] = None


# ======================================================================
# 1. AST-Guided ``src.*`` Import Rewriter
# ======================================================================

def _target_sidecar_module(src_module: str) -> str:
    """Map an upstream ``src.*`` module path to ``sidecar_api.config`` or ``sidecar_api.utils``."""
    if src_module == "src.config" or src_module.startswith("src.config."):
        return "sidecar_api.config"
    return "sidecar_api.utils"


def _rewrite_single_file_source(source: str, filename: str) -> tuple[str, int]:
    """Rewrite all ``src`` / ``src.*`` imports in Python ``source`` using AST spans.

    Preserves indentation, multiline parenthesized imports, aliases, and comments,
    while never touching docstrings or string literals. If the upstream file has
    invalid Python syntax, leaves it intact so Gate 1 (``py_compile``) reports
    the authoritative compilation failure.
    """
    try:
        tree = ast.parse(source, filename=filename)
    except SyntaxError as exc:
        logger.warning("[rewrite] Skipping AST rewrite for %s due to SyntaxError (%s); deferring to Gate 1 py_compile", filename, exc)
        return source, 0
    lines = source.splitlines(keepends=True)

    edits: list[tuple[int, int, str]] = []  # (start_line_0, end_line_0_excl, replacement)
    bare_module_renames: dict[str, str] = {}

    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom):
            mod = node.module or ""
            if node.level == 0 and (mod == "src" or mod.startswith("src.")):
                target_mod = _target_sidecar_module(mod)
                start_idx = node.lineno - 1
                end_idx = (node.end_lineno or node.lineno)
                segment = "".join(lines[start_idx:end_idx])
                replaced = re.sub(
                    r"\bfrom\s+" + re.escape(mod) + r"\s+import\b",
                    f"from {target_mod} import",
                    segment,
                    count=1,
                )
                edits.append((start_idx, end_idx, replaced))
        elif isinstance(node, ast.Import):
            has_src = any(a.name == "src" or a.name.startswith("src.") for a in node.names)
            if not has_src:
                continue
            start_idx = node.lineno - 1
            end_idx = (node.end_lineno or node.lineno)
            indent = re.match(r"^(\s*)", lines[start_idx]).group(1) if start_idx < len(lines) else ""
            rebuilt_parts: list[str] = []
            for alias in node.names:
                if alias.name == "src" or alias.name.startswith("src."):
                    target_mod = _target_sidecar_module(alias.name)
                    if alias.asname:
                        rebuilt_parts.append(f"{target_mod} as {alias.asname}")
                    else:
                        rebuilt_parts.append(target_mod)
                        bare_module_renames[alias.name] = target_mod
                else:
                    part = f"{alias.name} as {alias.asname}" if alias.asname else alias.name
                    rebuilt_parts.append(part)
            newline = "\n" if lines[end_idx - 1].endswith("\n") else ""
            edits.append((start_idx, end_idx, f"{indent}import {', '.join(rebuilt_parts)}{newline}"))

    if not edits:
        return source, 0

    # Apply edits from bottom to top so earlier line indices remain valid
    edits.sort(key=lambda item: (item[0], item[1]), reverse=True)
    for start_idx, end_idx, replacement in edits:
        lines[start_idx:end_idx] = [replacement]

    rewritten = "".join(lines)

    # Update bare dotted references (e.g. ``src.config.get_config()`` -> ``sidecar_api.config.get_config()``)
    for old_mod, new_mod in sorted(bare_module_renames.items(), key=lambda kv: len(kv[0]), reverse=True):
        rewritten = re.sub(r"\b" + re.escape(old_mod) + r"\.", f"{new_mod}.", rewritten)

    # Post-rewrite AST audit: guarantee zero ``src.*`` imports remain
    check_tree = ast.parse(rewritten, filename=filename)
    leftovers: list[str] = []
    for node in ast.walk(check_tree):
        if isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
            if node.module == "src" or node.module.startswith("src."):
                leftovers.append(f"L{node.lineno}: from {node.module} import ...")
        elif isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name == "src" or alias.name.startswith("src."):
                    leftovers.append(f"L{node.lineno}: import {alias.name}")
    if leftovers:
        raise RuntimeError(f"Unrewritten src imports remain in {filename}: {leftovers}")

    return rewritten, len(edits)


def rewrite_data_provider_imports(dp_dir: Path) -> list[str]:
    """Rewrite all ``src.*`` imports in ``dp_dir/*.py`` in place.

    Returns the sorted list of filenames that were modified.
    """
    modified: list[str] = []
    for py_file in sorted(dp_dir.glob("*.py")):
        original = py_file.read_text(encoding="utf-8")
        rewritten, count = _rewrite_single_file_source(original, str(py_file))
        if count > 0 and rewritten != original:
            py_file.write_text(rewritten, encoding="utf-8")
            modified.append(py_file.name)
            logger.info("[rewrite] %s: rewrote %d src.* import(s)", py_file.name, count)
    return modified


# ======================================================================
# 2. Sparse Upstream Clone & Commit Tracking
# ======================================================================

def read_local_commit(repo_root: Path) -> Optional[str]:
    commit_file = repo_root / ".upstream_commit"
    if not commit_file.exists():
        return None
    text = commit_file.read_text(encoding="utf-8").strip()
    return text or None


def write_local_commit_atomic(repo_root: Path, commit_sha: str) -> None:
    commit_file = repo_root / ".upstream_commit"
    content = f"{commit_sha.strip()}\n"
    tmp_file = repo_root / f".upstream_commit.tmp.{os.getpid()}.{time.time_ns()}"
    tmp_file.write_text(content, encoding="utf-8")
    try:
        os.replace(tmp_file, commit_file)
    except OSError as exc:
        if exc.errno not in (errno.EBUSY, errno.EXDEV):
            tmp_file.unlink(missing_ok=True)
            raise
        # Single-file Docker bind mounts cannot be replaced via rename; update in-place safely
        tmp_file.unlink(missing_ok=True)
        with open(commit_file, "w", encoding="utf-8") as fh:
            fh.write(content)
            fh.flush()
            os.fsync(fh.fileno())


def sparse_clone_data_provider(repo_url: str, clone_dir: Path) -> tuple[Path, str]:
    """Shallow sparse-clone only ``data_provider/`` from ``repo_url`` into ``clone_dir``."""
    clone_cmd = [
        "git",
        "clone",
        "--depth",
        "1",
        "--filter=blob:none",
        "--sparse",
        repo_url,
        str(clone_dir),
    ]
    proc = subprocess.run(
        clone_cmd,
        capture_output=True,
        text=True,
        timeout=CLONE_TIMEOUT_SECONDS,
    )
    if proc.returncode != 0:
        # Some minimal local/custom git servers disallow --filter=blob:none; retry without filter
        if clone_dir.exists():
            shutil.rmtree(clone_dir, ignore_errors=True)
        fallback_cmd = ["git", "clone", "--depth", "1", "--sparse", repo_url, str(clone_dir)]
        proc_fb = subprocess.run(
            fallback_cmd,
            capture_output=True,
            text=True,
            timeout=CLONE_TIMEOUT_SECONDS,
        )
        if proc_fb.returncode != 0:
            raise RuntimeError(
                f"git clone failed (rc={proc_fb.returncode}): "
                f"{(proc_fb.stderr or proc.stderr or proc_fb.stdout).strip()}"
            )

    sparse_proc = subprocess.run(
        ["git", "-C", str(clone_dir), "sparse-checkout", "set", "data_provider"],
        capture_output=True,
        text=True,
        timeout=CLONE_TIMEOUT_SECONDS,
    )
    if sparse_proc.returncode != 0:
        raise RuntimeError(
            f"git sparse-checkout set data_provider failed (rc={sparse_proc.returncode}): "
            f"{(sparse_proc.stderr or sparse_proc.stdout).strip()}"
        )

    sha_proc = subprocess.run(
        ["git", "-C", str(clone_dir), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        timeout=30,
    )
    if sha_proc.returncode != 0:
        raise RuntimeError(f"git rev-parse HEAD failed: {(sha_proc.stderr or sha_proc.stdout).strip()}")

    upstream_sha = sha_proc.stdout.strip()
    dp_src = clone_dir / "data_provider"
    if not dp_src.is_dir() or not list(dp_src.glob("*.py")):
        raise RuntimeError(f"Cloned upstream repository contains no data_provider/*.py at {dp_src}")

    return dp_src, upstream_sha


# ======================================================================
# 3. Three Isolated Security Gates
# ======================================================================

def _build_isolated_env(staging_dir: Path, repo_root: Path) -> dict[str, str]:
    env = os.environ.copy()
    existing = env.get("PYTHONPATH", "")
    parts = [str(staging_dir), str(repo_root)]
    if existing:
        parts.append(existing)
    env["PYTHONPATH"] = os.pathsep.join(parts)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    return env


def run_security_gates(
    staging_dir: Path,
    repo_root: Path,
    *,
    python_executable: Optional[str] = None,
) -> tuple[bool, Optional[str], Optional[str]]:
    """Run all three security gates in isolated subprocesses with ``staging_dir`` first in ``PYTHONPATH``.

    Returns:
        ``(passed, failed_gate_name, error_detail)``
    """
    py_exe = python_executable or sys.executable
    env = _build_isolated_env(staging_dir, repo_root)
    staged_dp = staging_dir / "data_provider"
    py_files = sorted(str(p) for p in staged_dp.glob("*.py"))

    if not py_files:
        return False, "gate1_py_compile", "No Python files found in staged data_provider/"

    # Gate 1: py_compile across all staged data_provider/*.py
    logger.info("[gate 1/3] Running py_compile on %d file(s)...", len(py_files))
    g1 = subprocess.run(
        [py_exe, "-m", "py_compile", *py_files],
        cwd=str(staging_dir),
        env=env,
        capture_output=True,
        text=True,
        timeout=GATE_TIMEOUT_SECONDS,
    )
    if g1.returncode != 0:
        detail = (g1.stderr or g1.stdout or f"exit code {g1.returncode}").strip()
        logger.error("[gate 1/3 FAILED] py_compile error:\n%s", detail)
        return False, "gate1_py_compile", detail
    logger.info("[gate 1/3 PASSED] py_compile succeeded")

    # Gate 2: import smoke test (verify staged data_provider is imported and all deps resolve)
    logger.info("[gate 2/3] Running import data_provider smoke test in isolated staging...")
    smoke_code = (
        "import os, data_provider; "
        f"expected = os.path.realpath({str(staging_dir)!r}); "
        "actual = os.path.realpath(data_provider.__file__); "
        "assert actual.startswith(expected), f'Imported wrong data_provider: {actual}'; "
        "print('SMOKE_OK:', actual)"
    )
    g2 = subprocess.run(
        [py_exe, "-c", smoke_code],
        cwd=str(staging_dir),
        env=env,
        capture_output=True,
        text=True,
        timeout=GATE_TIMEOUT_SECONDS,
    )
    if g2.returncode != 0:
        detail = (g2.stderr or g2.stdout or f"exit code {g2.returncode}").strip()
        logger.error("[gate 2/3 FAILED] import smoke error:\n%s", detail)
        return False, "gate2_import_smoke", detail
    logger.info("[gate 2/3 PASSED] %s", g2.stdout.strip())

    # Gate 3: contract regression tests if tests/test_sidecar_contracts.py exists
    contract_test = repo_root / "tests" / "test_sidecar_contracts.py"
    if contract_test.is_file():
        logger.info("[gate 3/3] Running pytest contract tests: %s", contract_test)
        # Write a staging-scoped pytest.ini so staging_dir ALWAYS precedes repo_root on sys.path
        staging_ini = staging_dir / "pytest.ini"
        staging_ini.write_text(
            f"[pytest]\npythonpath = {staging_dir} {repo_root}\n",
            encoding="utf-8",
        )
        g3 = subprocess.run(
            [py_exe, "-m", "pytest", "-q", "-c", str(staging_ini), str(contract_test)],
            cwd=str(staging_dir),
            env=env,
            capture_output=True,
            text=True,
            timeout=GATE_TIMEOUT_SECONDS,
        )
        if g3.returncode != 0:
            detail = (g3.stdout + "\n" + g3.stderr).strip() or f"exit code {g3.returncode}"
            logger.error("[gate 3/3 FAILED] contract tests failed:\n%s", detail)
            return False, "gate3_contract_tests", detail
        logger.info("[gate 3/3 PASSED] Contract regression tests passed")
    else:
        logger.info("[gate 3/3 SKIPPED] %s not found", contract_test)

    return True, None, None


# ======================================================================
# 4. Atomic Swap, Backup Retention (Last 5), Reload & Alert Webhook
# ======================================================================

def prune_old_backups(backup_root: Path, keep: int = MAX_BACKUPS) -> list[Path]:
    """Keep only the ``keep`` most recent backup directories under ``backup_root``."""
    if not backup_root.is_dir():
        return []
    entries = [p for p in backup_root.iterdir() if p.is_dir()]
    entries.sort(key=lambda p: (p.stat().st_mtime_ns, p.name), reverse=True)
    removed: list[Path] = []
    for old_dir in entries[keep:]:
        shutil.rmtree(old_dir, ignore_errors=True)
        removed.append(old_dir)
        logger.info("[backup] Pruned old backup: %s", old_dir.name)
    return removed


def _sync_directory_in_place(src_dir: Path, dst_dir: Path) -> None:
    """Replace contents inside a bind-mounted directory without renaming the mountpoint."""
    dst_dir.mkdir(parents=True, exist_ok=True)
    src_names = {p.name for p in src_dir.iterdir()}

    # Remove stale entries (excluding __pycache__ which may be regenerated)
    for existing in list(dst_dir.iterdir()):
        if existing.name not in src_names:
            if existing.is_dir():
                shutil.rmtree(existing)
            else:
                existing.unlink()

    # Copy/replace updated entries atomically per-file inside the mountpoint
    for item in src_dir.iterdir():
        dest_item = dst_dir / item.name
        if item.is_dir():
            if dest_item.exists():
                shutil.rmtree(dest_item)
            shutil.copytree(item, dest_item)
        else:
            tmp_item = dst_dir / f".{item.name}.tmp.{os.getpid()}.{time.time_ns()}"
            shutil.copy2(item, tmp_item)
            os.replace(tmp_item, dest_item)


def atomic_replace_data_provider(
    staged_dp: Path,
    repo_root: Path,
    old_commit: Optional[str],
    *,
    max_backups: int = MAX_BACKUPS,
) -> Path:
    """Back up ``./data_provider`` to ``.backup/<old_sha>`` and atomically swap in ``staged_dp``.

    Uses same-filesystem ``os.rename`` by default, and transparently falls back
    to an in-place mountpoint sync (with full backup rollback on failure) when
    ``./data_provider`` is a Docker bind mount that returns ``EBUSY``/``EXDEV``.
    """
    target_dp = repo_root / "data_provider"
    backup_root = repo_root / ".backup"
    backup_root.mkdir(parents=True, exist_ok=True)

    backup_label = (old_commit or "unknown").strip()[:40] or "unknown"
    backup_dir = backup_root / backup_label
    if backup_dir.exists():
        backup_dir = backup_root / f"{backup_label}_{int(time.time())}_{time.time_ns() % 100000}"

    # Stage a same-filesystem sibling copy so os.rename never crosses mount boundaries
    sibling_new = repo_root / f".data_provider.new.{os.getpid()}.{time.time_ns()}"
    shutil.copytree(staged_dp, sibling_new)

    backed_up = False
    try:
        if target_dp.exists():
            os.rename(target_dp, backup_dir)
            backed_up = True
        os.rename(sibling_new, target_dp)
    except OSError as exc:
        if exc.errno in (errno.EBUSY, errno.EXDEV) and not backed_up and target_dp.is_dir():
            # Docker bind mountpoint cannot be renamed; back up by copy and sync in-place
            logger.info("[sync] Detected bind-mounted data_provider (%s); syncing in-place", exc.strerror)
            shutil.copytree(target_dp, backup_dir)
            try:
                _sync_directory_in_place(sibling_new, target_dp)
            except Exception:
                _sync_directory_in_place(backup_dir, target_dp)
                raise
            finally:
                shutil.rmtree(sibling_new, ignore_errors=True)
        else:
            if sibling_new.exists():
                shutil.rmtree(sibling_new, ignore_errors=True)
            if backed_up and not target_dp.exists() and backup_dir.exists():
                os.rename(backup_dir, target_dp)
            raise
    except Exception:
        if sibling_new.exists():
            shutil.rmtree(sibling_new, ignore_errors=True)
        if backed_up and not target_dp.exists() and backup_dir.exists():
            os.rename(backup_dir, target_dp)
        raise

    prune_old_backups(backup_root, keep=max_backups)
    return backup_dir


def trigger_sidecar_reload(reload_url: str, token: Optional[str], *, timeout: float = 30.0) -> None:
    """Call ``POST <reload_url>`` with ``X-Internal-Token`` header to trigger hot reload."""
    headers: dict[str, str] = {}
    if token and token.strip():
        headers["X-Internal-Token"] = token.strip()
    resp = requests.post(reload_url, headers=headers, timeout=timeout)
    if resp.status_code >= 400:
        raise RuntimeError(f"Reload endpoint returned HTTP {resp.status_code}: {resp.text[:500]}")
    try:
        payload = resp.json()
        if isinstance(payload, dict) and payload.get("ok") is False:
            raise RuntimeError(f"Reload endpoint returned ok=False: {payload}")
    except ValueError:
        pass
    logger.info("[reload] Triggered sidecar hot reload successfully via %s", reload_url)


def send_alert_webhook(
    webhook_url: Optional[str],
    *,
    repo_url: str,
    old_commit: Optional[str],
    new_commit: Optional[str],
    failed_gate: Optional[str],
    error: str,
) -> bool:
    """Send a structured JSON failure alert to ``SYNC_ALERT_WEBHOOK`` when configured."""
    url = (webhook_url or "").strip()
    if not url:
        return False
    payload: dict[str, Any] = {
        "event": "upstream_sync_failed",
        "status": "failed",
        "service": "dsa-data-sidecar",
        "upstream_repo": repo_url,
        "old_commit": old_commit,
        "new_commit": new_commit,
        "failed_gate": failed_gate,
        "error": error[:2000],
        "timestamp": datetime.now(timezone.utc).isoformat(),
    }
    try:
        resp = requests.post(url, json=payload, timeout=10.0)
        logger.warning("[alert] Sent failure webhook to %s (HTTP %d)", url, resp.status_code)
        return resp.status_code < 400
    except Exception as exc:
        logger.error("[alert] Failed to send alert webhook to %s: %s", url, exc)
        return False


# ======================================================================
# 5. Main Sync Orchestrator & CLI
# ======================================================================

def run_sync(
    *,
    dry_run: bool = False,
    force: bool = False,
    reload_url: Optional[str] = None,
    repo_url: Optional[str] = None,
    repo_root: Optional[Path] = None,
    alert_webhook: Optional[str] = None,
    internal_token: Optional[str] = None,
    python_executable: Optional[str] = None,
) -> SyncResult:
    """Execute the complete gated upstream sync workflow."""
    cfg = get_config()
    root = (repo_root or REPO_ROOT).resolve()
    upstream_url = (repo_url or cfg.upstream_repo_url).strip()
    webhook = alert_webhook if alert_webhook is not None else cfg.sync_alert_webhook
    token = internal_token if internal_token is not None else cfg.sidecar_internal_token
    old_commit = read_local_commit(root)

    new_commit: Optional[str] = None
    with tempfile.TemporaryDirectory(prefix="dsa-sync-") as tmp_str:
        tmp_path = Path(tmp_str)
        clone_dir = tmp_path / "upstream_clone"
        staging_dir = tmp_path / "staging"
        staging_dir.mkdir(parents=True, exist_ok=True)

        # Step 1: Sparse clone upstream data_provider/
        try:
            logger.info("[sync] Sparse-cloning data_provider/ from %s ...", upstream_url)
            cloned_dp, new_commit = sparse_clone_data_provider(upstream_url, clone_dir)
        except Exception as exc:
            msg = str(exc)
            logger.error("[sync FAILED] Upstream clone failed: %s", msg)
            send_alert_webhook(
                webhook,
                repo_url=upstream_url,
                old_commit=old_commit,
                new_commit=new_commit,
                failed_gate="git_clone",
                error=msg,
            )
            return SyncResult(
                ok=False,
                changed=False,
                dry_run=dry_run,
                old_commit=old_commit,
                new_commit=new_commit,
                failed_gate="git_clone",
                error=msg,
            )

        # Step 2: Check commit diff
        if not force and old_commit and new_commit == old_commit:
            logger.info("[sync] No upstream changes detected (commit=%s)", new_commit)
            return SyncResult(
                ok=True,
                changed=False,
                dry_run=dry_run,
                old_commit=old_commit,
                new_commit=new_commit,
            )

        logger.info(
            "[sync] Upstream update detected: %s -> %s (force=%s, dry_run=%s)",
            old_commit or "<none>",
            new_commit,
            force,
            dry_run,
        )

        # Step 3: Stage workspace copy & rewrite src.* imports
        staged_dp = staging_dir / "data_provider"
        shutil.copytree(cloned_dp, staged_dp)
        try:
            rewritten_files = rewrite_data_provider_imports(staged_dp)
        except Exception as exc:
            msg = str(exc)
            logger.error("[sync FAILED] Import rewrite failed: %s", msg)
            send_alert_webhook(
                webhook,
                repo_url=upstream_url,
                old_commit=old_commit,
                new_commit=new_commit,
                failed_gate="import_rewrite",
                error=msg,
            )
            return SyncResult(
                ok=False,
                changed=False,
                dry_run=dry_run,
                old_commit=old_commit,
                new_commit=new_commit,
                failed_gate="import_rewrite",
                error=msg,
            )

        # Step 4: Run three security gates in isolated staging subprocesses
        passed, failed_gate, gate_error = run_security_gates(
            staging_dir,
            root,
            python_executable=python_executable,
        )
        if not passed:
            err_text = gate_error or "security gate failed"
            logger.error(
                "[sync ABORTED] Gate '%s' failed; ./data_provider was NOT modified.",
                failed_gate,
            )
            send_alert_webhook(
                webhook,
                repo_url=upstream_url,
                old_commit=old_commit,
                new_commit=new_commit,
                failed_gate=failed_gate,
                error=err_text,
            )
            return SyncResult(
                ok=False,
                changed=False,
                dry_run=dry_run,
                old_commit=old_commit,
                new_commit=new_commit,
                rewritten_files=rewritten_files,
                failed_gate=failed_gate,
                error=err_text,
            )

        # Dry-run exits cleanly without modifying workspace
        if dry_run:
            logger.info(
                "[sync DRY-RUN PASSED] All gates passed for commit %s (%d files rewritten); no files modified.",
                new_commit,
                len(rewritten_files),
            )
            return SyncResult(
                ok=True,
                changed=True,
                dry_run=True,
                old_commit=old_commit,
                new_commit=new_commit,
                rewritten_files=rewritten_files,
            )

        # Step 5: Atomic backup, swap, and .upstream_commit update
        try:
            backup_dir = atomic_replace_data_provider(staged_dp, root, old_commit)
            write_local_commit_atomic(root, new_commit)
            logger.info(
                "[sync APPLIED] Updated ./data_provider to %s (backup=%s)",
                new_commit,
                backup_dir,
            )
        except Exception as exc:
            msg = str(exc)
            logger.error("[sync FAILED] Atomic replacement failed: %s", msg)
            send_alert_webhook(
                webhook,
                repo_url=upstream_url,
                old_commit=old_commit,
                new_commit=new_commit,
                failed_gate="atomic_replace",
                error=msg,
            )
            return SyncResult(
                ok=False,
                changed=False,
                dry_run=False,
                old_commit=old_commit,
                new_commit=new_commit,
                rewritten_files=rewritten_files,
                failed_gate="atomic_replace",
                error=msg,
            )

        # Step 6: Optional hot reload notification
        reloaded = False
        if reload_url and reload_url.strip():
            try:
                trigger_sidecar_reload(reload_url.strip(), token)
                reloaded = True
            except Exception as exc:
                msg = str(exc)
                logger.error("[sync WARNING] Sync applied, but sidecar reload failed: %s", msg)
                send_alert_webhook(
                    webhook,
                    repo_url=upstream_url,
                    old_commit=old_commit,
                    new_commit=new_commit,
                    failed_gate="sidecar_reload",
                    error=msg,
                )
                return SyncResult(
                    ok=False,
                    changed=True,
                    dry_run=False,
                    old_commit=old_commit,
                    new_commit=new_commit,
                    rewritten_files=rewritten_files,
                    backup_path=str(backup_dir),
                    reloaded=False,
                    failed_gate="sidecar_reload",
                    error=msg,
                )

        return SyncResult(
            ok=True,
            changed=True,
            dry_run=False,
            old_commit=old_commit,
            new_commit=new_commit,
            rewritten_files=rewritten_files,
            backup_path=str(backup_dir),
            reloaded=reloaded,
        )


def parse_args(argv: Optional[list[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Gated upstream synchronization for daily_stock_analysis/data_provider",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Run clone, rewrite, and all 3 security gates without modifying ./data_provider",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="Force sync and validation even if upstream commit matches .upstream_commit",
    )
    parser.add_argument(
        "--reload-url",
        default=None,
        help="Optional sidecar hot-reload URL (e.g. http://127.0.0.1:8088/internal/reload)",
    )
    parser.add_argument(
        "--repo-url",
        default=None,
        help="Override upstream Git repository URL (defaults to UPSTREAM_REPO_URL)",
    )
    return parser.parse_args(argv)


def main(argv: Optional[list[str]] = None) -> int:
    logging.basicConfig(
        level=logging.INFO,
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
    )
    args = parse_args(argv)
    result = run_sync(
        dry_run=args.dry_run,
        force=args.force,
        reload_url=args.reload_url,
        repo_url=args.repo_url,
    )
    if not result.ok:
        return 1
    if not result.changed:
        print(f"No upstream changes (commit={result.new_commit}).")
    elif result.dry_run:
        print(f"Dry-run passed for upstream commit {result.new_commit}.")
    else:
        print(f"Synced upstream data_provider to commit {result.new_commit}.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
