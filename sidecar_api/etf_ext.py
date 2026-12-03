# -*- coding: utf-8 -*-
"""AkShare-based market-data extensions for ETF metrics and index valuation.

Provides two timeout-protected, exception-guarded helpers:
1. ``fetch_etf_metrics``: realtime IOPV, premium/discount rate, and recent
   exchange-traded share changes for onshore ETFs (e.g., ``563360``, ``159915``).
2. ``fetch_index_valuation``: current PE/PB valuation, historical percentiles,
   and latest two-market (SSE + SZSE) margin balance for broad-based indices
   (e.g., ``000300``, ``000905``, ``399006``).

Strict Null Preservation: every missing, NaN, inf, -inf, or pd.NA value is
converted to ``None`` (never filled with ``0``).
"""

from __future__ import annotations

from datetime import date, datetime, timedelta
import logging
import re
from threading import Thread
import time
from typing import Any, Callable, Optional, Tuple

import pandas as pd

from sidecar_api.config import get_config
from sidecar_api.schemas import (
    EtfMetricsData,
    EtfShareChangeItem,
    IndexValuationData,
    MarginBalanceData,
    clean_float,
    clean_str,
    collect_missing_fields,
    normalize_volume_to_shares,
    sanitize_dataframe,
)

logger = logging.getLogger(__name__)


class EtfExtensionError(RuntimeError):
    """Raised when all providers fail for an ETF or index valuation extension."""

    def __init__(self, message: str, provider_errors: Optional[list[dict[str, str]]] = None):
        super().__init__(message)
        self.message = message
        self.provider_errors = provider_errors or []


def _run_with_timeout(
    func: Callable[..., Any],
    *args: Any,
    timeout_seconds: float,
    label: str,
    **kwargs: Any,
) -> Any:
    """Execute a blocking ``akshare`` call in a daemon thread with bounded timeout."""
    timeout = max(0.1, float(timeout_seconds))
    result_box: dict[str, Any] = {}
    error_box: dict[str, BaseException] = {}

    def _worker() -> None:
        try:
            result_box["value"] = func(*args, **kwargs)
        except BaseException as exc:  # pragma: no cover - captured for caller
            error_box["error"] = exc

    thread = Thread(target=_worker, daemon=True, name=f"etf-ext-{label}")
    thread.start()
    thread.join(timeout=timeout)
    if thread.is_alive():
        raise TimeoutError(f"{label} timed out after {timeout:.1f}s")
    if "error" in error_box:
        raise error_box["error"]
    return result_box.get("value")


def _normalize_six_digit_code(raw_code: str) -> str:
    """Extract a 6-digit CN security/index code from common prefix/suffix forms."""
    text = (raw_code or "").strip().upper()
    m = re.fullmatch(r"(?:SH|SZ|BJ|CSI)?(\d{6})(?:\.(?:SH|SZ|BJ|CSI|SS))?", text)
    if m:
        return m.group(1)
    return text


def _pick_first_present(row: dict[str, Any], candidates: tuple[str, ...]) -> Any:
    """Return the first non-None value from ``row`` matching ``candidates``."""
    for key in candidates:
        if key in row and row[key] is not None:
            return row[key]
    return None


def _compute_percentile(series: list[float], current_value: Optional[float]) -> Optional[float]:
    """Compute historical percentile (0.0 ~ 100.0) of ``current_value`` within ``series``."""
    if current_value is None or not series:
        return None
    less_or_equal = sum(1 for v in series if v <= current_value)
    return round((less_or_equal / len(series)) * 100.0, 2)


def _recent_weekdays(count: int, *, anchor: Optional[date] = None) -> list[date]:
    """Return ``count`` most recent Mon-Fri dates up to ``anchor`` (oldest first)."""
    cur = anchor or date.today()
    days_list: list[date] = []
    while len(days_list) < max(1, count):
        if cur.weekday() < 5:
            days_list.append(cur)
        cur -= timedelta(days=1)
    days_list.reverse()
    return days_list


# ======================================================================
# 1. Onshore ETF Metrics: Realtime IOPV, Premium/Discount, Share Changes
# ======================================================================

