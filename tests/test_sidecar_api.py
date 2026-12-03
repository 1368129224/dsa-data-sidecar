# -*- coding: utf-8 -*-
"""Contract and thread-safety tests for sidecar_api schemas, etf_ext, and FastAPI routes."""

from __future__ import annotations

from decimal import Decimal
import inspect
import json
from pathlib import Path
import time
from types import SimpleNamespace

from fastapi.testclient import TestClient
import numpy as np
import pandas as pd
import pytest

from data_provider.base import DataFetchError
from data_provider.realtime_types import RealtimeSource, UnifiedRealtimeQuote
from sidecar_api.config import reset_config
from sidecar_api import etf_ext
from sidecar_api import main as sidecar_main
from sidecar_api.schemas import (
    clean_float,
    clean_int,
    normalize_volume_to_shares,
    sanitize_dataframe,
    sanitize_dict,
)

REPO_ROOT = Path(__file__).resolve().parent.parent


# ======================================================================
# 1. Strict Null Preservation & Volume Normalization
# ======================================================================

def test_strict_null_preservation_never_fills_zero() -> None:
    df = pd.DataFrame(
        {
            "date": ["2026-12-01", "2026-12-02"],
            "open": [10.5, np.nan],
            "high": [float("inf"), 11.2],
            "low": [float("-inf"), 0.0],
            "close": [10.8, pd.NA],
            "volume": [1000, np.nan],
            "amount": [Decimal("NaN"), 0.0],
            "pct_chg": ["--", -1.25],
            "ts": [pd.Timestamp("2026-12-01"), pd.NaT],
        }
    )

    records = sanitize_dataframe(df)
    assert len(records) == 2

    # Row 0: inf / -inf / Decimal('NaN') / '--' must become None, never 0
    assert records[0]["open"] == 10.5
    assert records[0]["high"] is None
    assert records[0]["low"] is None
    assert records[0]["amount"] is None
    assert records[0]["pct_chg"] is None
    assert records[0]["ts"].startswith("2026-12-01")

    # Row 1: NaN / pd.NA / NaT -> None, while true 0.0 stays 0.0
    assert records[1]["open"] is None
    assert records[1]["low"] == 0.0
    assert records[1]["close"] is None
    assert records[1]["volume"] is None
    assert records[1]["amount"] == 0.0
    assert records[1]["pct_chg"] == -1.25
    assert records[1]["ts"] is None

    # Strict JSON encoding must succeed with allow_nan=False
    serialized = json.dumps(records, allow_nan=False)
    assert "NaN" not in serialized and "Infinity" not in serialized

    nested = sanitize_dict({"a": float("nan"), "b": [float("inf"), {"c": pd.NA, "d": 0}]})
    assert nested == {"a": None, "b": [None, {"c": None, "d": 0}]}
    assert clean_float(float("nan")) is None
    assert clean_float(float("-inf")) is None
    assert clean_float(0.0) == 0.0
    assert clean_int(pd.NA) is None
    assert clean_int(0) == 0


def test_volume_unit_normalization_to_shares() -> None:
    # Eastmoney CN lots (1000 lots @ price=10.0, amount=1_000_000 -> 100_000 shares)
    assert (
        normalize_volume_to_shares(
            1000, source="EfinanceFetcher", stock_code="600519", price=10.0, amount=1_000_000.0
        )
        == 100_000
    )
    # Already shares on Eastmoney (100_000 shares @ price=10.0, amount=1_000_000 -> keep 100_000)
    assert (
        normalize_volume_to_shares(
            100_000, source="akshare_em", stock_code="563360", price=10.0, amount=1_000_000.0
        )
        == 100_000
    )
    # Fallback when price/amount absent on CN lot source
    assert normalize_volume_to_shares(250, source="efinance", stock_code="159915") == 25_000
    # Non-lot source stays unchanged
    assert normalize_volume_to_shares(250, source="BaostockFetcher", stock_code="600519") == 250
    # Missing volume stays None
    assert normalize_volume_to_shares(np.nan, source="efinance", stock_code="600519") is None


# ======================================================================
# 2. Synchronous Route & Thread-Safety Contract
# ======================================================================

