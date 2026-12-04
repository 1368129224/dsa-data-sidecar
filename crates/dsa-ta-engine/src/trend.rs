//! Moving-average trend analysis, bias ratios, and DSA 7-state trend classifier.
//!
//! Strictly follows AGENTS.md Rules #11 and #13:
//! - Filters `ValidatedBar` slices to [`BarStatus::Active`] ONLY before any rolling calculation.
//! - Wraps moving averages, bias ratios, trend status, and bias safety in [`WindowMetric`].

use dsa_validator::{BarStatus, ValidatedBar, WindowMetric};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::math::sma;

/// Rounding precision for moving average values (6 decimal places).
pub const MA_SCALE_DP: u32 = 6;

/// Rounding precision for percentage bias ratios (`bias_ma*`, 4 decimal places).
pub const BIAS_SCALE_DP: u32 = 4;

/// Upper bound for `BiasSafety::OptimalDip` (`<= 2.0%`).
const OPTIMAL_DIP_MAX_PCT: i64 = 2;

/// Upper bound for `BiasSafety::Acceptable` (`<= 5.0%`); values `> 5.0%` trigger `ChaseDanger`.
const ACCEPTABLE_BIAS_MAX_PCT: i64 = 5;

/// Classic 7-state DSA moving-average trend classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrendStatus {
    /// 强势多头: `ma5 > ma10 > ma20`, `close > ma5`, and bullish spread expanding (or `ma20 > ma60`).
    StrongBull,
    /// 多头排列: `ma5 > ma10 > ma20`.
    Bull,
    /// 弱势多头: short-term bullish crossover/bias (`ma5 > ma10` with `ma10 <= ma20`, or `close > ma20` with `ma5 > ma20`).
    WeakBull,
    /// 震荡整理: moving averages intertwined without directional alignment.
    Consolidation,
    /// 弱势空头: short-term bearish breakdown (`ma5 < ma10` with `ma10 >= ma20`, or `close < ma20` with `ma5 < ma20`).
    WeakBear,
    /// 空头排列: `ma5 < ma10 < ma20`.
    Bear,
    /// 强势空头: `ma5 < ma10 < ma20`, `close < ma5`, and bearish spread expanding (or `ma20 < ma60`).
    StrongBear,
}

/// Bias safety classification based on `bias_ma5` (`(close - ma5) / ma5 * 100`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BiasSafety {
    /// `bias_ma5 <= 2.0%` — healthy pullback or tight alignment near MA5.
    OptimalDip,
    /// `2.0% < bias_ma5 <= 5.0%` — moderately extended, still acceptable.
    Acceptable,
    /// `bias_ma5 > 5.0%` — chase risk zone (triggers downstream `ChaseRiskVeto`).
    ChaseDanger,
}

impl BiasSafety {
    /// Classify `bias_ma5` (in percentage points) into a deterministic safety tier.
    #[must_use]
    pub fn classify(bias_ma5_pct: Decimal) -> Self {
        let optimal_max = Decimal::from(OPTIMAL_DIP_MAX_PCT);
        let acceptable_max = Decimal::from(ACCEPTABLE_BIAS_MAX_PCT);
        if bias_ma5_pct <= optimal_max {
            Self::OptimalDip
        } else if bias_ma5_pct <= acceptable_max {
            Self::Acceptable
        } else {
            Self::ChaseDanger
        }
    }
}

/// Complete moving-average trend snapshot computed strictly from `Active` bars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrendAnalysis {
    pub active_bar_count: usize,
    pub latest_close: Option<Decimal>,
    pub ma5: WindowMetric<Decimal>,
    pub ma10: WindowMetric<Decimal>,
    pub ma20: WindowMetric<Decimal>,
    pub ma60: WindowMetric<Decimal>,
    /// `(close - ma5) / ma5 * 100`, rounded to 4 decimal places.
    pub bias_ma5: WindowMetric<Decimal>,
    /// `(close - ma10) / ma10 * 100`, rounded to 4 decimal places.
    pub bias_ma10: WindowMetric<Decimal>,
    /// `(close - ma20) / ma20 * 100`, rounded to 4 decimal places.
    pub bias_ma20: WindowMetric<Decimal>,
    pub trend_status: WindowMetric<TrendStatus>,
    pub bias_safety: WindowMetric<BiasSafety>,
}

/// Extract closing prices exclusively from [`BarStatus::Active`] bars (AGENTS.md Rule #11).
#[must_use]
pub fn active_closes(bars: &[ValidatedBar]) -> Vec<Decimal> {
    bars.iter()
        .filter(|bar| matches!(bar.status, BarStatus::Active))
        .filter_map(|bar| bar.close)
        .collect()
}

fn compute_ma_metric(closes: &[Decimal], period: usize) -> WindowMetric<Decimal> {
    if closes.len() < period {
        return WindowMetric::Incomplete {
            expected_days: period,
            actual_days: closes.len(),
            reason: format!(
                "MA{period} requires {period} active bars, only {} available",
                closes.len()
            ),
        };
    }
    match sma(closes, period) {
        Some(val) => WindowMetric::Valid(val.round_dp(MA_SCALE_DP)),
        None => WindowMetric::Unavailable {
            reason: format!("arithmetic overflow computing MA{period}"),
        },
    }
}

