# -*- coding: utf-8 -*-
"""Gate-3 contract regression tests for dsa-data-sidecar.

Executed both in regular CI (``pytest -v``) and by ``scripts/sync_upstream.py``
(Gate 3) against newly synced upstream ``data_provider/`` snapshots.
"""

from __future__ import annotations

import json
import logging
from typing import Optional

from fastapi.testclient import TestClient
import numpy as np
import pandas as pd
import pytest

from data_provider.base import BaseFetcher, DataFetcherManager, DataFetchError
from data_provider.realtime_types import RealtimeSource, UnifiedRealtimeQuote
from sidecar_api.config import reset_config
from sidecar_api import main as sidecar_main


# ======================================================================
# Helper Mock Fetchers for Real DataFetcherManager Failover Testing
# ======================================================================

class _FailingPrimaryFetcher(BaseFetcher):
    name = "PrimaryFailingFetcher"
    priority = 0

    def _fetch_raw_data(self, stock_code: str, start_date: str, end_date: str) -> pd.DataFrame:
        raise DataFetchError(f"Primary source rate-limited for {stock_code}")

    def _normalize_data(self, df: pd.DataFrame, stock_code: str) -> pd.DataFrame:
        return df


class _HealthyBackupFetcher(BaseFetcher):
    name = "SecondaryBackupFetcher"
    priority = 1

    def __init__(self, frame: pd.DataFrame):
        self._frame = frame

    def _fetch_raw_data(self, stock_code: str, start_date: str, end_date: str) -> pd.DataFrame:
        return self._frame.copy()

    def _normalize_data(self, df: pd.DataFrame, stock_code: str) -> pd.DataFrame:
        return df


# ======================================================================
# 1. Strict Null Preservation (np.nan / np.inf -> JSON null + missing_fields)
# ======================================================================