def test_routes_are_synchronous_and_baostock_lock_is_rlock() -> None:
    for fn in (
        sidecar_main.health,
        sidecar_main.get_realtime_quote,
        sidecar_main.get_daily_bars,
        sidecar_main.get_capital_flow,
        sidecar_main.get_etf_metrics,
        sidecar_main.get_index_valuation,
        sidecar_main.internal_reload,
    ):
        assert not inspect.iscoroutinefunction(fn), f"{fn.__name__} must be synchronous"

    # Re-entrant lock check (RLock allows same-thread re-acquire)
    with sidecar_main.RELOAD_LOCK:
        with sidecar_main.RELOAD_LOCK:
            pass
    with sidecar_main.BAOSTOCK_LOCK:
        with sidecar_main.BAOSTOCK_LOCK:
            pass


# ======================================================================
# 3. FastAPI Endpoints & HTTP 502 Circuit-Breaker Payloads
# ======================================================================

def test_health_endpoint_returns_fetchers_and_upstream_commit() -> None:
    expected_commit = (REPO_ROOT / ".upstream_commit").read_text(encoding="utf-8").strip()
    with TestClient(sidecar_main.app) as client:
        resp = client.get("/health")
    assert resp.status_code == 200
    body = resp.json()
    assert body["ok"] is True
    assert body["source"] == "sidecar"
    assert body["volume_unit"] == "shares"
    assert body["upstream_commit"] == expected_commit
    assert body["data"]["status"] == "ok"
    assert body["data"]["upstream_commit"] == expected_commit
    assert "BaostockFetcher" in body["data"]["loaded_fetchers"]


def test_realtime_quote_success_and_502_failure(monkeypatch: pytest.MonkeyPatch) -> None:
    quote = UnifiedRealtimeQuote(
        code="600519",
        name="贵州茅台",
        source=RealtimeSource.EFINANCE,
        price=1500.0,
        change_pct=1.25,
        volume=100,  # 100 lots -> 10,000 shares (amount=15_000_000 / 1500 = 10_000)
        amount=15_000_000.0,
        pe_ratio=float("nan"),  # must become None
        pb_ratio=float("inf"),  # must become None
    )

    class FakeManager:
        available_fetchers = ["EfinanceFetcher", "AkshareFetcher"]

        def get_realtime_quote(self, code: str):
            if code == "FAIL01":
                return None
            return quote

        def close(self):
            pass

    monkeypatch.setattr(sidecar_main, "get_manager", lambda: FakeManager())
    with TestClient(sidecar_main.app) as client:
        ok_resp = client.get("/v1/quote/realtime", params={"code": "600519"})
        assert ok_resp.status_code == 200
        body = ok_resp.json()
        assert body["ok"] is True
        assert body["source"] == "efinance"
        assert body["volume_unit"] == "shares"
        assert body["data"]["volume"] == 10_000
        assert body["data"]["pe_ratio"] is None
        assert body["data"]["pb_ratio"] is None
        assert "pe_ratio" in body["missing_fields"]
        assert "pb_ratio" in body["missing_fields"]

        fail_resp = client.get("/v1/quote/realtime", params={"code": "FAIL01"})
        assert fail_resp.status_code == 502
        err_body = fail_resp.json()
        assert err_body["ok"] is False
        assert err_body["volume_unit"] == "shares"
        assert len(err_body["provider_errors"]) == 2


