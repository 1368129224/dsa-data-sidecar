//! `dsa-validator`: Zero-float boundary types, strong unit newtypes, and domain
//! quality models for consuming `dsa-data-sidecar` HTTP JSON responses.

pub mod bar_validator;
pub mod domain;
pub mod error;
pub mod raw;
pub mod units;

pub use bar_validator::{
    ex_dividend_pct_deviation_threshold, ohlc_qfq_epsilon, validate_daily_bars,
    ValidatedBarsResult, RECENT_INCOMPLETE_WINDOW_DAYS,
};
pub use domain::{
    BarStatus, BarSufficiency, CompletenessLevel, CorporateActionFlag, DataQualityReport,
    ValidatedBar, WindowMetric,
};
pub use error::{IssueSeverity, ValidationIssue, ValidatorError};
pub use raw::{
    RawApiResponse, RawCapitalFlowData, RawDailyBar, RawDailyBarsData, RawEtfMetricsData,
    RawEtfShareChangeItem, RawHealthData, RawIndexValuationData, RawMarginBalanceData,
    RawProviderErrorDetail, RawRealtimeQuote, RawUpstreamFailureResponse,
};
pub use units::{AmountYuan, Pct, Shares, EXPECTED_VOLUME_UNIT};