def _extract_etf_row(df: Optional[pd.DataFrame], code6: str, code_cols: tuple[str, ...]) -> Optional[dict[str, Any]]:
    records = sanitize_dataframe(df)
    for row in records:
        for col in code_cols:
            raw_val = row.get(col)
            if raw_val is None:
                continue
            normalized = _normalize_six_digit_code(str(raw_val).split(".")[0].zfill(6))
            if normalized == code6:
                return row
    return None


def _fetch_etf_share_history_sse(
    ak: Any,
    code6: str,
    days: int,
    deadline: float,
    provider_errors: list[dict[str, str]],
) -> list[EtfShareChangeItem]:
    """Fetch recent daily SSE ETF share counts using ``ak.fund_etf_scale_sse``."""
    snapshots: list[Tuple[str, float]] = []
    target_days = max(2, min(days, 10))
    candidate_dates = _recent_weekdays(target_days + 2)
    per_call_cap = 8.0

    for d in candidate_dates:
        remaining = deadline - time.monotonic()
        if remaining <= 0.5:
            provider_errors.append({"provider": "akshare.fund_etf_scale_sse", "error": "timeout budget exhausted"})
            break
        date_str = d.strftime("%Y%m%d")
        try:
            df = _run_with_timeout(
                ak.fund_etf_scale_sse,
                date=date_str,
                timeout_seconds=min(per_call_cap, remaining),
                label=f"fund_etf_scale_sse_{date_str}",
            )
            row = _extract_etf_row(df, code6, ("基金代码", "代码", "SEC_CODE"))
            if row is None:
                continue
            shares = clean_float(_pick_first_present(row, ("基金份额", "最新份额", "TOT_VOL")))
            if shares is not None:
                row_date = clean_str(_pick_first_present(row, ("统计日期", "日期"))) or d.isoformat()
                snapshots.append((row_date, shares))
        except Exception as exc:
            provider_errors.append({"provider": "akshare.fund_etf_scale_sse", "error": f"{date_str}: {exc}"})

    # Deduplicate by date and keep most recent ``days`` entries
    by_date: dict[str, float] = {}
    for dt_str, sh in snapshots:
        by_date[dt_str] = sh
    ordered = sorted(by_date.items(), key=lambda kv: kv[0])[-days:]

    items: list[EtfShareChangeItem] = []
    prev_shares: Optional[float] = None
    for dt_str, shares in ordered:
        change: Optional[float] = None
        change_pct: Optional[float] = None
        if prev_shares is not None:
            change = round(shares - prev_shares, 2)
            if prev_shares > 0:
                change_pct = round((change / prev_shares) * 100.0, 4)
        items.append(
            EtfShareChangeItem(
                date=dt_str,
                shares=shares,
                share_change=change,
                share_change_pct=change_pct,
            )
        )
        prev_shares = shares
    return items


def _fetch_etf_share_snapshot_szse(
    ak: Any,
    code6: str,
    deadline: float,
    provider_errors: list[dict[str, str]],
) -> list[EtfShareChangeItem]:
    """Fetch latest SZSE ETF share scale via ``ak.fund_etf_scale_szse``."""
    remaining = deadline - time.monotonic()
    if remaining <= 0.5:
        provider_errors.append({"provider": "akshare.fund_etf_scale_szse", "error": "timeout budget exhausted"})
        return []
    try:
        df = _run_with_timeout(
            ak.fund_etf_scale_szse,
            timeout_seconds=remaining,
            label="fund_etf_scale_szse",
        )
        row = _extract_etf_row(df, code6, ("基金代码", "代码"))
        if row is None:
            return []
        shares = clean_float(_pick_first_present(row, ("基金份额", "当前规模(份)", "最新份额")))
        if shares is None:
            return []
        snap_date = clean_str(_pick_first_present(row, ("统计日期", "日期", "上市日期"))) or date.today().isoformat()
        return [
            EtfShareChangeItem(
                date=snap_date,
                shares=shares,
                share_change=None,
                share_change_pct=None,
            )
        ]
    except Exception as exc:
        provider_errors.append({"provider": "akshare.fund_etf_scale_szse", "error": str(exc)})
        return []


