# -*- coding: utf-8 -*-
"""Pydantic v2 API schemas, strict null sanitizers, and volume normalization.

Enforces AGENTS.md architectural constraints:
- Strict Null Preservation: all NaN / inf / -inf / pd.NA / NaT become ``None``
  (JSON ``null``). Never call ``.fillna(0)`` or substitute default zeros.
- Unit Explicitness: stock/ETF ``volume`` is normalized consistently to
  ``shares`` (股) and every response envelope includes ``volume_unit="shares"``
  and ``source``.
"""

from __future__ import annotations

from datetime import date, datetime, timezone
from decimal import Decimal
import math
import re
from typing import Any, Generic, Iterable, Optional, TypeVar

import numpy as np
import pandas as pd
from pydantic import BaseModel, ConfigDict, Field

T = TypeVar("T")

_NULL_STRING_TOKENS = frozenset(
    {"", "-", "--", "nan", "none", "null", "na", "n/a", "nat", "inf", "+inf", "-inf", "infinity", "-infinity"}
)
_LOT_BASED_SOURCES = frozenset({"efinance", "akshare_em", "efinancefetcher", "aksharefetcher"})
_CN_SIX_DIGIT_RE = re.compile(r"^(?:(?:SH|SZ|BJ))?(\d{6})(?:\.(?:SH|SZ|BJ|SS))?$")


# ======================================================================
# Strict Null-Preserving Sanitizers
# ======================================================================

def _is_missing_scalar(value: Any) -> bool:
    """Return True if ``value`` represents a missing, NaN, NaT, or infinite scalar."""
    if value is None:
        return True
    if isinstance(value, bool):
        return False
    if isinstance(value, (float, np.floating)):
        return not math.isfinite(float(value))
    if isinstance(value, Decimal):
        return not value.is_finite()
    if isinstance(value, str):
        return value.strip().lower() in _NULL_STRING_TOKENS
    if value is pd.NA or value is pd.NaT:
        return True
    # Guarded pandas scalar NA check (avoid array truth-value ambiguity)
    if not isinstance(value, (dict, list, tuple, set, pd.DataFrame, pd.Series, np.ndarray)):
        try:
            na_res = pd.isna(value)
            if isinstance(na_res, (bool, np.bool_)) and bool(na_res):
                return True
        except Exception:
            pass
    return False


def clean_float(value: Any) -> Optional[float]:
    """Convert ``value`` to a finite ``float``, or ``None`` if missing/NaN/inf."""
    if _is_missing_scalar(value) or isinstance(value, bool):
        return None
    try:
        if isinstance(value, str):
            text = value.strip().replace(",", "")
            if text.endswith("%"):
                text = text[:-1].strip()
            if text.lower() in _NULL_STRING_TOKENS:
                return None
            num = float(text)
        else:
            num = float(value)
    except (ValueError, TypeError):
        return None
    if not math.isfinite(num):
        return None
    return num


def clean_int(value: Any) -> Optional[int]:
    """Convert ``value`` to a finite ``int``, or ``None`` if missing/NaN/inf."""
    if _is_missing_scalar(value) or isinstance(value, bool):
        return None
    if isinstance(value, (int, np.integer)):
        return int(value)
    fval = clean_float(value)
    if fval is None:
        return None
    return int(round(fval))


def clean_str(value: Any) -> Optional[str]:
    """Convert ``value`` to a stripped non-empty string, or ``None`` if missing."""
    if _is_missing_scalar(value):
        return None
    if isinstance(value, pd.Timestamp):
        return value.isoformat()
    if isinstance(value, datetime):
        return value.isoformat()
    if isinstance(value, date):
        return value.isoformat()
    text = str(value).strip()
    return None if text.lower() in _NULL_STRING_TOKENS else text


def clean_scalar(value: Any) -> Any:
    """Sanitize a single scalar value for JSON/Pydantic serialization."""
    if _is_missing_scalar(value):
        return None
    if isinstance(value, (bool, np.bool_)):
        return bool(value)
    if isinstance(value, (int, np.integer)):
        return int(value)
    if isinstance(value, (float, np.floating)):
        fval = float(value)
        return fval if math.isfinite(fval) else None
    if isinstance(value, Decimal):
        fval = float(value)
        return fval if math.isfinite(fval) else None
    if isinstance(value, pd.Timestamp):
        return value.isoformat()
    if isinstance(value, datetime):
        return value.isoformat()
    if isinstance(value, date):
        return value.isoformat()
    if isinstance(value, str):
        stripped = value.strip()
        return None if stripped.lower() in _NULL_STRING_TOKENS else stripped
    return value


