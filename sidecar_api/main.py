# -*- coding: utf-8 -*-
"""FastAPI HTTP server for dsa-data-sidecar.

Exposes synchronous (threadpool-executed) market-data endpoints backed by
``data_provider.DataFetcherManager`` and ``sidecar_api.etf_ext``, plus an
authenticated hot-reload endpoint ``POST /internal/reload``.
"""

from __future__ import annotations

from contextlib import asynccontextmanager
from datetime import datetime, timezone
from functools import wraps
import hmac
import importlib
import ipaddress
import logging
from pathlib import Path
import re
import sys
import threading
from typing import Any, Optional

from fastapi import FastAPI, Query, Request
from fastapi.responses import JSONResponse

from sidecar_api.config import get_config, reset_config
from sidecar_api.etf_ext import EtfExtensionError, fetch_etf_metrics, fetch_index_valuation
from sidecar_api.schemas import (
    ApiResponse,
    CapitalFlowData,
    DailyBarItem,
    DailyBarsData,
    EtfMetricsData,
    HealthData,
    IndexValuationData,
    ProviderErrorDetail,
    RealtimeQuoteData,
    ReloadResultData,
    UpstreamFailureResponse,
    clean_float,
    clean_int,
    clean_str,
    collect_missing_fields,
    normalize_volume_to_shares,
    sanitize_dataframe,
    sanitize_dict,
)

logger = logging.getLogger(__name__)

REPO_ROOT = Path(__file__).resolve().parent.parent
UPSTREAM_COMMIT_FILE = REPO_ROOT / ".upstream_commit"

# Global re-entrant locks guarding module hot-reload / manager swap and baostock calls
RELOAD_LOCK = threading.RLock()
BAOSTOCK_LOCK = threading.RLock()

_manager: Optional[Any] = None
_upstream_commit: Optional[str] = None
_reloaded_at: Optional[datetime] = None


# ======================================================================
# Global State & Thread-Safety Helpers
# ======================================================================

def read_upstream_commit(path: Path = UPSTREAM_COMMIT_FILE) -> Optional[str]:
    """Read the recorded upstream commit SHA from ``.upstream_commit``."""
    try:
        if path.exists():
            text = path.read_text(encoding="utf-8").strip()
            return text or None
    except OSError as exc:
        logger.warning("[sidecar] Failed to read %s: %s", path, exc)
    return None


def _guard_baostock_fetcher(manager: Any) -> None:
    """Wrap BaostockFetcher methods with ``BAOSTOCK_LOCK`` to prevent socket races."""
    fetchers = getattr(manager, "_fetchers", None)
    if not isinstance(fetchers, list):
        return
    for fetcher in fetchers:
        if getattr(fetcher, "name", "") != "BaostockFetcher":
            continue
        if getattr(fetcher, "_sidecar_baostock_locked", False):
            continue
        for method_name in (
            "get_daily_data",
            "_fetch_raw_data",
            "get_stock_name",
            "get_main_indices",
            "get_realtime_quote",
            "get_market_stats",
        ):
            orig = getattr(fetcher, method_name, None)
            if callable(orig):
                @wraps(orig)
                def _locked_method(*args: Any, __orig=orig, **kwargs: Any) -> Any:
                    with BAOSTOCK_LOCK:
                        return __orig(*args, **kwargs)

                setattr(fetcher, method_name, _locked_method)
        setattr(fetcher, "_sidecar_baostock_locked", True)


def _create_manager() -> Any:
    """Instantiate a fresh ``DataFetcherManager`` with baostock lock protection."""
    import data_provider

    manager = data_provider.DataFetcherManager()
    _guard_baostock_fetcher(manager)
    return manager


def get_manager() -> Any:
    """Return the active global ``DataFetcherManager`` singleton (lazy-initialized if needed)."""
    global _manager, _upstream_commit, _reloaded_at
    if _manager is not None:
        return _manager
    with RELOAD_LOCK:
        if _manager is None:
            _manager = _create_manager()
            _upstream_commit = read_upstream_commit()
            _reloaded_at = datetime.now(timezone.utc)
        return _manager