def fetch_etf_metrics(
    code: str,
    *,
    days: int = 5,
    timeout_seconds: Optional[float] = None,
) -> tuple[EtfMetricsData, str, list[str]]:
    """Fetch realtime IOPV, premium/discount rate, and recent share changes for an ETF.

    Returns:
        ``(EtfMetricsData, source_name, missing_fields)``

    Raises:
        ``EtfExtensionError`` when all underlying AkShare providers fail.
    """
    import akshare as ak

    cfg = get_config()
    total_timeout = float(timeout_seconds if timeout_seconds is not None else cfg.request_timeout_seconds)
    deadline = time.monotonic() + max(1.0, total_timeout)
    code6 = _normalize_six_digit_code(code)

    provider_errors: list[dict[str, str]] = []
    sources_used: list[str] = []

    name: Optional[str] = None
    price: Optional[float] = None
    iopv: Optional[float] = None
    premium_discount_rate: Optional[float] = None
    latest_shares: Optional[float] = None
    total_mv: Optional[float] = None
    circ_mv: Optional[float] = None
    volume: Optional[int] = None
    amount: Optional[float] = None

    # 1. Primary realtime ETF spot (Eastmoney via AkShare)
    remaining = deadline - time.monotonic()
    if remaining > 0.5:
        try:
            spot_df = _run_with_timeout(
                ak.fund_etf_spot_em,
                timeout_seconds=min(remaining * 0.6, remaining),
                label="fund_etf_spot_em",
            )
            row = _extract_etf_row(spot_df, code6, ("代码", "基金代码"))
            if row is not None:
                sources_used.append("akshare.fund_etf_spot_em")
                name = clean_str(_pick_first_present(row, ("名称", "基金名称")))
                price = clean_float(_pick_first_present(row, ("最新价", "现价", "收盘")))
                iopv = clean_float(_pick_first_present(row, ("IOPV实时估值", "IOPV", "估值")))
                raw_discount = clean_float(_pick_first_present(row, ("基金折价率", "折溢价率", "溢价率")))
                latest_shares = clean_float(_pick_first_present(row, ("最新份额", "基金份额")))
                total_mv = clean_float(_pick_first_present(row, ("总市值",)))
                circ_mv = clean_float(_pick_first_present(row, ("流通市值",)))
                amount = clean_float(_pick_first_present(row, ("成交额",)))
                volume = normalize_volume_to_shares(
                    _pick_first_present(row, ("成交量",)),
                    source="akshare_em",
                    stock_code=code6,
                    price=price,
                    amount=amount,
                )
                if price is not None and iopv is not None and iopv > 0:
                    premium_discount_rate = round(((price - iopv) / iopv) * 100.0, 4)
                elif raw_discount is not None:
                    premium_discount_rate = raw_discount
            else:
                provider_errors.append(
                    {"provider": "akshare.fund_etf_spot_em", "error": f"ETF {code6} not found in spot table"}
                )
        except Exception as exc:
            provider_errors.append({"provider": "akshare.fund_etf_spot_em", "error": str(exc)})

    # 2. Fallback realtime ETF spot (THS via AkShare) when EM spot did not return price/IOPV
    if price is None and iopv is None:
        remaining = deadline - time.monotonic()
        if remaining > 0.5:
            try:
                ths_df = _run_with_timeout(
                    ak.fund_etf_spot_ths,
                    timeout_seconds=min(remaining * 0.6, remaining),
                    label="fund_etf_spot_ths",
                )
                row = _extract_etf_row(ths_df, code6, ("基金代码", "代码"))
                if row is not None:
                    sources_used.append("akshare.fund_etf_spot_ths")
                    name = name or clean_str(_pick_first_present(row, ("基金名称", "名称")))
                    price = clean_float(_pick_first_present(row, ("最新价", "当前-单位净值", "市价")))
                    iopv = clean_float(_pick_first_present(row, ("IOPV", "估算净值", "最新-估算值", "当前-单位净值")))
                    if price is not None and iopv is not None and iopv > 0:
                        premium_discount_rate = round(((price - iopv) / iopv) * 100.0, 4)
                else:
                    provider_errors.append(
                        {"provider": "akshare.fund_etf_spot_ths", "error": f"ETF {code6} not found in THS table"}
                    )
            except Exception as exc:
                provider_errors.append({"provider": "akshare.fund_etf_spot_ths", "error": str(exc)})

    # 3. Recent exchange-traded share changes (SSE / SZSE)
    recent_share_changes: list[EtfShareChangeItem] = []
    if code6.startswith("5"):
        recent_share_changes = _fetch_etf_share_history_sse(ak, code6, days, deadline, provider_errors)
        if recent_share_changes:
            sources_used.append("akshare.fund_etf_scale_sse")
    elif code6.startswith(("15", "16")):
        recent_share_changes = _fetch_etf_share_snapshot_szse(ak, code6, deadline, provider_errors)
        if recent_share_changes:
            sources_used.append("akshare.fund_etf_scale_szse")

    if latest_shares is None and recent_share_changes:
        latest_shares = recent_share_changes[-1].shares
    elif latest_shares is not None and not recent_share_changes:
        recent_share_changes = [
            EtfShareChangeItem(
                date=date.today().isoformat(),
                shares=latest_shares,
                share_change=None,
                share_change_pct=None,
            )
        ]

    has_any_metric = any(
        val is not None
        for val in (price, iopv, premium_discount_rate, latest_shares, volume, amount)
    ) or bool(recent_share_changes)

    if not has_any_metric:
        raise EtfExtensionError(
            f"All ETF metric providers failed for {code6}",
            provider_errors=provider_errors or [{"provider": "akshare", "error": "no data returned"}],
        )

    data = EtfMetricsData(
        code=code6,
        name=name,
        price=price,
        iopv=iopv,
        premium_discount_rate=premium_discount_rate,
        latest_shares=latest_shares,
        total_mv=total_mv,
        circ_mv=circ_mv,
        volume=volume,
        amount=amount,
        recent_share_changes=recent_share_changes,
        errors=[f"{e['provider']}: {e['error']}" for e in provider_errors],
    )
    tracked = ("price", "iopv", "premium_discount_rate", "latest_shares", "volume", "amount")
    missing_fields = collect_missing_fields(data.model_dump(), tracked)
    if not data.recent_share_changes:
        missing_fields.append("recent_share_changes")

    source_label = "+".join(dict.fromkeys(sources_used)) if sources_used else "akshare"
    return data, source_label, missing_fields


