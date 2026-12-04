//! `dsa-ta-engine`: Pure-`Decimal` technical analysis engine with A-share
//! software & Pandas formula parity and deterministic risk vetoes.

pub mod math;
pub mod momentum;
pub mod trend;
pub mod volatility;
pub mod volume;

pub use math::{ema_series, sample_std_dev, sma, wilder_rma_series, SQRT_OUTPUT_SCALE_DP};
pub use momentum::{
    analyze_momentum, classify_macd_signal, MacdData, MacdSignal, MomentumAnalysis, RsiZone,
    MACD_FAST_SPAN, MACD_MIN_ACTIVE_BARS, MACD_SIGNAL_SPAN, MACD_SLOW_SPAN,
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
