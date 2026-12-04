//! Volatility & objective price-box indicators: BOLL(20, 2), ATR(14),
//! Donchian 20-day channel, and deterministic stop-loss levels.
//!
//! Strictly obeys AGENTS.md Rules #11 & #12:
//! - Filters `ValidatedBar` slices to [`BarStatus::Active`] ONLY.
//! - BOLL(20, 2) uses sample standard deviation (`ddof = 1`, dividing by `N - 1`).
//! - Zero-width bands / zero-volatility sequences never divide by zero or panic.

use dsa_validator::{BarStatus, ValidatedBar, WindowMetric};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::math::{sample_std_dev, sma, wilder_rma_series};

pub const BOLL_PERIOD: usize = 20;
pub const ATR_PERIOD: usize = 14;
pub const DONCHIAN_PERIOD: usize = 20;

const PRICE_SCALE_DP: u32 = 6;
const STOP_SCALE_DP: u32 = 4;
const PCT_SCALE_DP: u32 = 4;

/// Bollinger Bands `BOLL(20, 2)` with bandwidth and `%B` position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BollingerBands {
    pub upper: Decimal,
    pub middle: Decimal,
    pub lower: Decimal,
    pub std_dev: Decimal,
    /// `(upper - lower) / middle * 100`, rounded to 4 decimal places.
    pub bandwidth_pct: Decimal,
    /// `(close - lower) / (upper - lower)`, rounded to 4 dp; `None` when `upper == lower` (zero volatility).
    pub percent_b: Option<Decimal>,
}

/// Objective 20-day Donchian volatility box and breakdown stop reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DonchianBox {
    /// Highest high across the trailing 20 active trading days.
    pub donchian_high_20: Decimal,
    /// Lowest low across the trailing 20 active trading days.
    pub donchian_low_20: Decimal,
    /// Current close position percentile inside `[low, high]` (`0..=100`); `None` when `high == low`.
    pub box_position_pct: Option<Decimal>,
    /// Objective box breakdown stop: `donchian_low_20 * 0.95` (5% below box lower bound).
    pub box_breakdown_stop: Decimal,
}

/// Complete volatility, Bollinger, ATR(14), and Donchian box snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolatilityAnalysis {
    pub active_bar_count: usize,
    pub bollinger: WindowMetric<BollingerBands>,
    pub atr14: WindowMetric<Decimal>,
    pub donchian_box: WindowMetric<DonchianBox>,
    /// Objective trailing stop: `(latest_close - 2 * ATR(14)).max(0)`.
    pub atr_trailing_stop: WindowMetric<Decimal>,
}

struct ActiveOhlc {
    high: Decimal,
    low: Decimal,
    close: Decimal,
}

fn extract_active_ohlc(bars: &[ValidatedBar]) -> Vec<ActiveOhlc> {
    bars.iter()
        .filter(|bar| matches!(bar.status, BarStatus::Active))
        .filter_map(|bar| match (bar.high, bar.low, bar.close) {
            (Some(high), Some(low), Some(close)) => Some(ActiveOhlc { high, low, close }),
            _ => None,
        })
        .collect()
}

fn compute_bollinger(active: &[ActiveOhlc]) -> WindowMetric<BollingerBands> {
    if active.len() < BOLL_PERIOD {
        return WindowMetric::Incomplete {
            expected_days: BOLL_PERIOD,
            actual_days: active.len(),
            reason: format!(
                "BOLL({BOLL_PERIOD},2) requires {BOLL_PERIOD} active bars, only {} available",
                active.len()
            ),
        };
    }

    let closes: Vec<Decimal> = active.iter().map(|b| b.close).collect();
    let Some(middle_raw) = sma(&closes, BOLL_PERIOD) else {
        return WindowMetric::Unavailable {
            reason: "failed to compute BOLL middle band".to_owned(),
        };
    };
    let Some(std_dev) = sample_std_dev(&closes, BOLL_PERIOD) else {
        return WindowMetric::Unavailable {
            reason: "failed to compute BOLL sample standard deviation".to_owned(),
        };
    };

    let middle = middle_raw.round_dp(PRICE_SCALE_DP);
    let band_offset = Decimal::TWO * std_dev;
    let upper = (middle + band_offset).round_dp(PRICE_SCALE_DP);
    let lower = (middle - band_offset).round_dp(PRICE_SCALE_DP);

    let width = upper - lower;
    let bandwidth_pct = if middle > Decimal::ZERO {
        ((width / middle) * Decimal::from(100)).round_dp(PCT_SCALE_DP)
    } else {
        Decimal::ZERO
    };

    let latest_close = active[active.len() - 1].close;
    let percent_b = if width > Decimal::ZERO {
        Some(((latest_close - lower) / width).round_dp(PCT_SCALE_DP))
    } else {
        None
    };

    WindowMetric::Valid(BollingerBands {
        upper,
        middle,
        lower,
        std_dev,
        bandwidth_pct,
        percent_b,
    })
}