def test_daily_bars_sanitization_and_502_failure(monkeypatch: pytest.MonkeyPatch) -> None:
    df = pd.DataFrame(
        {
            "date": ["2026-12-01", "2026-12-02"],
            "open": [10.0, np.nan],
            "high": [10.5, 11.0],
            "low": [9.8, float("-inf")],
            "close": [10.2, 10.8],
            "volume": [500, 600],  # 500 lots -> 50,000 shares (amount=510_000 / 10.2)
            "amount": [510_000.0, np.nan],
            "pct_chg": [1.5, float("inf")],
        }
    )

    class FakeManager:
        available_fetchers = ["EfinanceFetcher", "BaostockFetcher"]

        def get_daily_data(self, code: str, start_date=None, end_date=None, days=30):
            if code == "FAIL02":
                raise DataFetchError(
                    "所有数据源获取 FAIL02 失败:\n"
                    "- [EfinanceFetcher] timeout\n"
                    "- [BaostockFetcher] socket closed"
                )
            return df, "EfinanceFetcher"

        def close(self):
            pass

    monkeypatch.setattr(sidecar_main, "get_manager", lambda: FakeManager())
    with TestClient(sidecar_main.app) as client:
        ok_resp = client.get("/v1/bars/daily", params={"code": "600519", "days": 5})
        assert ok_resp.status_code == 200
        body = ok_resp.json()
        assert body["ok"] is True
        assert body["source"] == "EfinanceFetcher"
        assert body["volume_unit"] == "shares"
        assert body["data"]["count"] == 2
        bar0, bar1 = body["data"]["bars"]
        assert bar0["volume"] == 50_000
        assert bar1["open"] is None
        assert bar1["low"] is None
        assert bar1["amount"] is None
        assert bar1["pct_chg"] is None
        assert bar1["volume"] == 60_000
        assert set(["open", "low", "amount", "pct_chg"]).issubset(set(body["missing_fields"]))

        fail_resp = client.get("/v1/bars/daily", params={"code": "FAIL02"})
        assert fail_resp.status_code == 502
        err_body = fail_resp.json()
        assert err_body["ok"] is False
        providers = {e["provider"]: e["error"] for e in err_body["provider_errors"]}
        assert providers["EfinanceFetcher"] == "timeout"
        assert providers["BaostockFetcher"] == "socket closed"


def test_capital_flow_success_and_502_failure(monkeypatch: pytest.MonkeyPatch) -> None:
    class FakeManager:
        available_fetchers = ["AkshareFetcher"]

        def get_capital_flow_context(self, code: str, budget_seconds=None):
            if code == "FAILCF":
                return {
                    "status": "failed",
                    "data": {},
                    "source_chain": [{"provider": "akshare", "result": "failed", "duration_ms": 12}],
                    "errors": ["eastmoney rate limited"],
                }
            return {
                "status": "ok",
                "data": {
                    "stock_flow": {"main_net_inflow": 123456.78, "retail_net": float("nan")},
                    "sector_rankings": {"top": [{"name": "白酒", "net": 999.0}], "bottom": []},
                },
                "source_chain": [{"provider": "akshare", "result": "ok", "duration_ms": 50}],
                "errors": [],
            }

        def close(self):
            pass

    monkeypatch.setattr(sidecar_main, "get_manager", lambda: FakeManager())
    with TestClient(sidecar_main.app) as client:
        ok_resp = client.get("/v1/capital-flow", params={"code": "600519"})
        assert ok_resp.status_code == 200
        body = ok_resp.json()
        assert body["ok"] is True
        assert body["source"] == "akshare"
        assert body["volume_unit"] == "shares"
        assert body["data"]["stock_flow"]["main_net_inflow"] == 123456.78
        assert body["data"]["stock_flow"]["retail_net"] is None

        fail_resp = client.get("/v1/capital-flow", params={"code": "FAILCF"})
        assert fail_resp.status_code == 502
        assert fail_resp.json()["ok"] is False
        assert len(fail_resp.json()["provider_errors"]) >= 1


# ======================================================================
# 4. ETF Extension & Index Valuation Endpoints (Mocked AkShare)
# ======================================================================