def _get_loaded_fetchers(manager: Any) -> list[str]:
    available = getattr(manager, "available_fetchers", None)
    if isinstance(available, (list, tuple)):
        return [str(name) for name in available]
    fetchers = getattr(manager, "_fetchers", [])
    return [str(getattr(f, "name", type(f).__name__)) for f in fetchers]


def _parse_provider_errors(exc: BaseException, fallback_provider: str = "data_provider") -> list[ProviderErrorDetail]:
    """Extract per-provider failure lines from ``DataFetchError`` or generic exceptions."""
    text = str(exc or "").strip()
    details: list[ProviderErrorDetail] = []
    # Matches patterns like "[EfinanceFetcher] reason", "- [AkshareFetcher]: reason", "TushareFetcher: reason"
    line_pattern = re.compile(r"^\s*(?:[-*•]\s*)?(?:\[([^\]]+)\]|([A-Za-z0-9_.-]+Fetcher))\s*[:：-]?\s*(.+)$")
    for line in text.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        match = line_pattern.match(stripped)
        if match:
            provider = (match.group(1) or match.group(2) or fallback_provider).strip()
            reason = match.group(3).strip()
            details.append(ProviderErrorDetail(provider=provider, error=reason))
    if not details:
        details.append(ProviderErrorDetail(provider=fallback_provider, error=text or type(exc).__name__))
    return details


def _bad_gateway(
    message: str,
    provider_errors: list[ProviderErrorDetail],
    *,
    source: Optional[str] = None,
) -> JSONResponse:
    """Build a standard HTTP 502 JSON response for downstream Rust circuit breakers."""
    payload = UpstreamFailureResponse(
        ok=False,
        error=message,
        source=source,
        volume_unit="shares",
        fetched_at=datetime.now(timezone.utc),
        upstream_commit=_upstream_commit or read_upstream_commit(),
        missing_fields=[],
        provider_errors=provider_errors,
    )
    return JSONResponse(status_code=502, content=payload.model_dump(mode="json"))


# ======================================================================
# Internal Reload Authorization & Atomic Hot Reload
# ======================================================================

def _is_loopback_host(host: Optional[str]) -> bool:
    if not host:
        return False
    cleaned = host.strip().lower()
    if cleaned == "localhost":
        return True
    try:
        return ipaddress.ip_address(cleaned).is_loopback
    except ValueError:
        return False


def _is_reload_authorized(request: Request) -> bool:
    """Allow reload if client is loopback OR header matches ``SIDECAR_INTERNAL_TOKEN``."""
    client_host = request.client.host if request.client else None
    if _is_loopback_host(client_host):
        return True

    expected_token = (get_config().sidecar_internal_token or "").strip()
    if not expected_token:
        return False

    header_token = (request.headers.get("x-internal-token") or "").strip()
    if not header_token:
        auth_header = (request.headers.get("authorization") or "").strip()
        if auth_header.lower().startswith("bearer "):
            header_token = auth_header[7:].strip()

    if not header_token:
        return False
    return hmac.compare_digest(header_token, expected_token)


def _reload_data_provider_modules() -> list[str]:
    """Reload all loaded ``data_provider`` modules in dependency-safe order."""
    # Core modules must be reloaded before fetchers and package __init__
    preferred_order = [
        "data_provider.realtime_types",
        "data_provider.us_index_mapping",
        "data_provider.fundamental_adapter",
        "data_provider.yfinance_fundamental_adapter",
        "data_provider.futu_fundamental_adapter",
        "data_provider.base",
    ]
    loaded_dp_modules = [
        name
        for name, mod in list(sys.modules.items())
        if mod is not None and (name == "data_provider" or name.startswith("data_provider."))
    ]

    ordered: list[str] = []
    for name in preferred_order:
        if name in loaded_dp_modules:
            ordered.append(name)
    for name in sorted(loaded_dp_modules):
        if name not in ordered and name != "data_provider":
            ordered.append(name)
    if "data_provider" in loaded_dp_modules:
        ordered.append("data_provider")

    reloaded: list[str] = []
    for mod_name in ordered:
        mod = sys.modules.get(mod_name)
        if mod is not None:
            importlib.reload(mod)
            reloaded.append(mod_name)
    return reloaded


# ======================================================================
# FastAPI Lifespan & App Definition
# ======================================================================

