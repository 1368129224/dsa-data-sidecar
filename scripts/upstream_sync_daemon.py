#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""APScheduler daemon for daily gated upstream synchronization.

Runs in timezone ``Asia/Shanghai`` (default ``03:30`` daily, configurable via
``SYNC_CRON_HOUR`` and ``SYNC_CRON_MINUTE``), executes ``scripts/sync_upstream.py``
logic, notifies the sidecar ``POST /internal/reload`` endpoint, and handles
``SIGTERM`` / ``SIGINT`` for graceful shutdown.
"""

from __future__ import annotations

import argparse
import logging
import os
from pathlib import Path
import signal
import sys
from typing import Optional
from zoneinfo import ZoneInfo

from apscheduler.schedulers.blocking import BlockingScheduler
from apscheduler.triggers.cron import CronTrigger

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.sync_upstream import SyncResult, run_sync  # noqa: E402
from sidecar_api.config import get_config  # noqa: E402

logger = logging.getLogger("upstream_sync_daemon")

SHANGHAI_TZ = ZoneInfo("Asia/Shanghai")
DEFAULT_RELOAD_URL = "http://dsa-sidecar:8000/internal/reload"


def _parse_bool_env(name: str, default: bool = False) -> bool:
    raw = os.getenv(name)
    if raw is None:
        return default
    return raw.strip().lower() in {"1", "true", "yes", "on"}


def _resolve_cron_schedule() -> tuple[int, int]:
    """Resolve ``(hour, minute)`` from environment variables / ``SidecarConfig``."""
    cfg = get_config()
    raw_hour = os.getenv("SYNC_CRON_HOUR")
    raw_minute = os.getenv("SYNC_CRON_MINUTE")

    hour = int(raw_hour) if (raw_hour is not None and raw_hour.strip() != "") else int(cfg.sync_cron_hour)
    minute = (
        int(raw_minute)
        if (raw_minute is not None and raw_minute.strip() != "")
        else int(getattr(cfg, "sync_cron_minute", 30) if getattr(cfg, "sync_cron_minute", None) is not None else 30)
    )
    if not (0 <= hour <= 23):
        raise ValueError(f"SYNC_CRON_HOUR must be 0..23, got {hour}")
    if not (0 <= minute <= 59):
        raise ValueError(f"SYNC_CRON_MINUTE must be 0..59, got {minute}")
    return hour, minute


def execute_sync_job(
    *,
    reload_url: str = DEFAULT_RELOAD_URL,
    dry_run: bool = False,
    force: bool = False,
    repo_url: Optional[str] = None,
) -> SyncResult:
    """Run one scheduled sync cycle without crashing the daemon on failure."""
    logger.info("[daemon] Starting upstream sync cycle (reload_url=%s, dry_run=%s)", reload_url, dry_run)
    try:
        result = run_sync(
            dry_run=dry_run,
            force=force,
            reload_url=reload_url,
            repo_url=repo_url,
        )
        if result.ok:
            if result.changed:
                logger.info(
                    "[daemon] Sync succeeded: %s -> %s (reloaded=%s, dry_run=%s)",
                    result.old_commit,
                    result.new_commit,
                    result.reloaded,
                    result.dry_run,
                )
            else:
                logger.info("[daemon] Sync checked: no upstream changes (commit=%s)", result.new_commit)
        else:
            logger.error(
                "[daemon] Sync failed at gate=%s: %s",
                result.failed_gate,
                result.error,
            )
        return result
    except Exception as exc:
        logger.exception("[daemon] Unexpected error in sync job: %s", exc)
        return SyncResult(ok=False, changed=False, dry_run=dry_run, failed_gate="unexpected", error=str(exc))


def build_scheduler(
    *,
    hour: int,
    minute: int,
    reload_url: str = DEFAULT_RELOAD_URL,
    dry_run: bool = False,
    force: bool = False,
    repo_url: Optional[str] = None,
) -> BlockingScheduler:
    """Construct a configured ``BlockingScheduler`` locked to ``Asia/Shanghai``."""
    scheduler = BlockingScheduler(timezone=SHANGHAI_TZ)
    trigger = CronTrigger(hour=hour, minute=minute, timezone=SHANGHAI_TZ)
    scheduler.add_job(
        execute_sync_job,
        trigger=trigger,
        id="daily_upstream_sync",
        name="Daily upstream data_provider sync",
        kwargs={
            "reload_url": reload_url,
            "dry_run": dry_run,
            "force": force,
            "repo_url": repo_url,
        },
        max_instances=1,
        coalesce=True,
        misfire_grace_time=3600,
    )
    return scheduler


def parse_args(argv: Optional[list[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="APScheduler daemon for daily gated upstream data_provider sync",
    )
    parser.add_argument(
        "--run-on-startup",
        action="store_true",
        default=_parse_bool_env("SYNC_RUN_ON_STARTUP", False),
        help="Execute one sync check immediately on daemon startup (or set SYNC_RUN_ON_STARTUP=true)",
    )
    parser.add_argument(
        "--reload-url",
        default=os.getenv("SYNC_RELOAD_URL", DEFAULT_RELOAD_URL),
        help="Sidecar hot-reload endpoint URL (default: http://dsa-sidecar:8000/internal/reload)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Run sync jobs in dry-run mode without replacing ./data_provider",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="Force validation and replacement even if upstream commit is unchanged",
    )
    parser.add_argument(
        "--repo-url",
        default=None,
        help="Override upstream Git repository URL",
    )
    return parser.parse_args(argv)


def main(argv: Optional[list[str]] = None) -> int:
    logging.basicConfig(
        level=getattr(logging, (get_config().log_level or "INFO").upper(), logging.INFO),
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
    )
    args = parse_args(argv)
    hour, minute = _resolve_cron_schedule()

    scheduler = build_scheduler(
        hour=hour,
        minute=minute,
        reload_url=args.reload_url,
        dry_run=args.dry_run,
        force=args.force,
        repo_url=args.repo_url,
    )

    shutdown_requested = False

    def _handle_shutdown(signum: int, _frame) -> None:
        nonlocal shutdown_requested
        if shutdown_requested:
            return
        shutdown_requested = True
        sig_name = signal.Signals(signum).name
        logger.info("[daemon] Received %s; shutting down scheduler gracefully...", sig_name)
        try:
            scheduler.shutdown(wait=False)
        except Exception as exc:
            logger.debug("[daemon] Scheduler shutdown notice: %s", exc)

    signal.signal(signal.SIGTERM, _handle_shutdown)
    signal.signal(signal.SIGINT, _handle_shutdown)

    logger.info(
        "[daemon] Starting upstream sync daemon: schedule=%02d:%02d Asia/Shanghai, reload_url=%s, run_on_startup=%s",
        hour,
        minute,
        args.reload_url,
        args.run_on_startup,
    )

    if args.run_on_startup and not shutdown_requested:
        logger.info("[daemon] Executing startup self-check sync...")
        execute_sync_job(
            reload_url=args.reload_url,
            dry_run=args.dry_run,
            force=args.force,
            repo_url=args.repo_url,
        )

    if shutdown_requested:
        return 0

    try:
        scheduler.start()
    except (KeyboardInterrupt, SystemExit):
        logger.info("[daemon] Scheduler exited cleanly.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
