//! Deterministic 6-dimension technical scorer and hard risk veto gates.
//!
//! Strictly obeys AGENTS.md Rules #7, #8, #11, and #13:
//! - Pure `Decimal` / integer scoring (zero `f32`/`f64`).
//! - Never fabricates scores for `WindowMetric::Incomplete` dimensions; instead
//!   pro-rates over available dimensions and lists missing ones in `degraded_dimensions`.
//! - Hard vetoes:
//!   - `bias_ma5 > 5.0%` -> `RiskVeto::ChaseHighBias5`, downgrades `StrongBuy`/`Buy` to `Wait`.
//!   - `close < prior_donchian_low_20 * (1 - 5%)` -> `RiskVeto::BoxBreakdownStopLoss`,
//!     forces `Sell` or `StrongSell`.

use dsa_validator::{BarStatus, CompletenessLevel, ValidatedBar, WindowMetric};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::momentum::{MacdSignal, MomentumAnalysis, RsiZone};
use crate::trend::{BiasSafety, TrendAnalysis, TrendStatus};
use crate::volatility::{VolatilityAnalysis, DONCHIAN_PERIOD};
use crate::volume::{VolumeAnalysis, VolumePattern};

/// Default maximum 5-day bias percentage before triggering `ChaseHighBias5` veto (`5.0%`).
pub const DEFAULT_CHASE_BIAS_LIMIT_PCT: i64 = 5;

/// Default breakdown percentage below prior 20-day box low triggering stop-loss (`5.0%`).
pub const DEFAULT_BOX_BREAKDOWN_PCT: i64 = 5;

/// Standard Chinese veto reason required when `bias_ma5 > 5.0%`.
pub const CHASE_HIGH_BIAS5_REASON: &str = "5日乖离率超5%，触发防追高铁律，等待缩量回踩";

const WEIGHT_TREND: u8 = 30;
const WEIGHT_BIAS_SAFETY: u8 = 20;
const WEIGHT_VOLUME: u8 = 15;
const WEIGHT_MACD: u8 = 15;
const WEIGHT_BOX_SUPPORT: u8 = 10;
const WEIGHT_RSI: u8 = 10;

/// Final actionable signal tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalVerdict {
    StrongBuy,
    Buy,
    Wait,
    Sell,
    StrongSell,
}

/// Deterministic hard risk veto overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RiskVeto {
    /// `bias_ma5 > 5.0%` — suppresses `StrongBuy`/`Buy` down to `Wait`.
    ChaseHighBias5 {
        bias_ma5_pct: Decimal,
        reason: String,
    },
    /// Latest close broke > 5.0% below prior day's 20-day Donchian box floor — forces `Sell`/`StrongSell`.
    BoxBreakdownStopLoss {
        close: Decimal,
        prior_donchian_low_20: Decimal,
        breakdown_threshold: Decimal,
        drop_below_low_pct: Decimal,
        reason: String,
    },
    /// Onshore ETF intraday premium > 0.8% — forbids market chase-buying (`StrongBuy`/`Buy` -> `Wait`).
    HighEtfPremium {
        premium_discount_rate_pct: Decimal,
        reason: String,
    },
    /// Upstream `DataQualityReport` was `Rejected` — forbids buy signals.
    DataQualityRejected { reason: String },
}

/// Six-dimension deterministic score breakdown (`0..=100`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoreBreakdown {
    /// Trend alignment score (`0..=30`), `None` if `Incomplete`.
    pub trend: Option<u8>,
    /// 5-day bias safety score (`0..=20`), `None` if `Incomplete`.
    pub bias_safety: Option<u8>,
    /// Volume-price cooperation score (`0..=15`), `None` if `Incomplete`.
    pub volume: Option<u8>,
    /// MACD momentum score (`0..=15`), `None` if `Incomplete`.
    pub macd: Option<u8>,
    /// 20-day Donchian box support position score (`0..=10`), `None` if `Incomplete`.
    pub box_support: Option<u8>,
    /// RSI zone score (`0..=10`), `None` if `Incomplete`.
    pub rsi: Option<u8>,
    /// Unscaled sum of available dimensions.
    pub raw_score: u8,
    /// Sum of maximum possible weights across available dimensions (`<= 100`).
    pub available_max_score: u8,
    /// Final normalized score (`0..=100`), pro-rated when any dimension is degraded.
    pub total_score: u8,
    /// Explicit list of dimensions excluded due to `Incomplete` / `Unavailable` windows.
    pub degraded_dimensions: Vec<String>,
}

/// Result of deterministic scoring and hard risk veto evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoreAssessment {
    pub breakdown: ScoreBreakdown,
    pub raw_verdict: SignalVerdict,
    pub final_verdict: SignalVerdict,
    pub vetoes: Vec<RiskVeto>,
    pub prior_donchian_low_20: WindowMetric<Decimal>,
}

