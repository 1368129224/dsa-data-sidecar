//! Momentum indicators: A-share standard MACD(12, 26, 9) and Wilder RSI(6, 12, 24).
//!
//! Strictly obeys AGENTS.md Rules #11 & #12:
//! - Filters `ValidatedBar` slices to [`BarStatus::Active`] ONLY.
//! - `macd_bar = (dif - dea) * 2`.
//! - RSI uses Wilder smoothing (`alpha = 1 / N`, Tonghuashun `SMA(X, N, 1)`).

use dsa_validator::{ValidatedBar, WindowMetric};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::math::{ema_series, wilder_rma_series};
use crate::trend::active_closes;

pub const MACD_FAST_SPAN: usize = 12;
pub const MACD_SLOW_SPAN: usize = 26;
pub const MACD_SIGNAL_SPAN: usize = 9;
pub const MACD_MIN_ACTIVE_BARS: usize = 26;

const INDICATOR_SCALE_DP: u32 = 6;
const RSI_SCALE_DP: u32 = 4;

/// A-share MACD(12, 26, 9) directional and crossover classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacdSignal {
    /// 零轴上金叉: DIF crossed above DEA while both are positive.
    GoldenCrossAboveZero,
    /// 水下金叉: DIF crossed above DEA at or below the zero axis.
    GoldenCrossBelowZero,
    /// 上穿零轴: DIF crossed from `<= 0` to `> 0`.
    CrossAboveZero,
    /// 下穿零轴: DIF crossed from `>= 0` to `< 0`.
    CrossBelowZero,
    /// 死叉: DIF crossed below DEA.
    DeathCross,
    /// 多头延续: DIF remains above DEA with positive momentum.
    BullishContinuation,
    /// 空头延续: DIF remains below DEA with negative momentum.
    BearishContinuation,
    /// 中性粘合: Zero volatility or non-directional equilibrium.
    Neutral,
}

/// Latest and prior-session MACD(12, 26, 9) values (`macd_bar = (dif - dea) * 2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacdData {
    pub dif: Decimal,
    pub dea: Decimal,
    pub macd_bar: Decimal,
    pub prev_dif: Decimal,
    pub prev_dea: Decimal,
    pub prev_macd_bar: Decimal,
    pub signal: MacdSignal,
}

/// RSI overbought / oversold zone classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RsiZone {
    /// `RSI >= 80` — severely overbought.
    Overbought,
    /// `60 <= RSI < 80` — bullish momentum zone.
    Strong,
    /// `40 < RSI < 60` — balanced neutral zone.
    Neutral,
    /// `20 < RSI <= 40` — weak momentum zone.
    Weak,
    /// `RSI <= 20` — severely oversold.
    Oversold,
}

impl RsiZone {
    /// Classify an RSI value (`0..=100`) into a deterministic zone.
    #[must_use]
    pub fn classify(rsi: Decimal) -> Self {
        if rsi >= Decimal::from(80) {
            Self::Overbought
        } else if rsi >= Decimal::from(60) {
            Self::Strong
        } else if rsi > Decimal::from(40) {
            Self::Neutral
        } else if rsi > Decimal::from(20) {
            Self::Weak
        } else {
            Self::Oversold
        }
    }
}

/// Combined MACD(12, 26, 9) and RSI(6, 12, 24) momentum snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MomentumAnalysis {
    pub active_bar_count: usize,
    pub macd: WindowMetric<MacdData>,
    pub rsi6: WindowMetric<Decimal>,
    pub rsi12: WindowMetric<Decimal>,
    pub rsi24: WindowMetric<Decimal>,
    pub rsi_zone: WindowMetric<RsiZone>,
}

/// Classify the MACD signal from previous and current `(dif, dea)` pairs.
#[must_use]
pub fn classify_macd_signal(
    prev_dif: Decimal,
    prev_dea: Decimal,
    dif: Decimal,
    dea: Decimal,
) -> MacdSignal {
    let zero = Decimal::ZERO;

    // 1. Golden cross (DIF crosses above DEA)
    if prev_dif <= prev_dea && dif > dea {
        if dif > zero && dea > zero {
            return MacdSignal::GoldenCrossAboveZero;
        }
        return MacdSignal::GoldenCrossBelowZero;
    }

    // 2. Death cross (DIF crosses below DEA)
    if prev_dif >= prev_dea && dif < dea {
        return MacdSignal::DeathCross;
    }

    // 3. Zero-axis crossovers
    if prev_dif <= zero && dif > zero {
        return MacdSignal::CrossAboveZero;
    }
    if prev_dif >= zero && dif < zero {
        return MacdSignal::CrossBelowZero;
    }

    // 4. Trend continuation vs neutral
    if dif > dea && (dif > zero || dif > prev_dif) {
        MacdSignal::BullishContinuation
    } else if dif < dea && (dif < zero || dif < prev_dif) {
        MacdSignal::BearishContinuation
    } else {
        MacdSignal::Neutral
    }
}

