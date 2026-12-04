//! Top-level serializable `AnalysisSnapshot` and `analyze_security` entrypoint.

use chrono::{DateTime, NaiveDate, Utc};
use dsa_validator::{BarStatus, DataQualityReport, SecurityValidationBundle, WindowMetric};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::momentum::{analyze_momentum, MomentumAnalysis};
use crate::scorer::{
    evaluate_score_and_vetoes, RiskThresholds, RiskVeto, ScoreBreakdown, SignalVerdict,
    DEFAULT_BOX_BREAKDOWN_PCT, DEFAULT_CHASE_BIAS_LIMIT_PCT,
};
use crate::strategy_ext::{
    classify_instrument_type, default_etf_high_premium_veto_pct,
    default_undervalued_pe_percentile_pct, evaluate_etf_allocation, EtfAllocationPlan,
    InstrumentType, HIGH_ETF_PREMIUM_REASON,
};
use crate::trend::{analyze_trend, TrendAnalysis};
use crate::volatility::{analyze_volatility, VolatilityAnalysis};
use crate::volume::{analyze_volume, VolumeAnalysis};

/// Configuration knobs controlling risk veto thresholds and ETF strategy routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaEngineConfig {
    /// Optional explicit instrument classification overriding automatic code-prefix detection.
    pub instrument_type_override: Option<InstrumentType>,
    /// Maximum allowed 5-day bias percentage before triggering `ChaseHighBias5` (default `5.0%`).
    pub chase_bias_ma5_limit_pct: Decimal,
    /// Breakdown percentage below prior 20-day box low triggering `BoxBreakdownStopLoss` (default `5.0%`).
    pub box_breakdown_stop_pct: Decimal,
    /// Intraday ETF IOPV premium threshold triggering `high_premium_veto` (default `0.8%`).
    pub etf_high_premium_veto_pct: Decimal,
    /// Index PE historical percentile threshold triggering `undervalued_bonus` (default `30.0%`).
    pub undervalued_pe_percentile_pct: Decimal,
}

impl Default for TaEngineConfig {
    fn default() -> Self {
        Self {
            instrument_type_override: None,
            chase_bias_ma5_limit_pct: Decimal::from(DEFAULT_CHASE_BIAS_LIMIT_PCT),
            box_breakdown_stop_pct: Decimal::from(DEFAULT_BOX_BREAKDOWN_PCT),
            etf_high_premium_veto_pct: default_etf_high_premium_veto_pct(),
            undervalued_pe_percentile_pct: default_undervalued_pe_percentile_pct(),
        }
    }
}

/// Consolidated objective stop-loss reference prices derived from volatility & box geometry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectiveStopLevels {
    /// Current 20-day Donchian lower bound minus 5% (`donchian_low_20 * 0.95`).
    pub box_breakdown_stop: WindowMetric<Decimal>,
    /// Trailing volatility stop (`(latest_close - 2 * ATR(14)).max(0)`).
    pub atr_trailing_stop: WindowMetric<Decimal>,
    /// Prior trading session's 20-day Donchian floor used for stop-loss breakdown detection.
    pub prior_donchian_low_20: WindowMetric<Decimal>,
}

/// Complete, self-contained technical analysis snapshot ready for downstream Agent / MCP serialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisSnapshot {
    pub code: String,
    pub instrument_type: InstrumentType,
    pub latest_bar_date: Option<NaiveDate>,
    pub latest_close: Option<Decimal>,
    pub analyzed_at: DateTime<Utc>,
    pub data_quality: DataQualityReport,
    pub trend: TrendAnalysis,
    pub momentum: MomentumAnalysis,
    pub volatility: VolatilityAnalysis,
    pub volume: VolumeAnalysis,
    pub score: ScoreBreakdown,
    pub raw_verdict: SignalVerdict,
    pub final_verdict: SignalVerdict,
    pub risk_vetoes: Vec<RiskVeto>,
    pub stop_levels: ObjectiveStopLevels,
    pub etf_allocation: Option<EtfAllocationPlan>,
}

/// Top-level analysis entrypoint transforming a validated [`SecurityValidationBundle`]
/// into a complete, deterministic [`AnalysisSnapshot`].
#[must_use]
pub fn analyze_security(
    bundle: &SecurityValidationBundle,
    config: &TaEngineConfig,
) -> AnalysisSnapshot {
    let instrument_type = classify_instrument_type(&bundle.code, config.instrument_type_override);

    let latest_active_bar = bundle
        .bars
        .iter()
        .rev()
        .find(|bar| matches!(bar.status, BarStatus::Active) && bar.close.is_some());
    let latest_bar_date = latest_active_bar.map(|bar| bar.date);
    let latest_close = latest_active_bar.and_then(|bar| bar.close);

    let trend = analyze_trend(&bundle.bars);
    let momentum = analyze_momentum(&bundle.bars);
    let volatility = analyze_volatility(&bundle.bars);
    let volume = analyze_volume(&bundle.bars);

    let assessment = evaluate_score_and_vetoes(
        &bundle.bars,
        bundle.report.completeness,
        &trend,
        &momentum,
        &volatility,
        &volume,
        RiskThresholds {
            chase_bias_limit_pct: config.chase_bias_ma5_limit_pct,
            box_breakdown_stop_pct: config.box_breakdown_stop_pct,
        },
    );

    let etf_allocation = evaluate_etf_allocation(
        bundle,
        instrument_type,
        config.etf_high_premium_veto_pct,
        config.undervalued_pe_percentile_pct,
    );

    let mut risk_vetoes = assessment.vetoes;
    let mut final_verdict = assessment.final_verdict;

    if let Some(plan) = &etf_allocation {
        if plan.high_premium_veto {
            if let Some(pdr) = plan.premium_discount_rate_pct {
                risk_vetoes.push(RiskVeto::HighEtfPremium {
                    premium_discount_rate_pct: pdr,
                    reason: HIGH_ETF_PREMIUM_REASON.to_owned(),
                });
            }
            if matches!(final_verdict, SignalVerdict::StrongBuy | SignalVerdict::Buy) {
                final_verdict = SignalVerdict::Wait;
            }
        }
    }

    let box_breakdown_stop = match &volatility.donchian_box {
        WindowMetric::Valid(b) => WindowMetric::Valid(b.box_breakdown_stop),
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
    };

    let stop_levels = ObjectiveStopLevels {
        box_breakdown_stop,
        atr_trailing_stop: volatility.atr_trailing_stop.clone(),
        prior_donchian_low_20: assessment.prior_donchian_low_20,
    };

    AnalysisSnapshot {
        code: bundle.code.clone(),
        instrument_type,
        latest_bar_date,
        latest_close,
        analyzed_at: Utc::now(),
        data_quality: bundle.report.clone(),
        trend,
        momentum,
        volatility,
        volume,
        score: assessment.breakdown,
        raw_verdict: assessment.raw_verdict,
        final_verdict,
        risk_vetoes,
        stop_levels,
        etf_allocation,
    }
}