# ======================================================================
# 2. Broad-Based Index PE/PB Valuation + Percentiles & Margin Balance
# ======================================================================

# Map normalized 6-digit code -> (display_name, lg_mode, lg_symbol)
# lg_mode: "index" uses stock_index_pe_lg/pb_lg; "market" uses stock_market_pe_lg/pb_lg
_INDEX_VALUATION_REGISTRY: dict[str, tuple[str, str, str]] = {
    "000300": ("沪深300", "index", "沪深300"),
    "000905": ("中证500", "index", "中证500"),
    "000852": ("中证1000", "index", "中证1000"),
    "000016": ("上证50", "index", "上证50"),
    "000010": ("上证180", "index", "上证180"),
    "000009": ("上证380", "index", "上证380"),
    "000015": ("上证红利", "index", "上证红利"),
    "000903": ("中证100", "index", "中证100"),
    "000906": ("中证800", "index", "中证800"),
    "399324": ("深证红利", "index", "深证红利"),
    "399330": ("深证100", "index", "深证100"),
    "399673": ("创业板50", "index", "创业板50"),
    "399006": ("创业板指", "market", "创业板"),
    "000001": ("上证指数", "market", "上证"),
    "399001": ("深证成指", "market", "深证"),
    "000688": ("科创50", "market", "科创版"),
}

_NAME_TO_INDEX_CODE: dict[str, str] = {
    meta[0]: code for code, meta in _INDEX_VALUATION_REGISTRY.items()
}


def _resolve_index_spec(raw_code: str) -> tuple[str, str, Optional[str], Optional[str]]:
    """Return ``(code6, display_name, lg_mode, lg_symbol)``."""
    stripped = (raw_code or "").strip()
    if stripped in _NAME_TO_INDEX_CODE:
        code6 = _NAME_TO_INDEX_CODE[stripped]
    else:
        code6 = _normalize_six_digit_code(stripped)
    meta = _INDEX_VALUATION_REGISTRY.get(code6)
    if meta is not None:
        return code6, meta[0], meta[1], meta[2]
    return code6, stripped, None, None