def test_etf_metrics_sse_and_szse_and_timeout(monkeypatch: pytest.MonkeyPatch) -> None:
    spot_em_df = pd.DataFrame(
        {
            "代码": ["563360", "159915"],
            "名称": ["A500ETF", "创业板ETF"],
            "最新价": [1.050, 2.200],
            "IOPV实时估值": [1.045, np.nan],
            "基金折价率": [0.48, -0.15],
            "最新份额": [10_000_000_000.0, 20_000_000_000.0],
            "成交量": [100_000, 200_000],  # lots -> x100 shares
            "成交额": [10_500_000.0, 44_000_000.0],
            "总市值": [float("inf"), 44_000_000_000.0],
            "流通市值": [10_500_000_000.0, 44_000_000_000.0],
        }
    )

    sse_dates = iter([
        pd.DataFrame({"基金代码": ["563360"], "统计日期": ["2026-12-01"], "基金份额": [9_800_000_000.0]}),
        pd.DataFrame({"基金代码": ["563360"], "统计日期": ["2026-12-02"], "基金份额": [10_000_000_000.0]}),
    ])

    def fake_scale_sse(date: str = ""):
        return next(sse_dates, pd.DataFrame())

    fake_ak = SimpleNamespace(
        fund_etf_spot_em=lambda: spot_em_df,
        fund_etf_spot_ths=lambda: pd.DataFrame(),
        fund_etf_scale_sse=fake_scale_sse,
        fund_etf_scale_szse=lambda: pd.DataFrame({"基金代码": ["159915"], "基金份额": [20_000_000_000.0]}),
    )
    monkeypatch.setitem(__import__("sys").modules, "akshare", fake_ak)

    with TestClient(sidecar_main.app) as client:
        # SSE ETF 563360
        r_sse = client.get("/v1/etf/metrics", params={"code": "563360", "days": 2})
        assert r_sse.status_code == 200
        body = r_sse.json()
        assert body["ok"] is True
        assert body["volume_unit"] == "shares"
        assert "akshare.fund_etf_spot_em" in body["source"]
        d = body["data"]
        assert d["iopv"] == 1.045
        assert d["premium_discount_rate"] == pytest.approx(((1.050 - 1.045) / 1.045) * 100.0, abs=1e-3)
        assert d["volume"] == 10_000_000
        assert d["total_mv"] is None  # inf -> None
        assert len(d["recent_share_changes"]) == 2
        assert d["recent_share_changes"][1]["share_change"] == 200_000_000.0

        # SZSE ETF 159915 (NaN IOPV -> None + fallback discount rate preserved)
        r_szse = client.get("/v1/etf/metrics", params={"code": "159915"})
        assert r_szse.status_code == 200
        d2 = r_szse.json()["data"]
        assert d2["iopv"] is None
        assert d2["premium_discount_rate"] == -0.15
        assert "iopv" in r_szse.json()["missing_fields"]

    # Timeout protection check
    def slow_fn():
        time.sleep(2.0)
        return pd.DataFrame()

    with pytest.raises(TimeoutError):
        etf_ext._run_with_timeout(slow_fn, timeout_seconds=0.15, label="slow_test")

    # All ETF providers failing -> HTTP 502
    def boom(*args, **kwargs):
        raise RuntimeError("etf upstream down")

    broken_ak = SimpleNamespace(
        fund_etf_spot_em=boom,
        fund_etf_spot_ths=boom,
        fund_etf_scale_sse=boom,
        fund_etf_scale_szse=boom,
    )
    monkeypatch.setitem(__import__("sys").modules, "akshare", broken_ak)
    with TestClient(sidecar_main.app) as client:
        fail_resp = client.get("/v1/etf/metrics", params={"code": "563360"})
        assert fail_resp.status_code == 502
        err_body = fail_resp.json()
        assert err_body["ok"] is False
        assert err_body["volume_unit"] == "shares"
        assert len(err_body["provider_errors"]) >= 2