fn compute_macd(closes: &[Decimal]) -> WindowMetric<MacdData> {
    if closes.len() < MACD_MIN_ACTIVE_BARS {
        return WindowMetric::Incomplete {
            expected_days: MACD_MIN_ACTIVE_BARS,
            actual_days: closes.len(),
            reason: format!(
                "MACD(12,26,9) requires at least {MACD_MIN_ACTIVE_BARS} active bars, only {} available",
                closes.len()
            ),
        };
    }

    let ema_fast = ema_series(closes, MACD_FAST_SPAN);
    let ema_slow = ema_series(closes, MACD_SLOW_SPAN);
    let dif_series: Vec<Decimal> = ema_fast
        .iter()
        .zip(ema_slow.iter())
        .map(|(&f, &s)| f - s)
        .collect();
    let dea_series = ema_series(&dif_series, MACD_SIGNAL_SPAN);

    let n = closes.len();
    let dif = dif_series[n - 1].round_dp(INDICATOR_SCALE_DP);
    let dea = dea_series[n - 1].round_dp(INDICATOR_SCALE_DP);
    let macd_bar =
        ((dif_series[n - 1] - dea_series[n - 1]) * Decimal::TWO).round_dp(INDICATOR_SCALE_DP);

    let prev_dif = dif_series[n - 2].round_dp(INDICATOR_SCALE_DP);
    let prev_dea = dea_series[n - 2].round_dp(INDICATOR_SCALE_DP);
    let prev_macd_bar =
        ((dif_series[n - 2] - dea_series[n - 2]) * Decimal::TWO).round_dp(INDICATOR_SCALE_DP);

    let signal = classify_macd_signal(prev_dif, prev_dea, dif, dea);

    WindowMetric::Valid(MacdData {
        dif,
        dea,
        macd_bar,
        prev_dif,
        prev_dea,
        prev_macd_bar,
        signal,
    })
}

fn compute_rsi(closes: &[Decimal], period: usize) -> WindowMetric<Decimal> {
    let required_bars = period + 1;
    if closes.len() < required_bars {
        return WindowMetric::Incomplete {
            expected_days: required_bars,
            actual_days: closes.len(),
            reason: format!(
                "RSI({period}) requires at least {required_bars} active bars, only {} available",
                closes.len()
            ),
        };
    }

    let mut gains = Vec::with_capacity(closes.len() - 1);
    let mut losses = Vec::with_capacity(closes.len() - 1);
    for pair in closes.windows(2) {
        let delta = pair[1] - pair[0];
        if delta > Decimal::ZERO {
            gains.push(delta);
            losses.push(Decimal::ZERO);
        } else if delta < Decimal::ZERO {
            gains.push(Decimal::ZERO);
            losses.push(-delta);
        } else {
            gains.push(Decimal::ZERO);
            losses.push(Decimal::ZERO);
        }
    }

    let avg_gains = wilder_rma_series(&gains, period);
    let avg_losses = wilder_rma_series(&losses, period);

    let (Some(&avg_gain), Some(&avg_loss)) = (avg_gains.last(), avg_losses.last()) else {
        return WindowMetric::Unavailable {
            reason: format!("empty Wilder RMA series for RSI({period})"),
        };
    };

    let denom = avg_gain + avg_loss;
    let rsi = if denom.is_zero() {
        // Zero price movement across the entire series -> neutral 50
        Decimal::from(50)
    } else if avg_loss.is_zero() {
        // Consecutive limit-ups / pure gains -> 100 without division by zero
        Decimal::from(100)
    } else if avg_gain.is_zero() {
        Decimal::ZERO
    } else {
        ((avg_gain / denom) * Decimal::from(100)).round_dp(RSI_SCALE_DP)
    };

    WindowMetric::Valid(rsi)
}

/// Compute MACD(12, 26, 9) and Wilder RSI(6, 12, 24) exclusively from `Active` bars.
#[must_use]
pub fn analyze_momentum(bars: &[ValidatedBar]) -> MomentumAnalysis {
    let closes = active_closes(bars);
    let active_bar_count = closes.len();

    let macd = compute_macd(&closes);
    let rsi6 = compute_rsi(&closes, 6);
    let rsi12 = compute_rsi(&closes, 12);
    let rsi24 = compute_rsi(&closes, 24);
    let rsi_zone = rsi6.clone().map(RsiZone::classify);

    MomentumAnalysis {
        active_bar_count,
        macd,
        rsi6,
        rsi12,
        rsi24,
        rsi_zone,
    }
}