/// Compute the prior trading day's 20-day Donchian box lower bound (excluding today's bar).
///
/// Requires at least 21 `Active` bars (20 prior active bars + today) so today's
/// potential breakdown bar does not drag down the reference floor.
#[must_use]
pub fn compute_prior_donchian_low_20(bars: &[ValidatedBar]) -> WindowMetric<Decimal> {
    let active_lows: Vec<Decimal> = bars
        .iter()
        .filter(|bar| matches!(bar.status, BarStatus::Active))
        .filter_map(|bar| bar.low)
        .collect();

    let required = DONCHIAN_PERIOD + 1;
    if active_lows.len() < required {
        return WindowMetric::Incomplete {
            expected_days: required,
            actual_days: active_lows.len(),
            reason: format!(
                "prior 20-day Donchian low requires {required} active bars, only {} available",
                active_lows.len()
            ),
        };
    }

    let prior_window = &active_lows[active_lows.len() - required..active_lows.len() - 1];
    let mut min_low = prior_window[0];
    for &low in &prior_window[1..] {
        if low < min_low {
            min_low = low;
        }
    }
    WindowMetric::Valid(min_low)
}

fn score_trend_dimension(trend: &TrendAnalysis) -> Option<u8> {
    trend.trend_status.as_value().map(|status| match status {
        TrendStatus::StrongBull => 30,
        TrendStatus::Bull => 25,
        TrendStatus::WeakBull => 18,
        TrendStatus::Consolidation => 12,
        TrendStatus::WeakBear => 6,
        TrendStatus::Bear => 3,
        TrendStatus::StrongBear => 0,
    })
}

fn score_bias_dimension(trend: &TrendAnalysis) -> Option<u8> {
    match (trend.bias_safety.as_value(), trend.bias_ma5.as_value()) {
        (Some(BiasSafety::OptimalDip), Some(&bias)) => {
            if bias < Decimal::from(-8) {
                Some(14)
            } else if bias < Decimal::from(-5) {
                Some(16)
            } else {
                Some(20)
            }
        }
        (Some(BiasSafety::OptimalDip), None) => Some(20),
        (Some(BiasSafety::Acceptable), _) => Some(12),
        (Some(BiasSafety::ChaseDanger), _) => Some(0),
        _ => None,
    }
}

fn score_volume_dimension(volume: &VolumeAnalysis) -> Option<u8> {
    volume.pattern.as_value().map(|pattern| match pattern {
        VolumePattern::ShrinkPullback => 15,
        VolumePattern::HeavyBreakout => 13,
        VolumePattern::Normal => 9,
        VolumePattern::ShrinkConsolidation => 7,
        VolumePattern::HeavyDrop => 0,
    })
}

fn score_macd_dimension(momentum: &MomentumAnalysis) -> Option<u8> {
    momentum.macd.as_value().map(|macd| match macd.signal {
        MacdSignal::GoldenCrossAboveZero => 15,
        MacdSignal::CrossAboveZero => 13,
        MacdSignal::GoldenCrossBelowZero => 12,
        MacdSignal::BullishContinuation => 11,
        MacdSignal::Neutral => 7,
        MacdSignal::CrossBelowZero => 3,
        MacdSignal::BearishContinuation => 2,
        MacdSignal::DeathCross => 0,
    })
}

fn score_box_support_dimension(volatility: &VolatilityAnalysis) -> Option<u8> {
    let box20 = volatility.donchian_box.as_value()?;
    let pos = box20.box_position_pct?;
    if pos <= Decimal::from(25) {
        Some(10)
    } else if pos <= Decimal::from(50) {
        Some(8)
    } else if pos <= Decimal::from(75) {
        Some(5)
    } else if pos <= Decimal::from(90) {
        Some(3)
    } else {
        Some(1)
    }
}

fn score_rsi_dimension(momentum: &MomentumAnalysis) -> Option<u8> {
    momentum.rsi_zone.as_value().map(|zone| match zone {
        RsiZone::Strong => 10,
        RsiZone::Oversold => 9,
        RsiZone::Neutral => 8,
        RsiZone::Weak => 7,
        RsiZone::Overbought => 2,
    })
}

fn map_score_to_verdict(total_score: u8, available_max_score: u8) -> SignalVerdict {
    if available_max_score == 0 {
        return SignalVerdict::Wait;
    }
    match total_score {
        80..=100 => SignalVerdict::StrongBuy,
        65..=79 => SignalVerdict::Buy,
        40..=64 => SignalVerdict::Wait,
        25..=39 => SignalVerdict::Sell,
        _ => SignalVerdict::StrongSell,
    }
}

/// Configurable thresholds for hard risk veto rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskThresholds {
    pub chase_bias_limit_pct: Decimal,
    pub box_breakdown_stop_pct: Decimal,
}

impl Default for RiskThresholds {
    fn default() -> Self {
        Self {
            chase_bias_limit_pct: Decimal::from(DEFAULT_CHASE_BIAS_LIMIT_PCT),
            box_breakdown_stop_pct: Decimal::from(DEFAULT_BOX_BREAKDOWN_PCT),
        }
    }
}