def test_index_valuation_and_502_failure(monkeypatch: pytest.MonkeyPatch) -> None:
    pe_df = pd.DataFrame(
        {
            "日期": ["2026-11-28", "2026-12-01", "2026-12-02", "2026-12-03"],
            "滚动市盈率": [10.0, 12.0, 14.0, 12.0],
            "静态市盈率": [9.5, 11.5, 13.5, 11.5],
        }
    )
    pb_df = pd.DataFrame(
        {
            "日期": ["2026-11-28", "2026-12-01", "2026-12-02", "2026-12-03"],
            "市净率": [1.1, 1.2, 1.5, 1.3],
        }
    )
    sse_margin_df = pd.DataFrame(
        {"信用交易日期": ["20261202"], "融资余额": [900_000_000_000.0], "融资融券余额": [905_000_000_000.0]}
    )
    szse_margin_df = pd.DataFrame(
        {"融资余额": [8500.0], "融券余额": [40.0], "融资融券余额": [8540.0]}  # 亿元 -> normalized to 元
    )

    fake_ak = SimpleNamespace(
        stock_index_pe_lg=lambda symbol="沪深300": pe_df,
        stock_index_pb_lg=lambda symbol="沪深300": pb_df,
        stock_market_pe_lg=lambda symbol="创业板": pd.DataFrame({"日期": ["2026-12-03"], "平均市盈率": [32.5]}),
        stock_market_pb_lg=lambda symbol="创业板": pd.DataFrame({"日期": ["2026-12-03"], "市净率": [4.1]}),
        index_value_csindex=lambda symbol="000300": pd.DataFrame(),
        stock_margin_sse=lambda start_date="", end_date="": sse_margin_df,
        stock_margin_szse=lambda date="": szse_margin_df,
        stock_margin_account_info=lambda: pd.DataFrame(),
    )
    monkeypatch.setitem(__import__("sys").modules, "akshare", fake_ak)

    with TestClient(sidecar_main.app) as client:
        r300 = client.get("/v1/index/valuation", params={"code": "000300"})
        assert r300.status_code == 200
        body = r300.json()
        assert body["ok"] is True
        assert body["volume_unit"] == "shares"
        d = body["data"]
        assert d["code"] == "000300"
        assert d["name"] == "沪深300"
        assert d["pe_ttm"] == 12.0
        # 3 of 4 values <= 12.0 -> 75.0%
        assert d["pe_percentile"] == 75.0
        assert d["pb"] == 1.3
        # 3 of 4 values <= 1.3 -> 75.0%
        assert d["pb_percentile"] == 75.0
        assert d["margin_balance"]["sse_margin_balance"] == 900_000_000_000.0
        assert d["margin_balance"]["szse_margin_balance"] == 850_000_000_000.0
        assert d["margin_balance"]["total_margin_balance"] == 1_750_000_000_000.0

        r399006 = client.get("/v1/index/valuation", params={"code": "399006"})
        assert r399006.status_code == 200
        assert r399006.json()["data"]["name"] == "创业板指"
        assert r399006.json()["data"]["pe_ttm"] == 32.5

    # All providers failing -> HTTP 502
    def boom(*args, **kwargs):
        raise RuntimeError("upstream down")

    broken_ak = SimpleNamespace(
        stock_index_pe_lg=boom,
        stock_index_pb_lg=boom,
        stock_market_pe_lg=boom,
        stock_market_pb_lg=boom,
        index_value_csindex=boom,
        stock_margin_sse=boom,
        stock_margin_szse=boom,
        stock_margin_account_info=boom,
    )
    monkeypatch.setitem(__import__("sys").modules, "akshare", broken_ak)
    with TestClient(sidecar_main.app) as client:
        fail_resp = client.get("/v1/index/valuation", params={"code": "000300"})
        assert fail_resp.status_code == 502
        err_body = fail_resp.json()
        assert err_body["ok"] is False
        assert len(err_body["provider_errors"]) >= 3


# ======================================================================
# 5. Internal Hot Reload Authorization & Atomic Manager Swap
# ======================================================================

def test_internal_reload_auth_and_atomic_swap(monkeypatch: pytest.MonkeyPatch) -> None:
    reset_config()
    monkeypatch.setenv("SIDECAR_INTERNAL_TOKEN", "super-secret-reload-token")
    reset_config()

    with TestClient(sidecar_main.app) as client:
        # TestClient client.host is "testclient" (non-loopback) -> must reject without token
        r_forbid = client.post("/internal/reload")
        assert r_forbid.status_code == 403

        r_wrong = client.post("/internal/reload", headers={"X-Internal-Token": "wrong-token"})
        assert r_wrong.status_code == 403

        old_manager = sidecar_main.get_manager()
        r_ok = client.post("/internal/reload", headers={"X-Internal-Token": "super-secret-reload-token"})
        assert r_ok.status_code == 200
        body = r_ok.json()
        assert body["ok"] is True
        assert body["volume_unit"] == "shares"
        assert "data_provider.base" in body["data"]["reloaded_modules"]
        assert "data_provider" in body["data"]["reloaded_modules"]

        new_manager = sidecar_main.get_manager()
        assert new_manager is not old_manager

        # Verify BaostockFetcher on rebuilt manager is wrapped with BAOSTOCK_LOCK
        bs_fetchers = [f for f in new_manager._fetchers if getattr(f, "name", "") == "BaostockFetcher"]
        assert bs_fetchers and getattr(bs_fetchers[0], "_sidecar_baostock_locked", False) is True

        # Bearer token form should also succeed
        r_bearer = client.post(
            "/internal/reload",
            headers={"Authorization": "Bearer super-secret-reload-token"},
        )
        assert r_bearer.status_code == 200

    # Loopback client host should be authorized even without token
    assert sidecar_main._is_loopback_host("127.0.0.1") is True
    assert sidecar_main._is_loopback_host("::1") is True
    assert sidecar_main._is_loopback_host("localhost") is True
    assert sidecar_main._is_loopback_host("10.0.0.5") is False
    reset_config()