def sanitize_value(value: Any) -> Any:
    """Recursively sanitize dicts, lists, DataFrames, Series, and scalars.

    Guarantees zero ``NaN``, ``inf``, ``-inf``, ``pd.NA``, or ``pd.NaT`` values
    survive anywhere in the returned structure.
    """
    if isinstance(value, pd.DataFrame):
        return sanitize_dataframe(value)
    if isinstance(value, pd.Series):
        return [sanitize_value(item) for item in value.tolist()]
    if isinstance(value, np.ndarray):
        return [sanitize_value(item) for item in value.tolist()]
    if isinstance(value, dict):
        return {str(k): sanitize_value(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, set)):
        return [sanitize_value(item) for item in value]
    return clean_scalar(value)


def sanitize_dict(record: Optional[dict[str, Any]]) -> dict[str, Any]:
    """Return a recursively sanitized copy of ``record`` with strict None preservation."""
    if not record or not isinstance(record, dict):
        return {}
    return {str(k): sanitize_value(v) for k, v in record.items()}


def sanitize_dataframe(df: Optional[pd.DataFrame]) -> list[dict[str, Any]]:
    """Convert a ``pandas.DataFrame`` into strictly null-preserved dict records.

    Never calls ``.fillna(0)``; converts ``NaN``/``inf``/``-inf``/``pd.NA``/``NaT``
    directly to ``None``.
    """
    if df is None or not isinstance(df, pd.DataFrame) or df.empty:
        return []
    records: list[dict[str, Any]] = []
    columns = [str(col) for col in df.columns]
    for row in df.itertuples(index=False, name=None):
        records.append({col: sanitize_value(val) for col, val in zip(columns, row)})
    return records


def normalize_volume_to_shares(
    volume: Any,
    *,
    source: Optional[str] = None,
    stock_code: Optional[str] = None,
    price: Any = None,
    amount: Any = None,
) -> Optional[int]:
    """Normalize stock/ETF trading volume to ``shares`` (股).

    Eastmoney-backed endpoints (``efinance`` / ``akshare_em`` / ``EfinanceFetcher`` /
    ``AkshareFetcher``) report CN A-share and ETF volumes in lots (手 = 100 shares),
    whereas other fetchers already report shares. When ``price`` and ``amount`` are
    present, we cross-check ``amount / price`` against ``volume`` vs ``volume * 100``
    so shares are never double-multiplied and lots are always converted cleanly.
    """
    raw_vol = clean_int(volume)
    if raw_vol is None:
        return None
    if raw_vol <= 0:
        return raw_vol

    src_key = (source or "").strip().lower()
    if src_key not in _LOT_BASED_SOURCES:
        return raw_vol

    # Only apply CN lot->share conversion to 6-digit mainland stock/ETF codes
    code_text = (stock_code or "").strip().upper()
    is_cn_six_digit = bool(_CN_SIX_DIGIT_RE.fullmatch(code_text)) if code_text else True
    if not is_cn_six_digit:
        return raw_vol

    clean_p = clean_float(price)
    clean_a = clean_float(amount)
    if clean_p is not None and clean_p > 0 and clean_a is not None and clean_a > 0:
        implied_shares = clean_a / clean_p
        if implied_shares > 0:
            raw_delta = abs(raw_vol - implied_shares)
            lot_delta = abs(raw_vol * 100 - implied_shares)
            return raw_vol * 100 if lot_delta < raw_delta else raw_vol

    # Fallback when price/amount is unavailable on known Eastmoney CN lot sources
    return raw_vol * 100


def collect_missing_fields(
    payload: dict[str, Any],
    tracked_fields: Iterable[str],
) -> list[str]:
    """Return tracked field names whose values in ``payload`` are ``None``."""
    return [field for field in tracked_fields if payload.get(field) is None]


# ======================================================================
# Unified Envelope & Error Models
# ======================================================================

class ApiResponse(BaseModel, Generic[T]):
    """Standard market-data sidecar response envelope."""

    model_config = ConfigDict(extra="ignore")

    ok: bool = True
    source: Optional[str] = None
    volume_unit: str = "shares"
    fetched_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))
    upstream_commit: Optional[str] = None
    missing_fields: list[str] = Field(default_factory=list)
    data: Optional[T] = None