def _fetch_two_market_margin_balance(
    ak: Any,
    deadline: float,
    provider_errors: list[dict[str, str]],
) -> tuple[Optional[MarginBalanceData], Optional[str]]:
    """Fetch latest SSE + SZSE margin balance (两市最新融资余额)."""
    sse_balance: Optional[float] = None
    sse_total_mt: Optional[float] = None
    sse_date: Optional[str] = None
    szse_balance: Optional[float] = None
    szse_sec_balance: Optional[float] = None
    szse_total_mt: Optional[float] = None
    szse_date: Optional[str] = None
    sources: list[str] = []

    today = date.today()
    start_str = (today - timedelta(days=14)).strftime("%Y%m%d")
    end_str = today.strftime("%Y%m%d")

    # 1. SSE margin summary
    remaining = deadline - time.monotonic()
    if remaining > 0.5:
        try:
            sse_df = _run_with_timeout(
                ak.stock_margin_sse,
                start_date=start_str,
                end_date=end_str,
                timeout_seconds=min(8.0, remaining),
                label="stock_margin_sse",
            )
            sse_rows = sanitize_dataframe(sse_df)
            if sse_rows:
                # Pick latest row by date column if present
                sse_rows.sort(key=lambda r: str(_pick_first_present(r, ("信用交易日期", "日期")) or ""))
                latest_sse = sse_rows[-1]
                sse_balance = clean_float(_pick_first_present(latest_sse, ("融资余额",)))
                sse_total_mt = clean_float(_pick_first_present(latest_sse, ("融资融券余额",)))
                sse_date = clean_str(_pick_first_present(latest_sse, ("信用交易日期", "日期")))
                if sse_balance is not None:
                    sources.append("akshare.stock_margin_sse")
        except Exception as exc:
            provider_errors.append({"provider": "akshare.stock_margin_sse", "error": str(exc)})

    # 2. SZSE margin summary (walk back recent weekdays to handle weekends/holidays)
    for d in reversed(_recent_weekdays(5, anchor=today)):
        remaining = deadline - time.monotonic()
        if remaining <= 0.5:
            break
        d_str = d.strftime("%Y%m%d")
        try:
            szse_df = _run_with_timeout(
                ak.stock_margin_szse,
                date=d_str,
                timeout_seconds=min(6.0, remaining),
                label=f"stock_margin_szse_{d_str}",
            )
            szse_rows = sanitize_dataframe(szse_df)
            if szse_rows:
                latest_sz = szse_rows[-1]
                sz_bal = clean_float(_pick_first_present(latest_sz, ("融资余额",)))
                if sz_bal is not None:
                    # SZSE API returns values in 亿元 when < 1e8, normalize to 元
                    scale = 1e8 if sz_bal < 1e8 else 1.0
                    szse_balance = round(sz_bal * scale, 2)
                    raw_sec = clean_float(_pick_first_present(latest_sz, ("融券余额",)))
                    szse_sec_balance = round(raw_sec * scale, 2) if raw_sec is not None else None
                    raw_mt = clean_float(_pick_first_present(latest_sz, ("融资融券余额",)))
                    szse_total_mt = round(raw_mt * scale, 2) if raw_mt is not None else None
                    szse_date = d.isoformat()
                    sources.append("akshare.stock_margin_szse")
                    break
        except Exception as exc:
            provider_errors.append({"provider": "akshare.stock_margin_szse", "error": f"{d_str}: {exc}"})

    if sse_balance is not None or szse_balance is not None:
        total_margin = (
            round(sse_balance + szse_balance, 2)
            if (sse_balance is not None and szse_balance is not None)
            else None
        )
        total_mt = (
            round(sse_total_mt + szse_total_mt, 2)
            if (sse_total_mt is not None and szse_total_mt is not None)
            else None
        )
        margin_data = MarginBalanceData(
            trade_date=sse_date or szse_date,
            sse_margin_balance=sse_balance,
            szse_margin_balance=szse_balance,
            total_margin_balance=total_margin,
            margin_securities_balance=szse_sec_balance,
            total_margin_trading_balance=total_mt,
        )
        return margin_data, "+".join(dict.fromkeys(sources))

    # 3. Fallback: Eastmoney aggregate margin account info
    remaining = deadline - time.monotonic()
    if remaining > 0.5:
        try:
            acc_df = _run_with_timeout(
                ak.stock_margin_account_info,
                timeout_seconds=min(10.0, remaining),
                label="stock_margin_account_info",
            )
            rows = sanitize_dataframe(acc_df)
            if rows:
                latest = rows[-1]
                raw_fin = clean_float(_pick_first_present(latest, ("融资余额",)))
                raw_sec = clean_float(_pick_first_present(latest, ("融券余额",)))
                if raw_fin is not None:
                    # Eastmoney account info reports in 亿元 (< 1e8) -> normalize to 元
                    scale = 1e8 if raw_fin < 1e8 else 1.0
                    total_fin = round(raw_fin * scale, 2)
                    total_sec = round(raw_sec * scale, 2) if raw_sec is not None else None
                    total_mt = round(total_fin + total_sec, 2) if total_sec is not None else None
                    return (
                        MarginBalanceData(
                            trade_date=clean_str(_pick_first_present(latest, ("日期",))),
                            sse_margin_balance=None,
                            szse_margin_balance=None,
                            total_margin_balance=total_fin,
                            margin_securities_balance=total_sec,
                            total_margin_trading_balance=total_mt,
                        ),
                        "akshare.stock_margin_account_info",
                    )
        except Exception as exc:
            provider_errors.append({"provider": "akshare.stock_margin_account_info", "error": str(exc)})

    return None, None