@asynccontextmanager
async def lifespan(_app: FastAPI):
    """Initialize global ``DataFetcherManager`` on startup and close cleanly on shutdown."""
    global _manager, _upstream_commit, _reloaded_at
    with RELOAD_LOCK:
        _upstream_commit = read_upstream_commit()
        _manager = _create_manager()
        _reloaded_at = datetime.now(timezone.utc)
        logger.info(
            "[sidecar] Initialized DataFetcherManager with fetchers=%s upstream_commit=%s",
            _get_loaded_fetchers(_manager),
            _upstream_commit,
        )
    try:
        yield
    finally:
        with RELOAD_LOCK, BAOSTOCK_LOCK:
            if _manager is not None and hasattr(_manager, "close"):
                try:
                    _manager.close()
                except Exception as exc:
                    logger.warning("[sidecar] Error while closing DataFetcherManager: %s", exc)
            _manager = None


app = FastAPI(
    title="dsa-data-sidecar",
    description="Decoupled market-data HTTP sidecar extracted from daily_stock_analysis/data_provider",
    version="0.1.0",
    lifespan=lifespan,
)


# ======================================================================
# Synchronous Endpoints (Executed in FastAPI Threadpool)
# ======================================================================

@app.get("/health", response_model=ApiResponse[HealthData])
def health() -> ApiResponse[HealthData]:
    """Return service health, loaded fetchers, and recorded upstream commit."""
    with RELOAD_LOCK:
        manager = get_manager()
        commit = _upstream_commit or read_upstream_commit()
        loaded = _get_loaded_fetchers(manager)
        reloaded_at = _reloaded_at

    return ApiResponse[HealthData](
        ok=True,
        source="sidecar",
        volume_unit="shares",
        fetched_at=datetime.now(timezone.utc),
        upstream_commit=commit,
        missing_fields=[],
        data=HealthData(
            status="ok",
            loaded_fetchers=loaded,
            upstream_commit=commit,
            reloaded_at=reloaded_at,
        ),
    )


@app.get("/v1/quote/realtime", response_model=ApiResponse[RealtimeQuoteData])
def get_realtime_quote(
    code: str = Query(..., min_length=1, description="Stock, ETF, or index code (e.g., 600519, 510300, HK00700, AAPL)"),
):
    """Fetch a unified realtime quote with normalized volume in ``shares``."""
    manager = get_manager()
    try:
        quote = manager.get_realtime_quote(code)
    except Exception as exc:
        return _bad_gateway(
            f"All realtime quote providers failed for {code}",
            _parse_provider_errors(exc, fallback_provider="realtime_quote"),
        )

    if quote is None:
        return _bad_gateway(
            f"All realtime quote providers failed or returned empty for {code}",
            [ProviderErrorDetail(provider=name, error="no realtime quote returned") for name in _get_loaded_fetchers(manager)]
            or [ProviderErrorDetail(provider="realtime_quote", error="no available data source")],
        )

    raw_source = getattr(quote, "source", None)
    source_name = raw_source.value if hasattr(raw_source, "value") else (clean_str(raw_source) or "unknown")

    price = clean_float(getattr(quote, "price", None))
    amount = clean_float(getattr(quote, "amount", None))
    normalized_vol = normalize_volume_to_shares(
        getattr(quote, "volume", None),
        source=source_name,
        stock_code=code,
        price=price,
        amount=amount,
    )

    quote_data = RealtimeQuoteData(
        code=clean_str(getattr(quote, "code", None)) or code.strip(),
        name=clean_str(getattr(quote, "name", None)),
        market=clean_str(getattr(quote, "market", None)),
        currency=clean_str(getattr(quote, "currency", None)),
        price=price,
        change_pct=clean_float(getattr(quote, "change_pct", None)),
        change_amount=clean_float(getattr(quote, "change_amount", None)),
        open_price=clean_float(getattr(quote, "open_price", None)),
        high=clean_float(getattr(quote, "high", None)),
        low=clean_float(getattr(quote, "low", None)),
        pre_close=clean_float(getattr(quote, "pre_close", None)),
        volume=normalized_vol,
        amount=amount,
        volume_ratio=clean_float(getattr(quote, "volume_ratio", None)),
        turnover_rate=clean_float(getattr(quote, "turnover_rate", None)),
        amplitude=clean_float(getattr(quote, "amplitude", None)),
        pe_ratio=clean_float(getattr(quote, "pe_ratio", None)),
        pb_ratio=clean_float(getattr(quote, "pb_ratio", None)),
        total_mv=clean_float(getattr(quote, "total_mv", None)),
        circ_mv=clean_float(getattr(quote, "circ_mv", None)),
        provider_timestamp=clean_str(getattr(quote, "provider_timestamp", None)),
        quote_date=clean_str(getattr(quote, "quote_date", None)),
        is_stale=getattr(quote, "is_stale", None) if isinstance(getattr(quote, "is_stale", None), bool) else None,
        stale_seconds=clean_int(getattr(quote, "stale_seconds", None)),
        fallback_from=clean_str(getattr(quote, "fallback_from", None)),
        data_quality=clean_str(getattr(quote, "data_quality", None)),
    )

    tracked = (
        "price",
        "change_pct",
        "open_price",
        "high",
        "low",
        "pre_close",
        "volume",
        "amount",
        "turnover_rate",
        "pe_ratio",
        "pb_ratio",
    )
    missing = collect_missing_fields(quote_data.model_dump(), tracked)
    upstream_missing = getattr(quote, "missing_fields", None)
    if isinstance(upstream_missing, list):
        for field in upstream_missing:
            if isinstance(field, str) and field not in missing:
                missing.append(field)

    return ApiResponse[RealtimeQuoteData](
        ok=True,
        source=source_name,
        volume_unit="shares",
        fetched_at=datetime.now(timezone.utc),
        upstream_commit=_upstream_commit or read_upstream_commit(),
        missing_fields=missing,
        data=quote_data,
    )


