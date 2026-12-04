//! `dsa-ta-engine`: Pure-`Decimal` technical analysis engine with A-share
//! software & Pandas formula parity, deterministic 6-dimension scoring,
//! hard risk vetoes, and ETF phased-allocation strategy state machine.

pub mod math;
pub mod momentum;
pub mod scorer;
pub mod snapshot;
pub mod strategy_ext;
pub mod trend;
pub mod volatility;
pub mod volume;

pub use math::{ema_series, sample_std_dev, sma, wilder_rma_series, SQRT_OUTPUT_SCALE_DP};
pub use momentum::{
    analyze_momentum, classify_macd_signal, MacdData, MacdSignal, MomentumAnalysis, RsiZone,
    MACD_FAST_SPAN, MACD_MIN_ACTIVE_BARS, MACD_SIGNAL_SPAN, MACD_SLOW_SPAN,
};
pub use scorer::{
    compute_prior_donchian_low_20, evaluate_score_and_vetoes, RiskThresholds, RiskVeto,
    ScoreAssessment, ScoreBreakdown, SignalVerdict, CHASE_HIGH_BIAS5_REASON,
    DEFAULT_BOX_BREAKDOWN_PCT, DEFAULT_CHASE_BIAS_LIMIT_PCT,
};
pub use snapshot::{analyze_security, AnalysisSnapshot, ObjectiveStopLevels, TaEngineConfig};
pub use strategy_ext::{
    classify_instrument_type, default_etf_high_premium_veto_pct,
    default_undervalued_pe_percentile_pct, evaluate_etf_allocation, EtfAllocationPlan,
    InstrumentType, ETF_DRAWDOWN_LOOKBACK_DAYS, HIGH_ETF_PREMIUM_REASON,
};
pub use trend::{
    active_closes, analyze_trend, classify_trend_status, BiasSafety, TrendAnalysis, TrendStatus,
    BIAS_SCALE_DP, MA_SCALE_DP,
};
pub use volatility::{
    analyze_volatility, BollingerBands, DonchianBox, VolatilityAnalysis, ATR_PERIOD, BOLL_PERIOD,
    DONCHIAN_PERIOD,
};
pub use volume::{
    analyze_volume, classify_volume_pattern, VolumeAnalysis, VolumePattern, VMA_MEDIUM_PERIOD,
    VMA_SHORT_PERIOD, VOL_RATIO_MIN_ACTIVE_BARS,
};
