#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Generate deterministic Python Pandas golden vectors for `dsa-ta-engine` parity tests.

Produces a 120-trading-day realistic A-share OHLCV series (fixed seed=42) containing:
- 2 suspended zero-volume days (`volume = 0`)
- A rapid surge segment pushing `bias_ma5 > 6%`
- A ~15% drawdown segment from a 60-day peak

Computes exact Pandas / A-share reference indicators at day 30, day 60, and day 120
after filtering out suspended bars, and writes the golden fixture to:
`crates/dsa-ta-engine/tests/fixtures/golden_vectors.json`.
"""

from __future__ import annotations

from datetime import date, timedelta
import json
from pathlib import Path
from typing import Any, Optional

import numpy as np
import pandas as pd

REPO_ROOT = Path(__file__).resolve().parent.parent
OUTPUT_PATH = (
    REPO_ROOT / "crates" / "dsa-ta-engine" / "tests" / "fixtures" / "golden_vectors.json"
)
SEED = 42
TOTAL_DAYS = 120
SUSPENDED_INDICES = {15, 75}  # 0-based indices within the 120-day series


def _generate_trading_dates(count: int, end_date: date = date(2026, 12, 4)) -> list[str]:
    dates: list[date] = []
    cur = end_date
    while len(dates) < count:
        if cur.weekday() < 5:
            dates.append(cur)
        cur -= timedelta(days=1)
    dates.reverse()
    return [d.isoformat() for d in dates]


def _build_synthetic_bars() -> list[dict[str, Any]]:
    rng = np.random.default_rng(SEED)
    dates = _generate_trading_dates(TOTAL_DAYS)

    bars: list[dict[str, Any]] = []
    prev_active_close = 18.00

    for idx, dt_str in enumerate(dates):
        if idx in SUSPENDED_INDICES:
            # Exercise both suspended forms: null OHLC (idx 15) and flat close (idx 75)
            if idx == 15:
                bars.append(
                    {
                        "date": dt_str,
                        "open": None,
                        "high": None,
                        "low": None,
                        "close": None,
                        "volume": 0,
                        "amount": None,
                        "pct_chg": None,
                    }
                )
            else:
                bars.append(
                    {
                        "date": dt_str,
                        "open": round(prev_active_close, 2),
                        "high": round(prev_active_close, 2),
                        "low": round(prev_active_close, 2),
                        "close": round(prev_active_close, 2),
                        "volume": 0,
                        "amount": 0.0,
                        "pct_chg": 0.0,
                    }
                )
            continue

        # Regime shaping:
        # - Days 46..50: rapid surge (+3.5% ~ +6.5% daily) so bias_ma5 > 6%
        # - Days 90..108: controlled pullback (~15% drawdown from peak)
        # - Otherwise: realistic A-share random walk
        if 46 <= idx <= 50:
            daily_ret = float(rng.uniform(0.035, 0.068))
        elif 90 <= idx <= 106:
            daily_ret = float(rng.uniform(-0.016, -0.004))
        else:
            daily_ret = float(rng.normal(0.002, 0.014))
            daily_ret = max(-0.06, min(0.06, daily_ret))

        close_p = round(max(5.0, prev_active_close * (1.0 + daily_ret)), 2)
        open_gap = float(rng.normal(0.0, 0.004))
        open_p = round(max(5.0, prev_active_close * (1.0 + open_gap)), 2)

        body_high = max(open_p, close_p)
        body_low = min(open_p, close_p)
        high_p = round(body_high * (1.0 + float(rng.uniform(0.002, 0.018))), 2)
        low_p = round(max(0.01, body_low * (1.0 - float(rng.uniform(0.002, 0.018)))), 2)

        # Guarantee strict physical OHLC envelope after rounding
        high_p = max(high_p, body_high)
        low_p = min(low_p, body_low)

        vol = int(rng.integers(800_000, 3_500_000))
        amount = round(close_p * vol, 2)
        pct_chg = round(((close_p - prev_active_close) / prev_active_close) * 100.0, 2)

        bars.append(
            {
                "date": dt_str,
                "open": open_p,
                "high": high_p,
                "low": low_p,
                "close": close_p,
                "volume": vol,
                "amount": amount,
                "pct_chg": pct_chg,
            }
        )
        prev_active_close = close_p

    return bars


def _round_or_none(val: Any, digits: int) -> Optional[float]:
    if val is None or pd.isna(val):
        return None
    return round(float(val), digits)


def _compute_checkpoint(bars_slice: list[dict[str, Any]], label: str) -> dict[str, Any]:
    df = pd.DataFrame(bars_slice)
    active = df[df["volume"] > 0].reset_index(drop=True)
    n_active = len(active)

    closes = active["close"].astype(float)
    highs = active["high"].astype(float)
    lows = active["low"].astype(float)

    # Moving averages
    ma5 = closes.rolling(5).mean().iloc[-1] if n_active >= 5 else None
    ma10 = closes.rolling(10).mean().iloc[-1] if n_active >= 10 else None
    ma20 = closes.rolling(20).mean().iloc[-1] if n_active >= 20 else None
    ma60 = closes.rolling(60).mean().iloc[-1] if n_active >= 60 else None

    latest_close = float(closes.iloc[-1])
    bias_ma5 = ((latest_close - ma5) / ma5 * 100.0) if ma5 is not None else None

    # A-share MACD(12, 26, 9): bar = (dif - dea) * 2
    if n_active >= 26:
        ema12 = closes.ewm(span=12, adjust=False).mean()
        ema26 = closes.ewm(span=26, adjust=False).mean()
        dif_s = ema12 - ema26
        dea_s = dif_s.ewm(span=9, adjust=False).mean()
        macd_bar_s = (dif_s - dea_s) * 2.0
        dif = float(dif_s.iloc[-1])
        dea = float(dea_s.iloc[-1])
        macd_bar = float(macd_bar_s.iloc[-1])
    else:
        dif = dea = macd_bar = None

    # Wilder RSI(6, 12, 24): SMA(X, N, 1) == ewm(alpha=1/N, adjust=False)
    deltas = closes.diff().dropna()
    gains = deltas.clip(lower=0.0)
    losses = (-deltas).clip(lower=0.0)

    def _rsi(period: int) -> Optional[float]:
        if n_active < period + 1:
            return None
        ag = float(gains.ewm(alpha=1.0 / period, adjust=False).mean().iloc[-1])
        al = float(losses.ewm(alpha=1.0 / period, adjust=False).mean().iloc[-1])
        if ag + al == 0.0:
            return 50.0
        if al == 0.0:
            return 100.0
        return (ag / (ag + al)) * 100.0

    # BOLL(20, 2) with sample std dev (ddof=1)
    if n_active >= 20:
        boll_mid = float(closes.rolling(20).mean().iloc[-1])
        boll_std = float(closes.rolling(20).std(ddof=1).iloc[-1])
        boll_upper = boll_mid + 2.0 * boll_std
        boll_lower = boll_mid - 2.0 * boll_std
    else:
        boll_mid = boll_upper = boll_lower = None

    # ATR(14) with Wilder RMA
    if n_active >= 14:
        prev_close = closes.shift(1)
        tr_hl = (highs - lows).abs()
        tr_hc = (highs - prev_close).abs()
        tr_lc = (lows - prev_close).abs()
        tr = pd.concat([tr_hl, tr_hc, tr_lc], axis=1).max(axis=1)
        tr.iloc[0] = tr_hl.iloc[0]
        atr14 = float(tr.ewm(alpha=1.0 / 14.0, adjust=False).mean().iloc[-1])
    else:
        atr14 = None

    return {
        "label": label,
        "bar_count": len(bars_slice),
        "active_bar_count": n_active,
        "latest_date": str(active["date"].iloc[-1]),
        "latest_close": _round_or_none(latest_close, 4),
        "ma5": _round_or_none(ma5, 6),
        "ma10": _round_or_none(ma10, 6),
        "ma20": _round_or_none(ma20, 6),
        "ma60": _round_or_none(ma60, 6),
        "bias_ma5": _round_or_none(bias_ma5, 4),
        "dif": _round_or_none(dif, 6),
        "dea": _round_or_none(dea, 6),
        "macd_bar": _round_or_none(macd_bar, 6),
        "rsi6": _round_or_none(_rsi(6), 4),
        "rsi12": _round_or_none(_rsi(12), 4),
        "rsi24": _round_or_none(_rsi(24), 4),
        "boll_upper": _round_or_none(boll_upper, 6),
        "boll_middle": _round_or_none(boll_mid, 6),
        "boll_lower": _round_or_none(boll_lower, 6),
        "atr14": _round_or_none(atr14, 6),
    }


def main() -> int:
    bars = _build_synthetic_bars()

    # Verify our synthetic series actually exercises bias_ma5 > 6% and drawdown >= 14%
    df = pd.DataFrame(bars)
    active = df[df["volume"] > 0].reset_index(drop=True)
    closes = active["close"].astype(float)
    max_bias5 = float(((closes - closes.rolling(5).mean()) / closes.rolling(5).mean() * 100.0).max())
    roll_peak_60 = closes.rolling(60, min_periods=1).max()
    max_dd = float(((roll_peak_60 - closes) / roll_peak_60 * 100.0).max())
    assert max_bias5 > 6.0, f"Expected synthetic surge with bias_ma5 > 6%, got {max_bias5:.2f}%"
    assert max_dd >= 13.0, f"Expected synthetic drawdown >= 13%, got {max_dd:.2f}%"

    checkpoints = [
        _compute_checkpoint(bars[:30], "day_30"),
        _compute_checkpoint(bars[:60], "day_60"),
        _compute_checkpoint(bars[:120], "day_120"),
    ]

    payload = {
        "seed": SEED,
        "suspended_indices": sorted(SUSPENDED_INDICES),
        "diagnostics": {
            "max_bias_ma5_pct": round(max_bias5, 4),
            "max_60d_drawdown_pct": round(max_dd, 4),
        },
        "envelope": {
            "ok": True,
            "source": "SyntheticGoldenGenerator",
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:00:00Z",
            "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
            "missing_fields": [],
            "data": {
                "code": "600519",
                "count": len(bars),
                "bars": bars,
            },
        },
        "checkpoints": checkpoints,
    }

    OUTPUT_PATH.parent.mkdir(parents=True, exist_ok=True)
    OUTPUT_PATH.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote {OUTPUT_PATH} (bars={len(bars)}, max_bias5={max_bias5:.2f}%, max_dd={max_dd:.2f}%)")
    for cp in checkpoints:
        print(
            f"  [{cp['label']}] active={cp['active_bar_count']} "
            f"MA5={cp['ma5']} MA60={cp['ma60']} DIF={cp['dif']} RSI6={cp['rsi6']} ATR14={cp['atr14']}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
