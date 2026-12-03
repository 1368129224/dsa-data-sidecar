# -*- coding: utf-8 -*-
"""Decoupled utility helpers migrated from upstream ``src.*`` modules.

Provides lightweight, self-contained implementations of the non-LLM utility
helpers referenced by ``data_provider/*`` so the sidecar stays completely
decoupled from the original ``daily_stock_analysis`` ``src/`` tree.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from contextvars import ContextVar
from dataclasses import dataclass
from datetime import date, datetime, timedelta
from enum import Enum
import logging
import re
import threading
from typing import Any, Dict, Optional, Tuple

logger = logging.getLogger(__name__)

# ======================================================================
# 1. py_mini_racer thread-safety guard (was src.utils.mini_racer_guard)
# ======================================================================

_MINI_RACER_LOCK = threading.RLock()
_MINI_RACER_GUARD_APPLIED = False


def ensure_mini_racer_thread_safety() -> None:
    """Serialize ``py_mini_racer`` calls when the library is installed.

    AkShare uses ``py_mini_racer`` under the hood for some JS-obfuscated
    endpoints; concurrent invocations can crash V8. No-op when absent.
    """
    global _MINI_RACER_GUARD_APPLIED
    if _MINI_RACER_GUARD_APPLIED:
        return
    with _MINI_RACER_LOCK:
        if _MINI_RACER_GUARD_APPLIED:
            return
        try:
            import py_mini_racer  # type: ignore[import-not-found]
        except Exception:
            _MINI_RACER_GUARD_APPLIED = True
            return

        mini_racer_cls = getattr(py_mini_racer, "MiniRacer", None)
        if mini_racer_cls is not None and not getattr(mini_racer_cls, "_sidecar_thread_safe", False):
            for method_name in ("eval", "call", "execute"):
                orig = getattr(mini_racer_cls, method_name, None)
                if callable(orig):
                    def _make_wrapper(fn):
                        def _wrapped(self, *args, **kwargs):
                            with _MINI_RACER_LOCK:
                                return fn(self, *args, **kwargs)
                        return _wrapped

                    setattr(mini_racer_cls, method_name, _make_wrapper(orig))
            setattr(mini_racer_cls, "_sidecar_thread_safe", True)
        _MINI_RACER_GUARD_APPLIED = True


# ======================================================================
# 2. Eastmoney request patch (was src.patches.eastmoney_patch)
# ======================================================================

_EASTMONEY_PATCH_LOCK = threading.Lock()
_EASTMONEY_PATCH_APPLIED = False


def eastmoney_patch() -> None:
    """Idempotent best-effort Eastmoney requests header/session compatibility patch."""
    global _EASTMONEY_PATCH_APPLIED
    if _EASTMONEY_PATCH_APPLIED:
        return
    with _EASTMONEY_PATCH_LOCK:
        if _EASTMONEY_PATCH_APPLIED:
            return
        try:
            import requests

            orig_request = requests.Session.request
            if not getattr(orig_request, "_sidecar_eastmoney_patched", False):
                def _patched_request(self, method, url, *args, **kwargs):
                    if isinstance(url, str) and "eastmoney.com" in url.lower():
                        headers = dict(kwargs.get("headers") or {})
                        headers.setdefault(
                            "User-Agent",
                            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
                            "AppleWebKit/537.36 (KHTML, like Gecko) "
                            "Chrome/124.0.0.0 Safari/537.36",
                        )
                        headers.setdefault("Referer", "https://quote.eastmoney.com/")
                        headers.setdefault("Accept", "*/*")
                        kwargs["headers"] = headers
                    return orig_request(self, method, url, *args, **kwargs)

                setattr(_patched_request, "_sidecar_eastmoney_patched", True)
                requests.Session.request = _patched_request  # type: ignore[assignment]
            logger.debug("[eastmoney_patch] Applied Eastmoney request header patch")
        except Exception as exc:
            logger.debug("[eastmoney_patch] Skipped patch due to error: %s", exc)
        _EASTMONEY_PATCH_APPLIED = True


# ======================================================================
# 3. Stock execution cancellation context (was src.core.stock_execution_context)
# ======================================================================

_CURRENT_STOCK_CANCELLATION: ContextVar[Optional[Any]] = ContextVar(
    "sidecar_current_stock_cancellation",
    default=None,
)
_CURRENT_WORKER_ABANDONMENT: ContextVar[Optional[threading.Event]] = ContextVar(
    "sidecar_current_worker_abandonment",
    default=None,
)


def get_current_stock_cancellation() -> Optional[Any]:
    """Return the active per-stock cancellation token, or ``None``."""
    return _CURRENT_STOCK_CANCELLATION.get()


def is_current_stock_cancelled() -> bool:
    """Return True if the current execution context has been cancelled/abandoned."""
    abandoned = _CURRENT_WORKER_ABANDONMENT.get()
    if abandoned is not None and abandoned.is_set():
        return True
    token = _CURRENT_STOCK_CANCELLATION.get()
    if token is None:
        return False
    is_cancelled = getattr(token, "is_cancelled", None)
    if callable(is_cancelled):
        return bool(is_cancelled())
    return bool(getattr(token, "cancelled", False))


def raise_if_stock_cancelled() -> None:
    """Raise ``TimeoutError`` if the active stock cancellation token is triggered."""
    token = _CURRENT_STOCK_CANCELLATION.get()
    if token is not None:
        checker = getattr(token, "raise_if_cancelled", None)
        if callable(checker):
            checker()
            return
    if is_current_stock_cancelled():
        raise TimeoutError("Stock data fetch cancelled")


def track_stock_worker_abandonment(abandoned: threading.Event) -> None:
    """Bind a worker abandonment ``Event`` to the current context."""
    _CURRENT_WORKER_ABANDONMENT.set(abandoned)


def stock_child_thread_pool(
    max_workers: int = 1,
    thread_name_prefix: str = "",
    *,
    abandon_workers_when: Optional[threading.Event] = None,
) -> ThreadPoolExecutor:
    """Create a child ``ThreadPoolExecutor`` for bounded blocking fetcher calls."""
    del abandon_workers_when
    return ThreadPoolExecutor(
        max_workers=max(1, int(max_workers)),
        thread_name_prefix=thread_name_prefix or "sidecar-worker",
    )


# ======================================================================
# 4. Run diagnostics (was src.services.run_diagnostics)
# ======================================================================

def record_provider_run_started(*args: Any, **kwargs: Any) -> None:
    """No-op diagnostic hook compatible with upstream provider telemetry."""
    if logger.isEnabledFor(logging.DEBUG):
        logger.debug("[provider_run_started] args=%s kwargs=%s", args, kwargs)


def record_provider_run(*args: Any, **kwargs: Any) -> None:
    """No-op diagnostic hook compatible with upstream provider telemetry."""
    if logger.isEnabledFor(logging.DEBUG):
        logger.debug("[provider_run] args=%s kwargs=%s", args, kwargs)


# ======================================================================
# 5. Suffix market symbol utils (was src.services.market_symbol_utils)
# ======================================================================

_JP_SUFFIX_RE = re.compile(r"^(?:\d{4,5}|\d{3}[A-Z])\.T$")
_KR_SUFFIX_RE = re.compile(r"^\d{6}\.(?:KS|KQ)$")
_TW_SUFFIX_RE = re.compile(r"^\d{4,6}\.(?:TW|TWO)$")
_AU_SUFFIX_RE = re.compile(r"^[A-Z0-9]{2,6}\.AX$")


def get_suffix_market(symbol: Optional[str]) -> Optional[str]:
    """Identify suffix-only Yahoo Finance market code: ``jp``, ``kr``, ``tw``, ``au``."""
    code = (symbol or "").strip().upper()
    if not code or "." not in code:
        return None
    if _JP_SUFFIX_RE.fullmatch(code):
        return "jp"
    if _KR_SUFFIX_RE.fullmatch(code):
        return "kr"
    if _TW_SUFFIX_RE.fullmatch(code):
        return "tw"
    if _AU_SUFFIX_RE.fullmatch(code) and any(ch.isalpha() for ch in code.split(".", 1)[0]):
        return "au"
    return None


def is_suffix_market_symbol(symbol: Optional[str], market: Optional[str] = None) -> bool:
    """Return True if ``symbol`` is a supported offshore Yahoo suffix symbol."""
    detected = get_suffix_market(symbol)
    if detected is None:
        return False
    if market is None:
        return True
    return detected == market.strip().lower()


def normalize_suffix_market_symbol(symbol: Optional[str]) -> Optional[str]:
    """Return normalized uppercase suffix symbol if valid, otherwise ``None``."""
    code = (symbol or "").strip().upper()
    return code if is_suffix_market_symbol(code) else None


# ======================================================================
# 6. Stock list parser & CN index registry (was src.services.stock_list_parser)
# ======================================================================

class ParseStatus(str, Enum):
    """Classification of a parsed analysis target."""

    STOCK = "stock"
    INDEX = "index"
    UNSUPPORTED = "unsupported"


@dataclass(frozen=True)
class IndexRegistryEntry:
    """Metadata for a registered mainland CN index."""

    canonical_id: str
    exchange: str  # "SH", "SZ", or "CSI"
    bare_code: str
    display_name: str
    aliases: Tuple[str, ...] = ()


@dataclass(frozen=True)
class AnalysisTarget:
    """Parsed instrument identity used by ``DataFetcherManager`` and fetchers."""

    raw_input: str
    asset_type: ParseStatus
    canonical_id: str
    normalized_code: str
    normalized_prefix: Optional[str] = None
    exchange: Optional[str] = None
    display_code: str = ""
    matched_index: Optional[IndexRegistryEntry] = None
    unsupported_reason: Optional[str] = None


# Commonly used CN market indices (bare codes 000001/000016/000688 remain stocks
# unless prefixed, matching upstream disambiguation rules).
_CN_INDEX_ENTRIES: Tuple[IndexRegistryEntry, ...] = (
    IndexRegistryEntry("SH000001", "SH", "000001", "上证指数", ("000001.SH", "000001.SS", "SH000001")),
    IndexRegistryEntry("SH000016", "SH", "000016", "上证50", ("000016.SH", "000016.SS", "SH000016")),
    IndexRegistryEntry("SH000300", "SH", "000300", "沪深300", ("000300.SH", "000300.SS", "SH000300", "CSI000300")),
    IndexRegistryEntry("SH000688", "SH", "000688", "科创50", ("000688.SH", "000688.SS", "SH000688")),
    IndexRegistryEntry("SH000852", "SH", "000852", "中证1000", ("000852.SH", "000852.SS", "SH000852", "CSI000852")),
    IndexRegistryEntry("SH000905", "SH", "000905", "中证500", ("000905.SH", "000905.SS", "SH000905", "CSI000905")),
    IndexRegistryEntry("SZ399001", "SZ", "399001", "深证成指", ("399001.SZ", "SZ399001")),
    IndexRegistryEntry("SZ399005", "SZ", "399005", "中小100", ("399005.SZ", "SZ399005")),
    IndexRegistryEntry("SZ399006", "SZ", "399006", "创业板指", ("399006.SZ", "SZ399006")),
    IndexRegistryEntry("SZ399300", "SZ", "399300", "沪深300", ("399300.SZ", "SZ399300")),
    IndexRegistryEntry("CSI932000", "CSI", "932000", "中证2000", ("932000.CSI", "CSI932000")),
    IndexRegistryEntry("CSI000510", "CSI", "000510", "中证A500", ("000510.CSI", "CSI000510")),
    IndexRegistryEntry("CSI000050", "CSI", "000050", "中证A50", ("000050.CSI", "CSI000050")),
)

_CN_INDEX_BY_CANONICAL: Dict[str, IndexRegistryEntry] = {
    entry.canonical_id: entry for entry in _CN_INDEX_ENTRIES
}
_CN_INDEX_BY_BARE: Dict[str, IndexRegistryEntry] = {
    entry.bare_code: entry for entry in _CN_INDEX_ENTRIES
}
_CN_INDEX_BARE_CONFLICTS = frozenset({"000001", "000016", "000688"})


def _normalize_index_key(value: Any) -> str:
    """Normalize a stock/index identifier for route-identity comparison."""
    text = str(value or "").strip().upper()
    if not text:
        return ""
    m = re.fullmatch(r"(\d{6})\.(SH|SZ|BJ|CSI|SS)", text)
    if m:
        ex = "SH" if m.group(2) == "SS" else m.group(2)
        return f"{ex}{m.group(1)}"
    return text


def _infer_cn_exchange(code6: str) -> str:
    """Infer SH/SZ/BJ exchange from a 6-digit mainland China ticker."""
    if code6.startswith(("6", "5", "900")):
        return "SH"
    if code6.startswith(("4", "8", "920")):
        return "BJ"
    return "SZ"


def parse_analysis_target(raw_input: Optional[str]) -> AnalysisTarget:
    """Parse a raw ticker string into a structured ``AnalysisTarget``."""
    raw = (raw_input or "").strip()
    if not raw:
        return AnalysisTarget(
            raw_input=raw,
            asset_type=ParseStatus.UNSUPPORTED,
            canonical_id="",
            normalized_code="",
            unsupported_reason="empty input",
        )

    upper = raw.upper()

    # 1. Explicit CN prefix/suffix forms: SH000001, 000001.SH, 000001.SS, SZ399001, CSI932000, BJ430047
    m_prefix = re.fullmatch(r"(SH|SZ|BJ|CSI)(\d{6})", upper)
    m_suffix = re.fullmatch(r"(\d{6})\.(SH|SZ|BJ|CSI|SS)", upper)
    if m_prefix or m_suffix:
        if m_prefix:
            prefix = m_prefix.group(1)
            code6 = m_prefix.group(2)
        else:
            code6 = m_suffix.group(1)  # type: ignore[union-attr]
            raw_ex = m_suffix.group(2)  # type: ignore[union-attr]
            prefix = "SH" if raw_ex == "SS" else raw_ex

        canonical = f"{prefix}{code6}"
        entry = _CN_INDEX_BY_CANONICAL.get(canonical)
        if entry is None and prefix == "CSI":
            entry = IndexRegistryEntry(canonical, "CSI", code6, canonical, (f"{code6}.CSI", canonical))
        if entry is not None:
            return AnalysisTarget(
                raw_input=raw,
                asset_type=ParseStatus.INDEX,
                canonical_id=entry.canonical_id,
                normalized_code=entry.bare_code,
                normalized_prefix=entry.exchange,
                exchange=entry.exchange,
                display_code=entry.display_name,
                matched_index=entry,
            )
        return AnalysisTarget(
            raw_input=raw,
            asset_type=ParseStatus.STOCK,
            canonical_id=code6,
            normalized_code=code6,
            normalized_prefix=prefix,
            exchange=prefix,
            display_code=code6,
        )

    # 2. Bare 6-digit mainland China code
    if re.fullmatch(r"\d{6}", upper):
        entry = _CN_INDEX_BY_BARE.get(upper)
        if entry is not None and upper not in _CN_INDEX_BARE_CONFLICTS:
            # Explicit non-conflicting index codes (e.g. 399001, 399006, 000300)
            if upper.startswith("399") or upper in {"000300", "000852", "000905", "932000"}:
                return AnalysisTarget(
                    raw_input=raw,
                    asset_type=ParseStatus.INDEX,
                    canonical_id=entry.canonical_id,
                    normalized_code=entry.bare_code,
                    normalized_prefix=None,
                    exchange=entry.exchange,
                    display_code=entry.display_name,
                    matched_index=entry,
                )
        exchange = _infer_cn_exchange(upper)
        return AnalysisTarget(
            raw_input=raw,
            asset_type=ParseStatus.STOCK,
            canonical_id=upper,
            normalized_code=upper,
            normalized_prefix=None,
            exchange=exchange,
            display_code=upper,
            matched_index=entry if upper in _CN_INDEX_BARE_CONFLICTS else None,
        )

    # 3. Offshore Yahoo suffix symbols (.T, .KS, .KQ, .TW, .TWO, .AX)
    suffix_mkt = get_suffix_market(upper)
    if suffix_mkt is not None:
        return AnalysisTarget(
            raw_input=raw,
            asset_type=ParseStatus.STOCK,
            canonical_id=upper,
            normalized_code=upper,
            exchange=suffix_mkt.upper(),
            display_code=upper,
        )

    # 4. Hong Kong stocks: HK00700, 00700.HK, 0700.HK, 4-5 bare digits
    m_hk_prefix = re.fullmatch(r"HK(\d{1,5})", upper)
    m_hk_suffix = re.fullmatch(r"(\d{1,5})\.HK", upper)
    if m_hk_prefix or m_hk_suffix:
        digits = (m_hk_prefix or m_hk_suffix).group(1).zfill(5)  # type: ignore[union-attr]
        return AnalysisTarget(
            raw_input=raw,
            asset_type=ParseStatus.STOCK,
            canonical_id=f"HK{digits}",
            normalized_code=digits,
            normalized_prefix="HK",
            exchange="HK",
            display_code=f"HK{digits}",
        )
    if re.fullmatch(r"\d{4,5}", upper):
        digits = upper.zfill(5)
        return AnalysisTarget(
            raw_input=raw,
            asset_type=ParseStatus.STOCK,
            canonical_id=f"HK{digits}",
            normalized_code=digits,
            exchange="HK",
            display_code=f"HK{digits}",
        )

    # 5. US stocks & indices (e.g., AAPL, BRK.B, BRK-B, ^GSPC, SPX)
    if re.fullmatch(r"\^?[A-Z][A-Z0-9.\-]{0,11}", upper):
        return AnalysisTarget(
            raw_input=raw,
            asset_type=ParseStatus.STOCK,
            canonical_id=upper,
            normalized_code=upper,
            exchange="US",
            display_code=upper,
        )

    return AnalysisTarget(
        raw_input=raw,
        asset_type=ParseStatus.UNSUPPORTED,
        canonical_id=upper,
        normalized_code=upper,
        unsupported_reason=f"unrecognized symbol format: {raw}",
    )


# ======================================================================
# 7. Stock mapping & index name lookup (was src.data.stock_mapping / stock_index_loader)
# ======================================================================

STOCK_NAME_MAP: Dict[str, str] = {
    entry.canonical_id: entry.display_name for entry in _CN_INDEX_ENTRIES
}


def is_meaningful_stock_name(name: Optional[str], stock_code: str) -> bool:
    """Return True when ``name`` is a real human-readable instrument name."""
    if not name:
        return False
    cleaned = str(name).strip()
    if not cleaned:
        return False
    lowered = cleaned.lower()
    if lowered in {"nan", "none", "null", "n/a", "--", "-"}:
        return False
    code_upper = str(stock_code or "").strip().upper()
    if cleaned.upper() == code_upper:
        return False
    if _normalize_index_key(cleaned) == _normalize_index_key(code_upper):
        return False
    if cleaned.isdigit() and len(cleaned) >= 4:
        return False
    return True


def lookup_static_stock_name(
    stock_code: str,
    stock_name_map: Optional[Dict[str, str]] = None,
) -> Optional[str]:
    """Look up a static display name from ``stock_name_map``."""
    mapping = STOCK_NAME_MAP if stock_name_map is None else stock_name_map
    code = (stock_code or "").strip()
    if not code:
        return None
    for key in (code, code.upper(), _normalize_index_key(code)):
        candidate = mapping.get(key)
        if is_meaningful_stock_name(candidate, code):
            return str(candidate).strip()
    return None


def get_index_stock_name(stock_code: str) -> Optional[str]:
    """Return static CN index display name if ``stock_code`` matches a registered index."""
    key = _normalize_index_key(stock_code)
    entry = _CN_INDEX_BY_CANONICAL.get(key)
    if entry is not None:
        return entry.display_name
    return None


# ======================================================================
# 8. Cross-asset schemas (was src.schemas.cross_asset_context)
# ======================================================================

CROSS_ASSET_GROUPS: Tuple[str, ...] = (
    "indices",
    "volatility",
    "rates",
    "fx",
    "commodities",
    "crypto",
)


@dataclass
class CrossAssetItem:
    """Single cross-asset market data point."""

    status: str = "not_supported"
    value: Optional[float] = None
    change_pct: Optional[float] = None
    name: str = ""
    source: str = ""
    as_of: Optional[str] = None
    stale: bool = False
    error: Optional[str] = None


# ======================================================================
# 9. Report language normalization (was src.report_language)
# ======================================================================

def normalize_report_language(value: Optional[str], default: str = "zh") -> str:
    """Normalize language hint strings to ``'zh'`` or ``'en'``."""
    raw = (value or "").strip().lower()
    if raw in {"en", "en-us", "en_us", "en-gb", "english"}:
        return "en"
    if raw in {"zh", "zh-cn", "zh_cn", "zh-hans", "zh-tw", "zh-hk", "chinese"}:
        return "zh"
    return default


# ======================================================================
# 10. Trading calendar helper (was src.core.trading_calendar)
# ======================================================================

MARKET_EXCHANGE: Dict[str, str] = {
    "cn": "XSHG",
    "hk": "XHKG",
    "us": "XNYS",
}

try:
    import exchange_calendars as xcals  # type: ignore[import-not-found]
    _XCALS_AVAILABLE = True
except Exception:
    xcals = None  # type: ignore[assignment]
    _XCALS_AVAILABLE = False


def get_effective_trading_date(
    market: str = "cn",
    current_time: Optional[datetime] = None,
) -> Optional[date]:
    """Return the latest effective trading date for ``market``."""
    now = current_time or datetime.now()
    today = now.date()
    market_key = (market or "cn").strip().lower()

    if _XCALS_AVAILABLE and xcals is not None:
        exchange_code = MARKET_EXCHANGE.get(market_key)
        if exchange_code:
            try:
                cal = xcals.get_calendar(exchange_code)
                import pandas as pd

                ts = pd.Timestamp(today)
                if cal.is_session(ts):
                    # Before market close (15:00 for CN), use previous session
                    if market_key == "cn" and now.strftime("%H:%M") < "15:00":
                        prev_session = cal.previous_session(ts)
                        return prev_session.date()
                    return today
                prev_session = cal.date_to_session(ts, direction="previous")
                return prev_session.date()
            except Exception as exc:
                logger.debug("[trading_calendar] exchange_calendars lookup failed: %s", exc)

    # Lightweight weekday fallback when exchange_calendars is unavailable
    candidate = today
    if market_key == "cn" and now.strftime("%H:%M") < "15:00":
        candidate -= timedelta(days=1)
    while candidate.weekday() >= 5:
        candidate -= timedelta(days=1)
    return candidate