class ProviderErrorDetail(BaseModel):
    """Structured per-provider error entry for downstream circuit breakers."""

    provider: str
    error: str


class UpstreamFailureResponse(BaseModel):
    """HTTP 502 error payload returned when all upstream providers fail."""

    ok: bool = False
    error: str
    source: Optional[str] = None
    volume_unit: str = "shares"
    fetched_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))
    upstream_commit: Optional[str] = None
    missing_fields: list[str] = Field(default_factory=list)
    provider_errors: list[ProviderErrorDetail] = Field(default_factory=list)


# ======================================================================
# Endpoint Domain Models (all numeric fields strictly Optional)
# ======================================================================

class HealthData(BaseModel):
    status: str
    loaded_fetchers: list[str] = Field(default_factory=list)
    upstream_commit: Optional[str] = None
    reloaded_at: Optional[datetime] = None


class RealtimeQuoteData(BaseModel):
    code: str
    name: Optional[str] = None
    market: Optional[str] = None
    currency: Optional[str] = None
    price: Optional[float] = None
    change_pct: Optional[float] = None
    change_amount: Optional[float] = None
    open_price: Optional[float] = None
    high: Optional[float] = None
    low: Optional[float] = None
    pre_close: Optional[float] = None
    volume: Optional[int] = None
    amount: Optional[float] = None
    volume_ratio: Optional[float] = None
    turnover_rate: Optional[float] = None
    amplitude: Optional[float] = None
    pe_ratio: Optional[float] = None
    pb_ratio: Optional[float] = None
    total_mv: Optional[float] = None
    circ_mv: Optional[float] = None
    provider_timestamp: Optional[str] = None
    quote_date: Optional[str] = None
    is_stale: Optional[bool] = None
    stale_seconds: Optional[int] = None
    fallback_from: Optional[str] = None
    data_quality: Optional[str] = None


class DailyBarItem(BaseModel):
    date: str
    open: Optional[float] = None
    high: Optional[float] = None
    low: Optional[float] = None
    close: Optional[float] = None
    volume: Optional[int] = None
    amount: Optional[float] = None
    pct_chg: Optional[float] = None


class DailyBarsData(BaseModel):
    code: str
    count: int
    bars: list[DailyBarItem] = Field(default_factory=list)


class CapitalFlowData(BaseModel):
    code: str
    status: Optional[str] = None
    stock_flow: dict[str, Any] = Field(default_factory=dict)
    sector_rankings: dict[str, Any] = Field(default_factory=dict)
    source_chain: list[dict[str, Any]] = Field(default_factory=list)
    errors: list[str] = Field(default_factory=list)


class EtfShareChangeItem(BaseModel):
    date: Optional[str] = None
    shares: Optional[float] = None
    share_change: Optional[float] = None
    share_change_pct: Optional[float] = None


class EtfMetricsData(BaseModel):
    code: str
    name: Optional[str] = None
    price: Optional[float] = None
    iopv: Optional[float] = None
    premium_discount_rate: Optional[float] = None
    latest_shares: Optional[float] = None
    total_mv: Optional[float] = None
    circ_mv: Optional[float] = None
    volume: Optional[int] = None
    amount: Optional[float] = None
    recent_share_changes: list[EtfShareChangeItem] = Field(default_factory=list)
    errors: list[str] = Field(default_factory=list)


class MarginBalanceData(BaseModel):
    trade_date: Optional[str] = None
    sse_margin_balance: Optional[float] = None
    szse_margin_balance: Optional[float] = None
    total_margin_balance: Optional[float] = None
    margin_securities_balance: Optional[float] = None
    total_margin_trading_balance: Optional[float] = None


class IndexValuationData(BaseModel):
    code: str
    name: Optional[str] = None
    trade_date: Optional[str] = None
    pe_ttm: Optional[float] = None
    pe_static: Optional[float] = None
    pe_percentile: Optional[float] = None
    pb: Optional[float] = None
    pb_percentile: Optional[float] = None
    sample_count: Optional[int] = None
    margin_balance: Optional[MarginBalanceData] = None
    errors: list[str] = Field(default_factory=list)


class ReloadResultData(BaseModel):
    reloaded_modules: list[str] = Field(default_factory=list)
    loaded_fetchers: list[str] = Field(default_factory=list)
    upstream_commit: Optional[str] = None
    reloaded_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))