/// Evaluate deterministic 6-dimension scores and apply hard risk veto rules.
#[must_use]
pub fn evaluate_score_and_vetoes(
    bars: &[ValidatedBar],
    completeness: CompletenessLevel,
    trend: &TrendAnalysis,
    momentum: &MomentumAnalysis,
    volatility: &VolatilityAnalysis,
    volume: &VolumeAnalysis,
    thresholds: RiskThresholds,
) -> ScoreAssessment {
    let trend_score = score_trend_dimension(trend);
    let bias_score = score_bias_dimension(trend);
    let volume_score = score_volume_dimension(volume);
    let macd_score = score_macd_dimension(momentum);
    let box_score = score_box_support_dimension(volatility);
    let rsi_score = score_rsi_dimension(momentum);

    let mut raw_score: u8 = 0;
    let mut available_max_score: u8 = 0;
    let mut degraded_dimensions: Vec<String> = Vec::new();

    for (name, weight, score_opt) in [
        ("trend", WEIGHT_TREND, trend_score),
        ("bias_safety", WEIGHT_BIAS_SAFETY, bias_score),
        ("volume", WEIGHT_VOLUME, volume_score),
        ("macd", WEIGHT_MACD, macd_score),
        ("box_support", WEIGHT_BOX_SUPPORT, box_score),
        ("rsi", WEIGHT_RSI, rsi_score),
    ] {
        if let Some(s) = score_opt {
            raw_score = raw_score.saturating_add(s);
            available_max_score = available_max_score.saturating_add(weight);
        } else {
            degraded_dimensions.push(name.to_owned());
        }
    }

    let total_score: u8 = if available_max_score == 0 {
        0
    } else if available_max_score == 100 {
        raw_score.min(100)
    } else {
        let scaled = ((Decimal::from(raw_score) * Decimal::from(100))
            / Decimal::from(available_max_score))
        .round_dp(0);
        u8::try_from(scaled).unwrap_or(100).min(100)
    };

    let breakdown = ScoreBreakdown {
        trend: trend_score,
        bias_safety: bias_score,
        volume: volume_score,
        macd: macd_score,
        box_support: box_score,
        rsi: rsi_score,
        raw_score,
        available_max_score,
        total_score,
        degraded_dimensions,
    };

    let raw_verdict = map_score_to_verdict(total_score, available_max_score);
    let mut final_verdict = raw_verdict;
    let mut vetoes: Vec<RiskVeto> = Vec::new();

    // Veto 0: Rejected upstream data quality forbids buy signals
    if completeness == CompletenessLevel::Rejected {
        vetoes.push(RiskVeto::DataQualityRejected {
            reason: "上游数据质量被拒绝（CompletenessLevel::Rejected），禁止发出买入信号"
                .to_owned(),
        });
        if matches!(final_verdict, SignalVerdict::StrongBuy | SignalVerdict::Buy) {
            final_verdict = SignalVerdict::Wait;
        }
    }

    // Veto A: ChaseHighBias5 (bias_ma5 > 5.0% -> suppress StrongBuy/Buy to Wait)
    if let Some(&bias_ma5) = trend.bias_ma5.as_value() {
        if bias_ma5 > thresholds.chase_bias_limit_pct {
            vetoes.push(RiskVeto::ChaseHighBias5 {
                bias_ma5_pct: bias_ma5,
                reason: CHASE_HIGH_BIAS5_REASON.to_owned(),
            });
            if matches!(final_verdict, SignalVerdict::StrongBuy | SignalVerdict::Buy) {
                final_verdict = SignalVerdict::Wait;
            }
        }
    }

    // Veto B: BoxBreakdownStopLoss (close breaks > 5.0% below prior 20d box floor -> force Sell/StrongSell)
    let prior_donchian_low_20 = compute_prior_donchian_low_20(bars);
    if let (Some(close), Some(&prior_low)) = (trend.latest_close, prior_donchian_low_20.as_value())
    {
        if prior_low > Decimal::ZERO {
            let one_hundred = Decimal::from(100);
            let factor = Decimal::ONE - (thresholds.box_breakdown_stop_pct / one_hundred);
            let breakdown_threshold = (prior_low * factor).round_dp(4);
            let drop_below_low_pct = (((prior_low - close) / prior_low) * one_hundred).round_dp(4);

            if drop_below_low_pct > thresholds.box_breakdown_stop_pct {
                vetoes.push(RiskVeto::BoxBreakdownStopLoss {
                    close,
                    prior_donchian_low_20: prior_low,
                    breakdown_threshold,
                    drop_below_low_pct,
                    reason: format!(
                        "收盘价({close})跌破前一日20日箱体下沿({prior_low})达{drop_below_low_pct}%（超{}%止损线），触发破位止损",
                        thresholds.box_breakdown_stop_pct
                    ),
                });
                final_verdict = if drop_below_low_pct >= Decimal::from(8) || total_score < 40 {
                    SignalVerdict::StrongSell
                } else {
                    SignalVerdict::Sell
                };
            }
        }
    }

    ScoreAssessment {
        breakdown,
        raw_verdict,
        final_verdict,
        vetoes,
        prior_donchian_low_20,
    }
}
