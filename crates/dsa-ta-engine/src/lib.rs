//! `dsa-ta-engine`: Pure-`Decimal` technical analysis engine with A-share
//! software & Pandas formula parity and deterministic risk vetoes.

pub mod math;
pub mod trend;

pub use math::{ema_series, sample_std_dev, sma, wilder_rma_series, SQRT_OUTPUT_SCALE_DP};
pub use trend::{
    active_closes, analyze_trend, classify_trend_status, BiasSafety, TrendAnalysis, TrendStatus,
    BIAS_SCALE_DP, MA_SCALE_DP,
};