fn compute_atr14(active: &[ActiveOhlc]) -> WindowMetric<Decimal> {
    if active.len() < ATR_PERIOD {
        return WindowMetric::Incomplete {
            expected_days: ATR_PERIOD,
            actual_days: active.len(),
            reason: format!(
                "ATR({ATR_PERIOD}) requires {ATR_PERIOD} active bars, only {} available",
                active.len()
            ),
        };
    }

    let mut true_ranges = Vec::with_capacity(active.len());
    for (idx, bar) in active.iter().enumerate() {
        let hl = (bar.high - bar.low).abs();
        let tr = if idx == 0 {
            hl
        } else {
            let prev_close = active[idx - 1].close;
            let hc = (bar.high - prev_close).abs();
            let lc = (bar.low - prev_close).abs();
            hl.max(hc).max(lc)
        };
        true_ranges.push(tr);
    }

    let rma = wilder_rma_series(&true_ranges, ATR_PERIOD);
    match rma.last() {
        Some(&val) => WindowMetric::Valid(val.round_dp(PRICE_SCALE_DP)),
        None => WindowMetric::Unavailable {
            reason: "empty ATR Wilder RMA series".to_owned(),
        },
    }
}

fn compute_donchian_box(active: &[ActiveOhlc]) -> WindowMetric<DonchianBox> {
    if active.len() < DONCHIAN_PERIOD {
        return WindowMetric::Incomplete {
            expected_days: DONCHIAN_PERIOD,
            actual_days: active.len(),
            reason: format!(
                "Donchian({DONCHIAN_PERIOD}) requires {DONCHIAN_PERIOD} active bars, only {} available",
                active.len()
            ),
        };
    }

    let window = &active[active.len() - DONCHIAN_PERIOD..];
    let mut high_20 = window[0].high;
    let mut low_20 = window[0].low;
    for bar in &window[1..] {
        if bar.high > high_20 {
            high_20 = bar.high;
        }
        if bar.low < low_20 {
            low_20 = bar.low;
        }
    }

    let latest_close = window[window.len() - 1].close;
    let span = high_20 - low_20;
    let box_position_pct = if span > Decimal::ZERO {
        Some((((latest_close - low_20) / span) * Decimal::from(100)).round_dp(PCT_SCALE_DP))
    } else {
        None
    };

    // 5% below box lower edge: low_20 * 0.95
    let box_breakdown_stop = (low_20 * Decimal::new(95, 2)).round_dp(STOP_SCALE_DP);

    WindowMetric::Valid(DonchianBox {
        donchian_high_20: high_20,
        donchian_low_20: low_20,
        box_position_pct,
        box_breakdown_stop,
    })
}

/// Compute BOLL(20, 2), ATR(14), Donchian(20) volatility box, and objective
/// stop-loss prices exclusively from `Active` bars.
#[must_use]
pub fn analyze_volatility(bars: &[ValidatedBar]) -> VolatilityAnalysis {
    let active = extract_active_ohlc(bars);
    let active_bar_count = active.len();

    let bollinger = compute_bollinger(&active);
    let atr14 = compute_atr14(&active);
    let donchian_box = compute_donchian_box(&active);

    let atr_trailing_stop = match (active.last().map(|b| b.close), &atr14) {
        (Some(latest_close), WindowMetric::Valid(atr)) => {
            let stop = (latest_close - (Decimal::TWO * *atr))
                .max(Decimal::ZERO)
                .round_dp(STOP_SCALE_DP);
            WindowMetric::Valid(stop)
        }
        (
            _,
            WindowMetric::Incomplete {
                expected_days,
                actual_days,
                reason,
            },
        ) => WindowMetric::Incomplete {
            expected_days: *expected_days,
            actual_days: *actual_days,
            reason: reason.clone(),
        },
        _ => WindowMetric::Unavailable {
            reason: "ATR(14) unavailable for trailing stop calculation".to_owned(),
        },
    };

    VolatilityAnalysis {
        active_bar_count,
        bollinger,
        atr14,
        donchian_box,
        atr_trailing_stop,
    }
}
