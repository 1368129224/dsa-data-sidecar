# -*- coding: utf-8 -*-
"""Forward-compatible configuration for dsa-data-sidecar.

Replaces ``src.config`` from ``daily_stock_analysis`` using ``pydantic-settings``.
Unknown attributes fall back to ``None`` with a warning log so future upstream
fetcher patches never crash with ``AttributeError``.
"""

from __future__ import annotations

import logging
import threading
from typing import Any, Optional

from pydantic import Field
from pydantic_settings import BaseSettings, SettingsConfigDict

logger = logging.getLogger(__name__)


class SidecarConfig(BaseSettings):
    """Market-data sidecar configuration loaded from environment variables / ``.env``."""

    model_config = SettingsConfigDict(
        env_file=".env",
        env_file_encoding="utf-8",
        extra="ignore",
        case_sensitive=False,
    )

    # ------------------------------------------------------------------
    # Data source API keys & endpoints
    # ------------------------------------------------------------------
    tushare_token: Optional[str] = Field(default=None, description="Tushare Pro API token")
    tushare_http_url: Optional[str] = Field(default=None, description="Custom Tushare Pro HTTP URL")

    tickplus_api_key: Optional[str] = Field(default=None, description="TickPlus API key")
    tickplus_priority: int = Field(default=0, description="TickPlus fetcher priority")

    tickflow_api_key: Optional[str] = Field(default=None, description="TickFlow API key")
    tickflow_kline_adjust: str = Field(default="none", description="TickFlow kline adjustment mode")
    tickflow_batch_daily_enabled: bool = Field(default=True, description="Enable TickFlow batch daily fetches")
    tickflow_batch_size: int = Field(default=100, description="TickFlow batch size")
    tickflow_priority: int = Field(default=2, description="TickFlow fetcher priority")

    mx_apikey: Optional[str] = Field(default=None, description="Miaoxiang API key")
    mx_priority: int = Field(default=6, description="Miaoxiang fetcher priority")

    finnhub_api_key: Optional[str] = Field(default=None, description="Finnhub API key")
    alphavantage_api_key: Optional[str] = Field(default=None, description="AlphaVantage API key")

    longbridge_app_key: Optional[str] = Field(default=None, description="Longbridge app key")
    longbridge_app_secret: Optional[str] = Field(default=None, description="Longbridge app secret")
    longbridge_access_token: Optional[str] = Field(default=None, description="Longbridge access token")
    longbridge_oauth_client_id: Optional[str] = Field(default=None, description="Longbridge OAuth client ID")

    futu_opend_host: Optional[str] = Field(default=None, description="Futu OpenD host")
    futu_opend_port: int = Field(default=11111, description="Futu OpenD port")
    futu_hk_realtime_source_priority: str = Field(
        default="futu,longbridge,akshare,yfinance",
        description="HK realtime source priority when Futu OpenD is enabled",
    )

    pytdx_host: Optional[str] = Field(default=None, description="PyTDX server host")
    pytdx_port: Optional[int] = Field(default=None, description="PyTDX server port")
    pytdx_servers: Optional[str] = Field(default=None, description="Comma-separated PyTDX host:port list")

    # ------------------------------------------------------------------
    # Realtime, chip & fundamental pipeline settings
    # ------------------------------------------------------------------
    enable_realtime_quote: bool = Field(default=True, description="Enable realtime quote fetching")
    prefetch_realtime_quotes: bool = Field(default=True, description="Enable batch realtime quote prefetch")
    realtime_source_priority: str = Field(
        default="tencent,akshare_sina,efinance,akshare_em,tushare",
        description="Comma-separated A-share realtime quote source priority",
    )
    realtime_cache_ttl: int = Field(default=600, description="Realtime quote cache TTL in seconds")

    enable_chip_distribution: bool = Field(default=True, description="Enable chip distribution fetching")
    enable_eastmoney_patch: bool = Field(default=False, description="Enable Eastmoney request patch")

    enable_fundamental_pipeline: bool = Field(default=True, description="Enable fundamental data pipeline")
    fundamental_stage_timeout_seconds: float = Field(
        default=15.0,
        description="Overall timeout budget for fundamental context assembly (seconds)",
    )
    fundamental_fetch_timeout_seconds: float = Field(
        default=8.0,
        description="Per-request timeout for fundamental sub-fetches (seconds)",
    )
    fundamental_retry_max: int = Field(default=1, description="Max attempts for fundamental sub-fetches")
    fundamental_cache_ttl_seconds: int = Field(default=3600, description="Fundamental cache TTL (seconds)")
    fundamental_cache_max_entries: int = Field(default=256, description="Max cached fundamental entries")

    # ------------------------------------------------------------------
    # Network, proxy, timeout & retry settings
    # ------------------------------------------------------------------
    http_proxy: Optional[str] = Field(default=None, description="HTTP proxy URL")
    https_proxy: Optional[str] = Field(default=None, description="HTTPS proxy URL")
    no_proxy: Optional[str] = Field(default=None, description="Comma-separated proxy bypass hosts")
    request_timeout_seconds: float = Field(default=30.0, description="Default upstream HTTP timeout (seconds)")
    request_retry_max: int = Field(default=3, description="Default upstream HTTP max retry count")

    # ------------------------------------------------------------------
    # Sidecar HTTP service & logging
    # ------------------------------------------------------------------
    sidecar_host: str = Field(default="0.0.0.0", description="Sidecar HTTP bind host")
    sidecar_port: int = Field(default=8088, description="Sidecar HTTP bind port")
    sidecar_internal_token: Optional[str] = Field(
        default=None,
        description="Shared bearer/header token for internal sidecar API authentication",
    )
    log_level: str = Field(default="INFO", description="Application log level")
    log_dir: str = Field(default="./logs", description="Directory for sidecar log files")

    # ------------------------------------------------------------------
    # Automated upstream sync settings
    # ------------------------------------------------------------------
    upstream_repo_url: str = Field(
        default="https://github.com/ZhuLinsen/daily_stock_analysis.git",
        description="Upstream daily_stock_analysis Git repository URL",
    )
    sync_cron_hour: int = Field(
        default=3,
        ge=0,
        le=23,
        description="Daily cron hour (0-23, Asia/Shanghai) for automated upstream sync",
    )
    sync_cron_minute: int = Field(
        default=30,
        ge=0,
        le=59,
        description="Daily cron minute (0-59, Asia/Shanghai) for automated upstream sync",
    )
    sync_alert_webhook: Optional[str] = Field(
        default=None,
        description="Optional webhook URL for upstream sync failure/success alerts",
    )

    def __getattr__(self, item: str) -> Any:
        """Forward-compatible fallback for unknown upstream config attributes.

        Preserves normal Python dunder and Pydantic internal attribute lookup,
        while returning ``None`` (with a warning log) for unknown public
        attributes so future upstream fetcher patches never crash with
        ``AttributeError``.
        """
        if item.startswith("__") and item.endswith("__"):
            raise AttributeError(f"'{type(self).__name__}' object has no attribute '{item}'")
        try:
            return super().__getattr__(item)
        except AttributeError:
            if item.startswith("_"):
                raise
            logger.warning(
                "[SidecarConfig] Unknown config attribute '%s' accessed; returning None for forward compatibility.",
                item,
            )
            return None


_config_lock = threading.RLock()
_config_instance: Optional[SidecarConfig] = None


def get_config() -> SidecarConfig:
    """Return the process-wide ``SidecarConfig`` singleton."""
    global _config_instance
    if _config_instance is None:
        with _config_lock:
            if _config_instance is None:
                _config_instance = SidecarConfig()
    return _config_instance


def reset_config() -> None:
    """Reset the cached ``SidecarConfig`` singleton (intended for tests/reloads)."""
    global _config_instance
    with _config_lock:
        _config_instance = None