@app.get("/v1/bars/daily", response_model=ApiResponse[DailyBarsData])
def get_daily_bars(
    code: str = Query(..., min_length=1, description="Stock, ETF, or index code"),
    start_date: Optional[str] = Query(default=None, description="Start date YYYY-MM-DD"),
    end_date: Optional[str] = Query(default=None, description="End date YYYY-MM-DD"),
    days: int = Query(default=30, ge=1, le=2000, description="Number of calendar days if start_date omitted"),
):
    """Fetch historical daily OHLCV bars with strict null preservation and ``shares`` volume."""
    manager = get_manager()
    try:
        df, source_name = manager.get_daily_data(
            code,
            start_date=start_date,
            end_date=end_date,
            days=days,
        )
    except Exception as exc:
        return _bad_gateway(
            f"All daily bar providers failed for {code}",
            _parse_provider_errors(exc, fallback_provider="daily_bars"),
        )

    rows = sanitize_dataframe(df)
    if not rows:
        return _bad_gateway(
            f"All daily bar providers returned empty data for {code}",
            [ProviderErrorDetail(provider=source_name or "daily_bars", error="empty dataframe returned")],
            source=source_name or None,
        )

    bars: list[DailyBarItem] = []
    missing_set: set[str] = set()
    numeric_cols = ("open", "high", "low", "close", "volume", "amount", "pct_chg")

    for row in rows:
        date_str = clean_str(row.get("date"))
        if not date_str:
            continue
        close_val = clean_float(row.get("close"))
        amount_val = clean_float(row.get("amount"))
        volume_val = normalize_volume_to_shares(
            row.get("volume"),
            source=source_name,
            stock_code=code,
            price=close_val,
            amount=amount_val,
        )
        bar = DailyBarItem(
            date=date_str,
            open=clean_float(row.get("open")),
            high=clean_float(row.get("high")),
            low=clean_float(row.get("low")),
            close=close_val,
            volume=volume_val,
            amount=amount_val,
            pct_chg=clean_float(row.get("pct_chg")),
        )
        bar_dump = bar.model_dump()
        for col in numeric_cols:
            if bar_dump.get(col) is None:
                missing_set.add(col)
        bars.append(bar)

    if not bars:
        return _bad_gateway(
            f"No valid dated daily bars returned for {code}",
            [ProviderErrorDetail(provider=source_name or "daily_bars", error="all rows missing valid date")],
            source=source_name or None,
        )

    return ApiResponse[DailyBarsData](
        ok=True,
        source=source_name or "unknown",
        volume_unit="shares",
        fetched_at=datetime.now(timezone.utc),
        upstream_commit=_upstream_commit or read_upstream_commit(),
        missing_fields=sorted(missing_set),
        data=DailyBarsData(code=code.strip(), count=len(bars), bars=bars),
    )