def fetch_index_valuation(
    code: str,
    *,
    timeout_seconds: Optional[float] = None,
) -> tuple[IndexValuationData, str, list[str]]:
    """Fetch broad-based index PE/PB valuation, historical percentiles & margin balance.

    Returns:
        ``(IndexValuationData, source_name, missing_fields)``

    Raises:
        ``EtfExtensionError`` when all valuation and margin providers fail.
    """
    import akshare as ak

    cfg = get_config()
    total_timeout = float(timeout_seconds if timeout_seconds is not None else cfg.request_timeout_seconds)
    deadline = time.monotonic() + max(1.0, total_timeout)
    code6, display_name, lg_mode, lg_symbol = _resolve_index_spec(code)

    provider_errors: list[dict[str, str]] = []
    sources_used: list[str] = []

    trade_date: Optional[str] = None
    pe_ttm: Optional[float] = None
    pe_static: Optional[float] = None
    pe_percentile: Optional[float] = None
    pb: Optional[float] = None
    pb_percentile: Optional[float] = None
    sample_count: Optional[int] = None

    # 1. Legulegu PE & PB series
    if lg_mode and lg_symbol:
        pe_fn = ak.stock_index_pe_lg if lg_mode == "index" else ak.stock_market_pe_lg
        pb_fn = ak.stock_index_pb_lg if lg_mode == "index" else ak.stock_market_pb_lg
        pe_provider = f"akshare.{pe_fn.__name__}"
        pb_provider = f"akshare.{pb_fn.__name__}"

        remaining = deadline - time.monotonic()
        if remaining > 0.5:
            try:
                pe_df = _run_with_timeout(
                    pe_fn,
                    symbol=lg_symbol,
                    timeout_seconds=min(10.0, remaining),
                    label=pe_fn.__name__,
                )
                pe_rows = sanitize_dataframe(pe_df)
                if pe_rows:
                    pe_rows.sort(key=lambda r: str(_pick_first_present(r, ("日期", "date")) or ""))
                    latest = pe_rows[-1]
                    trade_date = clean_str(_pick_first_present(latest, ("日期", "date"))) or trade_date
                    pe_ttm = clean_float(
                        _pick_first_present(latest, ("滚动市盈率", "平均市盈率", "市盈率", "等权滚动市盈率"))
                    )
                    pe_static = clean_float(_pick_first_present(latest, ("静态市盈率", "等权静态市盈率")))
                    # Extract finite historical series for percentile calculation
                    hist_pe = [
                        v
                        for r in pe_rows
                        if (
                            v := clean_float(
                                _pick_first_present(r, ("滚动市盈率", "平均市盈率", "市盈率", "等权滚动市盈率"))
                            )
                        )
                        is not None
                    ]
                    if hist_pe:
                        sample_count = len(hist_pe)
                        pe_percentile = _compute_percentile(hist_pe, pe_ttm)
                    if pe_ttm is not None or pe_static is not None:
                        sources_used.append(pe_provider)
            except Exception as exc:
                provider_errors.append({"provider": pe_provider, "error": str(exc)})

        remaining = deadline - time.monotonic()
        if remaining > 0.5:
            try:
                pb_df = _run_with_timeout(
                    pb_fn,
                    symbol=lg_symbol,
                    timeout_seconds=min(10.0, remaining),
                    label=pb_fn.__name__,
                )
                pb_rows = sanitize_dataframe(pb_df)
                if pb_rows:
                    pb_rows.sort(key=lambda r: str(_pick_first_present(r, ("日期", "date")) or ""))
                    latest_pb = pb_rows[-1]
                    trade_date = trade_date or clean_str(_pick_first_present(latest_pb, ("日期", "date")))
                    pb = clean_float(_pick_first_present(latest_pb, ("市净率", "等权市净率", "市净率中位数")))
                    hist_pb = [
                        v
                        for r in pb_rows
                        if (v := clean_float(_pick_first_present(r, ("市净率", "等权市净率", "市净率中位数"))))
                        is not None
                    ]
                    if hist_pb:
                        sample_count = sample_count or len(hist_pb)
                        pb_percentile = _compute_percentile(hist_pb, pb)
                    if pb is not None:
                        sources_used.append(pb_provider)
            except Exception as exc:
                provider_errors.append({"provider": pb_provider, "error": str(exc)})

    # 2. CSIndex fallback when PE is still missing
    if pe_ttm is None and pe_static is None:
        remaining = deadline - time.monotonic()
        if remaining > 0.5:
            try:
                cs_df = _run_with_timeout(
                    ak.index_value_csindex,
                    symbol=code6,
                    timeout_seconds=min(10.0, remaining),
                    label="index_value_csindex",
                )
                cs_rows = sanitize_dataframe(cs_df)
                if cs_rows:
                    cs_rows.sort(key=lambda r: str(_pick_first_present(r, ("日期",)) or ""))
                    latest_cs = cs_rows[-1]
                    trade_date = trade_date or clean_str(_pick_first_present(latest_cs, ("日期",)))
                    pe_ttm = clean_float(_pick_first_present(latest_cs, ("市盈率2", "市盈率1")))
                    pe_static = clean_float(_pick_first_present(latest_cs, ("市盈率1",)))
                    hist_cs = [
                        v
                        for r in cs_rows
                        if (v := clean_float(_pick_first_present(r, ("市盈率2", "市盈率1")))) is not None
                    ]
                    if hist_cs:
                        sample_count = sample_count or len(hist_cs)
                        pe_percentile = _compute_percentile(hist_cs, pe_ttm)
                    if pe_ttm is not None or pe_static is not None:
                        sources_used.append("akshare.index_value_csindex")
            except Exception as exc:
                provider_errors.append({"provider": "akshare.index_value_csindex", "error": str(exc)})

    # 3. Two-market latest margin balance
    margin_balance, margin_source = _fetch_two_market_margin_balance(ak, deadline, provider_errors)
    if margin_source:
        sources_used.append(margin_source)

    has_any_valuation = any(
        val is not None for val in (pe_ttm, pe_static, pb)
    ) or (margin_balance is not None)

    if not has_any_valuation:
        raise EtfExtensionError(
            f"All index valuation & margin providers failed for {code6}",
            provider_errors=provider_errors or [{"provider": "akshare", "error": "no data returned"}],
        )

    data = IndexValuationData(
        code=code6,
        name=display_name,
        trade_date=trade_date,
        pe_ttm=pe_ttm,
        pe_static=pe_static,
        pe_percentile=pe_percentile,
        pb=pb,
        pb_percentile=pb_percentile,
        sample_count=sample_count,
        margin_balance=margin_balance,
        errors=[f"{e['provider']}: {e['error']}" for e in provider_errors],
    )
    tracked = ("pe_ttm", "pe_percentile", "pb", "pb_percentile", "margin_balance")
    missing_fields = collect_missing_fields(data.model_dump(), tracked)
    source_label = "+".join(dict.fromkeys(sources_used)) if sources_used else "akshare"
    return data, source_label, missing_fields
