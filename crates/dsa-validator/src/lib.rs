//! `dsa-validator`: Zero-float boundary types, strong unit newtypes, and domain
//! quality models for consuming `dsa-data-sidecar` HTTP JSON responses.

pub mod domain;
pub mod error;
pub mod raw;
pub mod units;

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