def test_contract_nan_and_inf_serialize_as_json_null_and_populate_missing_fields(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dirty_df = pd.DataFrame(
        {
            "date": ["2026-12-01", "2026-12-02"],
            "open": [100.5, np.nan],
            "high": [np.inf, 102.0],
            "low": [-np.inf, 99.0],
            "close": [101.2, 101.8],
            "volume": [10_000, np.nan],
            "amount": [1_012_000.0, np.inf],
            "pct_chg": [0.0, pd.NA],
        }
    )

    class _DirtyManager:
        available_fetchers = ["BaostockFetcher"]

        def get_daily_data(self, code: str, start_date=None, end_date=None, days: int = 30):
            return dirty_df, "BaostockFetcher"

        def close(self) -> None:
            pass

    monkeypatch.setattr(sidecar_main, "get_manager", lambda: _DirtyManager())

    with TestClient(sidecar_main.app) as client:
        resp = client.get("/v1/bars/daily", params={"code": "600519", "days": 2})

    assert resp.status_code == 200
    raw_text = resp.text
    assert "NaN" not in raw_text
    assert "Infinity" not in raw_text

    # Strict JSON parse (rejects non-standard NaN/Infinity tokens)
    body = json.loads(raw_text, parse_constant=lambda c: (_ for _ in ()).throw(ValueError(c)))
    assert body["ok"] is True
    assert body["source"] == "BaostockFetcher"
    assert body["volume_unit"] == "shares"
    assert body["data"]["count"] == 2

    bar0, bar1 = body["data"]["bars"]
    assert bar0["open"] == 100.5
    assert bar0["high"] is None
    assert bar0["low"] is None
    assert bar0["close"] == 101.2
    assert bar0["volume"] == 10_000
    assert bar0["pct_chg"] == 0.0  # legitimate 0.0 must never be erased

    assert bar1["open"] is None
    assert bar1["high"] == 102.0
    assert bar1["volume"] is None
    assert bar1["amount"] is None
    assert bar1["pct_chg"] is None

    missing = set(body["missing_fields"])
    assert {"open", "high", "low", "volume", "amount", "pct_chg"}.issubset(missing)


# ======================================================================
# 2. Automatic Failover in Real DataFetcherManager + Correct `source` Label
# ======================================================================

def test_contract_manager_failover_switches_to_backup_and_reports_source(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    backup_df = pd.DataFrame(
        {
            "date": ["2026-12-02", "2026-12-03"],
            "open": [1500.0, 1510.0],
            "high": [1525.0, 1530.0],
            "low": [1495.0, 1505.0],
            "close": [1515.0, 1520.0],
            "volume": [250_000, 310_000],
            "amount": [378_750_000.0, 471_200_000.0],
            "pct_chg": [1.0, 0.33],
        }
    )

    # Reset circuit breaker state for clean deterministic test
    DataFetcherManager._daily_source_health.reset()
    real_manager = DataFetcherManager(
        fetchers=[
            _FailingPrimaryFetcher(),
            _HealthyBackupFetcher(backup_df),
        ]
    )
    monkeypatch.setattr(sidecar_main, "get_manager", lambda: real_manager)

    with TestClient(sidecar_main.app) as client:
        resp = client.get("/v1/bars/daily", params={"code": "600519", "days": 5})

    assert resp.status_code == 200
    body = resp.json()
    assert body["ok"] is True
    assert body["source"] == "SecondaryBackupFetcher"
    assert body["volume_unit"] == "shares"
    assert body["data"]["count"] == 2
    assert body["data"]["bars"][-1]["close"] == 1520.0
    assert body["data"]["bars"][-1]["volume"] == 310_000


# ======================================================================
# 3. Realtime Quote Volume Unit Consistently Normalized to `shares`
# ======================================================================

@pytest.mark.parametrize(
    ("quote_source", "raw_volume", "price", "amount", "expected_shares"),
    [
        # Eastmoney efinance returns CN A-share volume in lots (1500 lots -> 150,000 shares)
        (RealtimeSource.EFINANCE, 1500, 20.0, 3_000_000.0, 150_000),
        # Eastmoney akshare_em with missing amount still converts CN lots -> shares
        (RealtimeSource.AKSHARE_EM, 800, 10.5, None, 80_000),
        # Eastmoney akshare_em already in shares (cross-checked via amount/price -> no double-multiply)
        (RealtimeSource.AKSHARE_EM, 150_000, 20.0, 3_000_000.0, 150_000),
        # Sina / Tencent already report shares -> kept unchanged
        (RealtimeSource.AKSHARE_SINA, 420_000, 15.0, 6_300_000.0, 420_000),
    ],
)
def test_contract_realtime_quote_volume_normalized_to_shares(
    monkeypatch: pytest.MonkeyPatch,
    quote_source: RealtimeSource,
    raw_volume: int,
    price: float,
    amount: Optional[float],
    expected_shares: int,
) -> None:
    sample_quote = UnifiedRealtimeQuote(
        code="510300",
        name="沪深300ETF",
        source=quote_source,
        price=price,
        change_pct=0.5,
        volume=raw_volume,
        amount=amount,
    )

    class _QuoteManager:
        available_fetchers = ["EfinanceFetcher", "AkshareFetcher"]

        def get_realtime_quote(self, code: str):
            return sample_quote

        def close(self) -> None:
            pass

    monkeypatch.setattr(sidecar_main, "get_manager", lambda: _QuoteManager())

    with TestClient(sidecar_main.app) as client:
        resp = client.get("/v1/quote/realtime", params={"code": "510300"})

    assert resp.status_code == 200
    body = resp.json()
    assert body["ok"] is True
    assert body["volume_unit"] == "shares"
    assert body["source"] == quote_source.value
    assert body["data"]["volume"] == expected_shares


# ======================================================================
# 4. /internal/reload Auth & Atomic Hot Reload Contract
# ======================================================================

def test_contract_internal_reload_auth_and_atomic_rebuild(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    reset_config()
    monkeypatch.setenv("SIDECAR_INTERNAL_TOKEN", "contract-secret-token-xyz")
    reset_config()

    with TestClient(sidecar_main.app) as client:
        # Missing token from non-loopback ("testclient") -> 403 Forbidden
        r_no_token = client.post("/internal/reload")
        assert r_no_token.status_code == 403
        assert r_no_token.json()["ok"] is False

        # Wrong token -> 403 Forbidden
        r_bad_token = client.post(
            "/internal/reload",
            headers={"X-Internal-Token": "invalid-token"},
        )
        assert r_bad_token.status_code == 403
        assert r_bad_token.json()["ok"] is False

        # Valid X-Internal-Token -> 200 OK & atomic DataFetcherManager rebuild
        before_manager = sidecar_main.get_manager()
        r_ok = client.post(
            "/internal/reload",
            headers={"X-Internal-Token": "contract-secret-token-xyz"},
        )
        assert r_ok.status_code == 200
        body = r_ok.json()
        assert body["ok"] is True
        assert body["volume_unit"] == "shares"
        assert "data_provider" in body["data"]["reloaded_modules"]
        assert len(body["data"]["loaded_fetchers"]) >= 1

        after_manager = sidecar_main.get_manager()
        assert after_manager is not before_manager

    reset_config()