fn compute_bias_metric(
    latest_close: Option<Decimal>,
    ma_metric: &WindowMetric<Decimal>,
    period: usize,
) -> WindowMetric<Decimal> {
    let Some(close) = latest_close else {
        return WindowMetric::Unavailable {
            reason: "no active closing price available".to_owned(),
        };
    };
    match ma_metric {
        WindowMetric::Valid(ma) => {
            if *ma <= Decimal::ZERO {
                return WindowMetric::Unavailable {
                    reason: format!("non-positive MA{period} ({ma}) prevents bias calculation"),
                };
            }
            let one_hundred = Decimal::from(100);
            match close
                .checked_sub(*ma)
                .and_then(|d| d.checked_div(*ma))
                .and_then(|r| r.checked_mul(one_hundred))
            {
                Some(pct) => WindowMetric::Valid(pct.round_dp(BIAS_SCALE_DP)),
                None => WindowMetric::Unavailable {
                    reason: format!("arithmetic overflow computing bias_ma{period}"),
                },
            }
        }
        WindowMetric::Incomplete {
            expected_days,
            actual_days,
            reason,
        } => WindowMetric::Incomplete {
            expected_days: *expected_days,
            actual_days: *actual_days,
            reason: reason.clone(),
        },
        WindowMetric::Unavailable { reason } => WindowMetric::Unavailable {
            reason: reason.clone(),
        },
    }
}

/// Classify the 7-state DSA moving-average trend given valid `ma5`, `ma10`, `ma20`,
/// optional `ma60`, latest `close`, and optional prior-bar `(ma5_prev, ma10_prev)` spread.
#[must_use]
pub fn classify_trend_status(
    close: Decimal,
    ma5: Decimal,
    ma10: Decimal,
    ma20: Decimal,
    ma60: Option<Decimal>,
    prev_ma5_ma10: Option<(Decimal, Decimal)>,
) -> TrendStatus {
    let current_spread = ma5 - ma10;
    let prev_spread = prev_ma5_ma10.map(|(p5, p10)| p5 - p10);

    // Full bullish alignment: MA5 > MA10 > MA20
    if ma5 > ma10 && ma10 > ma20 {
        let spread_expanding = prev_spread.is_some_and(|ps| current_spread > ps);
        let long_term_aligned = ma60.is_some_and(|m60| ma20 > m60);
        if close > ma5 && (spread_expanding || long_term_aligned) {
            return TrendStatus::StrongBull;
        }
        return TrendStatus::Bull;
    }

    // Full bearish alignment: MA5 < MA10 < MA20
    if ma5 < ma10 && ma10 < ma20 {
        let spread_expanding = prev_spread.is_some_and(|ps| current_spread < ps);
        let long_term_aligned = ma60.is_some_and(|m60| ma20 < m60);
        if close < ma5 && (spread_expanding || long_term_aligned) {
            return TrendStatus::StrongBear;
        }
        return TrendStatus::Bear;
    }

    // Partial short-term bullish tilt (not fully aligned yet)
    if (ma5 > ma10 && close > ma20) || (ma5 > ma20 && close > ma5) {
        return TrendStatus::WeakBull;
    }

    // Partial short-term bearish tilt (not fully aligned yet)
    if (ma5 < ma10 && close < ma20) || (ma5 < ma20 && close < ma5) {
        return TrendStatus::WeakBear;
    }

    TrendStatus::Consolidation
}

/// Compute moving averages (`ma5`, `ma10`, `ma20`, `ma60`), percentage bias ratios
/// (`bias_ma5`, `bias_ma10`, `bias_ma20`), 7-state [`TrendStatus`], and [`BiasSafety`]
/// exclusively from `BarStatus::Active` bars.
#[must_use]
pub fn analyze_trend(bars: &[ValidatedBar]) -> TrendAnalysis {
    let closes = active_closes(bars);
    let active_bar_count = closes.len();
    let latest_close = closes.last().copied();

    let ma5 = compute_ma_metric(&closes, 5);
    let ma10 = compute_ma_metric(&closes, 10);
    let ma20 = compute_ma_metric(&closes, 20);
    let ma60 = compute_ma_metric(&closes, 60);

    let bias_ma5 = compute_bias_metric(latest_close, &ma5, 5);
    let bias_ma10 = compute_bias_metric(latest_close, &ma10, 10);
    let bias_ma20 = compute_bias_metric(latest_close, &ma20, 20);

    let bias_safety = bias_ma5.clone().map(BiasSafety::classify);

    let trend_status = match (
        latest_close,
        ma5.as_value(),
        ma10.as_value(),
        ma20.as_value(),
    ) {
        (Some(close), Some(&m5), Some(&m10), Some(&m20)) => {
            let prev_ma5_ma10 = if closes.len() >= 11 {
                let prev_slice = &closes[..closes.len() - 1];
                match (sma(prev_slice, 5), sma(prev_slice, 10)) {
                    (Some(p5), Some(p10)) => Some((p5.round_dp(MA_SCALE_DP), p10.round_dp(MA_SCALE_DP))),
                    _ => None,
                }
            } else {
                None
            };
            WindowMetric::Valid(classify_trend_status(
                close,
                m5,
                m10,
                m20,
                ma60.as_value().copied(),
                prev_ma5_ma10,
            ))
        }
        _ => WindowMetric::Incomplete {
            expected_days: 20,
            actual_days: active_bar_count,
            reason: format!(
                "TrendStatus requires at least 20 active bars (for MA5/MA10/MA20), only {active_bar_count} available"
            ),
        },
    };

    TrendAnalysis {
        active_bar_count,
        latest_close,
        ma5,
        ma10,
        ma20,
        ma60,
        bias_ma5,
        bias_ma10,
        bias_ma20,
        trend_status,
        bias_safety,
    }
}