@app.get("/v1/capital-flow", response_model=ApiResponse[CapitalFlowData])
def get_capital_flow(
    code: str = Query(..., min_length=1, description="A-share stock code (e.g., 600519)"),
    budget_seconds: Optional[float] = Query(default=None, gt=0, le=120, description="Optional fetch budget in seconds"),
):
    """Fetch stock capital flow and sector rankings via ``DataFetcherManager``."""
    manager = get_manager()
    try:
        raw_ctx = manager.get_capital_flow_context(code, budget_seconds=budget_seconds)
    except Exception as exc:
        return _bad_gateway(
            f"All capital-flow providers failed for {code}",
            _parse_provider_errors(exc, fallback_provider="capital_flow"),
        )

    clean_ctx = sanitize_dict(raw_ctx if isinstance(raw_ctx, dict) else {})
    status = clean_str(clean_ctx.get("status")) or "failed"
    raw_data = clean_ctx.get("data") if isinstance(clean_ctx.get("data"), dict) else {}
    stock_flow = sanitize_dict(raw_data.get("stock_flow") if isinstance(raw_data.get("stock_flow"), dict) else {})
    sector_rankings = sanitize_dict(
        raw_data.get("sector_rankings") if isinstance(raw_data.get("sector_rankings"), dict) else {}
    )
    source_chain = clean_ctx.get("source_chain") if isinstance(clean_ctx.get("source_chain"), list) else []
    errors_list = [str(e) for e in (clean_ctx.get("errors") or []) if e is not None]

    # Resolve primary winning provider name from source_chain
    winning_source: Optional[str] = None
    for entry in source_chain:
        if isinstance(entry, dict) and entry.get("result") in {"ok", "partial"} and entry.get("provider"):
            winning_source = str(entry["provider"])
            break
    if winning_source is None and source_chain:
        first_provider = source_chain[0].get("provider") if isinstance(source_chain[0], dict) else None
        if first_provider:
            winning_source = str(first_provider)

    if status == "failed" and not stock_flow and not sector_rankings:
        provider_errors = [
            ProviderErrorDetail(
                provider=str(entry.get("provider") or "capital_flow"),
                error=str(entry.get("error") or entry.get("result") or "failed"),
            )
            for entry in source_chain
            if isinstance(entry, dict)
        ]
        for err_msg in errors_list:
            provider_errors.append(ProviderErrorDetail(provider="capital_flow", error=err_msg))
        if not provider_errors:
            provider_errors.append(ProviderErrorDetail(provider="capital_flow", error="all providers failed"))
        return _bad_gateway(
            f"All capital-flow providers failed for {code}",
            provider_errors,
            source=winning_source,
        )

    missing_fields: list[str] = []
    if not stock_flow:
        missing_fields.append("stock_flow")
    if not sector_rankings:
        missing_fields.append("sector_rankings")

    return ApiResponse[CapitalFlowData](
        ok=True,
        source=winning_source or "capital_flow",
        volume_unit="shares",
        fetched_at=datetime.now(timezone.utc),
        upstream_commit=_upstream_commit or read_upstream_commit(),
        missing_fields=missing_fields,
        data=CapitalFlowData(
            code=code.strip(),
            status=status,
            stock_flow=stock_flow,
            sector_rankings=sector_rankings,
            source_chain=source_chain,
            errors=errors_list,
        ),
    )


