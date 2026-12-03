# -*- coding: utf-8 -*-
"""Contract tests for SidecarConfig decoupling and data_provider imports."""

from __future__ import annotations

import ast
import glob
import importlib
import logging
from pathlib import Path

import pytest

from sidecar_api.config import SidecarConfig, get_config, reset_config
from sidecar_api.utils import (
    CROSS_ASSET_GROUPS,
    CrossAssetItem,
    ParseStatus,
    get_effective_trading_date,
    get_index_stock_name,
    get_suffix_market,
    is_meaningful_stock_name,
    is_suffix_market_symbol,
    normalize_report_language,
    normalize_suffix_market_symbol,
    parse_analysis_target,
)

REPO_ROOT = Path(__file__).resolve().parent.parent


def test_zero_src_imports_in_data_provider() -> None:
    """No module in data_provider/ may import from upstream src.*."""
    offenders = []
    for path in sorted(glob.glob(str(REPO_ROOT / "data_provider" / "*.py"))):
        source = Path(path).read_text(encoding="utf-8")
        tree = ast.parse(source, filename=path)
        for node in ast.walk(tree):
            if isinstance(node, ast.ImportFrom) and node.module and (
                node.module == "src" or node.module.startswith("src.")
            ):
                offenders.append(f"{Path(path).name}:{node.lineno}: from {node.module} import ...")
            elif isinstance(node, ast.Import):
                for alias in node.names:
                    if alias.name == "src" or alias.name.startswith("src."):
                        offenders.append(f"{Path(path).name}:{node.lineno}: import {alias.name}")
    assert offenders == [], f"Found forbidden src.* imports: {offenders}"


def test_sidecar_config_singleton_and_env_override(monkeypatch: pytest.MonkeyPatch) -> None:
    reset_config()
    monkeypatch.setenv("TUSHARE_TOKEN", "test-ts-token")
    monkeypatch.setenv("TICKPLUS_API_KEY", "test-tp-key")
    monkeypatch.setenv("REALTIME_SOURCE_PRIORITY", "tencent,efinance")
    monkeypatch.setenv("SYNC_CRON_HOUR", "5")
    monkeypatch.setenv("SIDECAR_INTERNAL_TOKEN", "secret-token")

    cfg1 = get_config()
    cfg2 = get_config()
    assert cfg1 is cfg2
    assert cfg1.tushare_token == "test-ts-token"
    assert cfg1.tickplus_api_key == "test-tp-key"
    assert cfg1.realtime_source_priority == "tencent,efinance"
    assert cfg1.sync_cron_hour == 5
    assert cfg1.sidecar_internal_token == "secret-token"
    reset_config()


def test_sidecar_config_unknown_attr_fallback_returns_none_and_warns(
    caplog: pytest.LogCaptureFixture,
) -> None:
    cfg = SidecarConfig()
    with caplog.at_level(logging.WARNING, logger="sidecar_api.config"):
        val = cfg.some_future_upstream_flag_xyz
    assert val is None
    assert any("some_future_upstream_flag_xyz" in rec.message for rec in caplog.records)


def test_sidecar_config_dunder_attr_still_raises_attribute_error() -> None:
    cfg = SidecarConfig()
    with pytest.raises(AttributeError):
        _ = cfg.__nonexistent_dunder__


def test_sidecar_utils_parsers_and_helpers() -> None:
    # Bare 000001 remains stock with matched_index metadata
    t_stock = parse_analysis_target("000001")
    assert t_stock.asset_type == ParseStatus.STOCK
    assert t_stock.exchange == "SZ"
    assert t_stock.matched_index is not None

    # Explicit SH000001 is index
    t_index = parse_analysis_target("SH000001")
    assert t_index.asset_type == ParseStatus.INDEX
    assert t_index.canonical_id == "SH000001"
    assert t_index.matched_index is not None
    assert t_index.matched_index.exchange == "SH"
    assert get_index_stock_name("000001.SH") == "上证指数"

    # Offshore suffix markets
    assert is_suffix_market_symbol("7203.T", "jp")
    assert is_suffix_market_symbol("005930.KS", "kr")
    assert is_suffix_market_symbol("2330.TW", "tw")
    assert is_suffix_market_symbol("BHP.AX", "au")
    assert get_suffix_market("6505.TWO") == "tw"
    assert normalize_suffix_market_symbol(" 2330.tw ") == "2330.TW"
    assert not is_suffix_market_symbol("600519")

    # Name validation, language, cross-asset & calendar
    assert is_meaningful_stock_name("贵州茅台", "600519")
    assert not is_meaningful_stock_name("600519", "600519")
    assert normalize_report_language("en-US") == "en"
    assert normalize_report_language(None) == "zh"
    assert "indices" in CROSS_ASSET_GROUPS
    item = CrossAssetItem(status="ok", value=1.0, name="VIX", source="yfinance")
    assert item.status == "ok"
    assert get_effective_trading_date("cn") is not None


def test_import_all_data_provider_modules() -> None:
    """Every module under data_provider/ should import without errors."""
    import data_provider

    assert hasattr(data_provider, "DataFetcherManager")
    for path in sorted(glob.glob(str(REPO_ROOT / "data_provider" / "*.py"))):
        mod_name = Path(path).stem
        if mod_name == "__init__":
            continue
        mod = importlib.import_module(f"data_provider.{mod_name}")
        assert mod is not None


def test_data_fetcher_manager_default_initialization() -> None:
    """DataFetcherManager should instantiate cleanly using SidecarConfig."""
    reset_config()
    from data_provider import DataFetcherManager

    manager = DataFetcherManager()
    assert len(manager.available_fetchers) >= 6
    assert "EfinanceFetcher" in manager.available_fetchers
    assert "AkshareFetcher" in manager.available_fetchers
    assert "BaostockFetcher" in manager.available_fetchers
    assert "YfinanceFetcher" in manager.available_fetchers