@app.get("/v1/etf/metrics", response_model=ApiResponse[EtfMetricsData])
def get_etf_metrics(
    code: str = Query(..., min_length=1, description="Onshore ETF code (e.g., 563360, 159915)"),
    days: int = Query(default=5, ge=1, le=10, description="Recent trading days for share change history"),
    timeout_seconds: Optional[float] = Query(default=None, gt=0, le=120, description="Optional timeout cap in seconds"),
):
    """Fetch onshore ETF realtime IOPV, premium/discount rate, and share changes."""
    try:
        metrics, source_name, missing_fields = fetch_etf_metrics(
            code,
            days=days,
            timeout_seconds=timeout_seconds,
        )
    except EtfExtensionError as exc:
        return _bad_gateway(
            exc.message,
            [ProviderErrorDetail(provider=e["provider"], error=e["error"]) for e in exc.provider_errors],
        )
    except Exception as exc:
        return _bad_gateway(
            f"Unexpected error fetching ETF metrics for {code}",
            _parse_provider_errors(exc, fallback_provider="akshare"),
        )

    return ApiResponse[EtfMetricsData](
        ok=True,
        source=source_name,
        volume_unit="shares",
        fetched_at=datetime.now(timezone.utc),
        upstream_commit=_upstream_commit or read_upstream_commit(),
        missing_fields=missing_fields,
        data=metrics,
    )


@app.get("/v1/index/valuation", response_model=ApiResponse[IndexValuationData])
def get_index_valuation(
    code: str = Query(..., min_length=1, description="Broad-based index code or name (e.g., 000300, 000905, 399006)"),
    timeout_seconds: Optional[float] = Query(default=None, gt=0, le=120, description="Optional timeout cap in seconds"),
):
    """Fetch broad-based index PE/PB valuation, historical percentiles & two-market margin balance."""
    try:
        valuation, source_name, missing_fields = fetch_index_valuation(
            code,
            timeout_seconds=timeout_seconds,
        )
    except EtfExtensionError as exc:
        return _bad_gateway(
            exc.message,
            [ProviderErrorDetail(provider=e["provider"], error=e["error"]) for e in exc.provider_errors],
        )
    except Exception as exc:
        return _bad_gateway(
            f"Unexpected error fetching index valuation for {code}",
            _parse_provider_errors(exc, fallback_provider="akshare"),
        )

    return ApiResponse[IndexValuationData](
        ok=True,
        source=source_name,
        volume_unit="shares",
        fetched_at=datetime.now(timezone.utc),
        upstream_commit=_upstream_commit or read_upstream_commit(),
        missing_fields=missing_fields,
        data=valuation,
    )


@app.post("/internal/reload", response_model=ApiResponse[ReloadResultData])
def internal_reload(request: Request):
    """Atomically reload ``data_provider`` modules and rebuild global ``DataFetcherManager``.

    Authorized only when the caller connects from a loopback address OR presents
    a matching ``SIDECAR_INTERNAL_TOKEN`` in ``X-Internal-Token`` or ``Authorization``.
    """
    if not _is_reload_authorized(request):
        return JSONResponse(
            status_code=403,
            content={
                "ok": False,
                "error": "Forbidden: loopback address or valid SIDECAR_INTERNAL_TOKEN required",
            },
        )

    global _manager, _upstream_commit, _reloaded_at
    with RELOAD_LOCK, BAOSTOCK_LOCK:
        old_manager = _manager
        try:
            reset_config()
            reloaded_modules = _reload_data_provider_modules()
            new_manager = _create_manager()
            new_commit = read_upstream_commit()
            now = datetime.now(timezone.utc)

            # Atomic swap once new manager is fully initialized
            _manager = new_manager
            _upstream_commit = new_commit
            _reloaded_at = now
        except Exception as exc:
            logger.exception("[sidecar] Hot reload failed; keeping previous manager instance")
            return JSONResponse(
                status_code=500,
                content={
                    "ok": False,
                    "error": f"Reload failed: {exc}",
                },
            )

        if old_manager is not None and old_manager is not _manager and hasattr(old_manager, "close"):
            try:
                old_manager.close()
            except Exception as exc:
                logger.warning("[sidecar] Failed to close previous DataFetcherManager after reload: %s", exc)

        loaded = _get_loaded_fetchers(_manager)
        logger.info(
            "[sidecar] Hot reload succeeded: %d modules reloaded, fetchers=%s, upstream_commit=%s",
            len(reloaded_modules),
            loaded,
            new_commit,
        )
        return ApiResponse[ReloadResultData](
            ok=True,
            source="sidecar",
            volume_unit="shares",
            fetched_at=now,
            upstream_commit=new_commit,
            missing_fields=[],
            data=ReloadResultData(
                reloaded_modules=reloaded_modules,
                loaded_fetchers=loaded,
                upstream_commit=new_commit,
                reloaded_at=now,
            ),
        )
