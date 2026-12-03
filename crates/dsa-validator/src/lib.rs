//! `dsa-validator`: Zero-float boundary types, strong unit newtypes, and
//! strict validators for consuming `dsa-data-sidecar` HTTP JSON responses.

pub mod bar_validator;
pub mod domain;
pub mod error;
pub mod flow_validator;
pub mod quote_validator;
pub mod raw;
pub mod units;

use std::collections::BTreeSet;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

pub use bar_validator::{
    ex_dividend_pct_deviation_threshold, ohlc_qfq_epsilon, validate_daily_bars,
    ValidatedBarsResult, RECENT_INCOMPLETE_WINDOW_DAYS,
};
pub use domain::{
    BarStatus, BarSufficiency, CompletenessLevel, CorporateActionFlag, DataQualityReport,
    ValidatedBar, WindowMetric,
};
pub use error::{IssueSeverity, ValidationIssue, ValidatorError};
pub use flow_validator::{
    validate_capital_flow, CapitalFlowWindowSummary, ValidatedCapitalFlow,
    ValidatedDailyCapitalFlow, CAPITAL_FLOW_MEDIUM_WINDOW_DAYS, CAPITAL_FLOW_SHORT_WINDOW_DAYS,
};
pub use quote_validator::{
    validate_etf_metrics, validate_index_valuation, validate_realtime_quote, ValidatedEtfMetrics,
    ValidatedEtfMetricsResult, ValidatedEtfShareChange, ValidatedIndexValuation,
    ValidatedIndexValuationResult, ValidatedMarginBalance, ValidatedRealtimeQuote,
    ValidatedRealtimeQuoteResult,
};
pub use raw::{
    RawApiResponse, RawCapitalFlowData, RawDailyBar, RawDailyBarsData, RawDailyCapitalFlow,
    RawEtfMetricsData, RawEtfShareChangeItem, RawHealthData, RawIndexValuationData,
    RawMarginBalanceData, RawProviderErrorDetail, RawRealtimeQuote, RawUpstreamFailureResponse,
};
pub use units::{AmountYuan, Pct, Shares, EXPECTED_VOLUME_UNIT};

/// Borrowed raw upstream payloads for a single stock or ETF to be validated atomically.
#[derive(Debug, Clone, Copy)]
pub struct RawSecurityBundleInput<'a> {
    pub daily_bars: &'a RawApiResponse<RawDailyBarsData>,
    pub realtime_quote: Option<&'a RawApiResponse<RawRealtimeQuote>>,
    pub capital_flow: Option<&'a RawApiResponse<RawCapitalFlowData>>,
    pub etf_metrics: Option<&'a RawApiResponse<RawEtfMetricsData>>,
    pub index_valuation: Option<&'a RawApiResponse<RawIndexValuationData>>,
}

/// Unified validated output for a single stock or ETF alongside an aggregated [`DataQualityReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityValidationBundle {
    pub code: String,
    pub bars: Vec<ValidatedBar>,
    pub realtime_quote: Option<ValidatedRealtimeQuote>,
    pub capital_flow: Option<ValidatedCapitalFlow>,
    pub etf_metrics: Option<ValidatedEtfMetrics>,
    pub index_valuation: Option<ValidatedIndexValuation>,
    pub report: DataQualityReport,
}

impl SecurityValidationBundle {
    /// Validate all provided upstream responses for a single stock or ETF in one call.
    ///
    /// Uses the validated `Active` trading dates from `daily_bars` as the reference
    /// calendar for capital-flow completeness window checks, and merges all
    /// sub-reports into one unified [`DataQualityReport`].
    pub fn validate(input: RawSecurityBundleInput<'_>) -> Result<Self, ValidatorError> {
        let bars_res = validate_daily_bars(input.daily_bars)?;
        let active_bar_dates: Vec<NaiveDate> = bars_res
            .bars
            .iter()
            .filter(|bar| bar.is_active())
            .map(|bar| bar.date)
            .collect();

        let mut merged_completeness = bars_res.report.completeness;
        let mut merged_missing: BTreeSet<String> =
            bars_res.report.missing_fields.iter().cloned().collect();
        let mut merged_issues: Vec<ValidationIssue> = bars_res.report.issues.clone();

        let mut merge_sub_report = |sub: &DataQualityReport| {
            // CompletenessLevel derives Ord with Complete < Degraded < Rejected
            if sub.completeness > merged_completeness {
                merged_completeness = sub.completeness;
            }
            for field in &sub.missing_fields {
                merged_missing.insert(field.clone());
            }
            merged_issues.extend(sub.issues.iter().cloned());
        };

        let realtime_quote = match input.realtime_quote {
            Some(raw_quote) => {
                let res = validate_realtime_quote(raw_quote)?;
                merge_sub_report(&res.report);
                Some(res.quote)
            }
            None => None,
        };

        let capital_flow = match input.capital_flow {
            Some(raw_cf) => {
                let res = validate_capital_flow(raw_cf, &active_bar_dates)?;
                merge_sub_report(&res.report);
                Some(res)
            }
            None => None,
        };

        let etf_metrics = match input.etf_metrics {
            Some(raw_etf) => {
                let res = validate_etf_metrics(raw_etf)?;
                merge_sub_report(&res.report);
                Some(res.metrics)
            }
            None => None,
        };

        let index_valuation = match input.index_valuation {
            Some(raw_val) => {
                let res = validate_index_valuation(raw_val)?;
                merge_sub_report(&res.report);
                Some(res.valuation)
            }
            None => None,
        };

        let merged_report = DataQualityReport {
            code: bars_res.code.clone(),
            source: bars_res.report.source,
            upstream_commit: bars_res.report.upstream_commit,
            fetched_at: bars_res.report.fetched_at,
            completeness: merged_completeness,
            sufficiency: bars_res.report.sufficiency,
            total_bars: bars_res.report.total_bars,
            active_bars: bars_res.report.active_bars,
            suspended_bars: bars_res.report.suspended_bars,
            missing_fields: merged_missing.into_iter().collect(),
            corporate_action_flags: bars_res.report.corporate_action_flags,
            issues: merged_issues,
        };

        Ok(Self {
            code: bars_res.code,
            bars: bars_res.bars,
            realtime_quote,
            capital_flow,
            etf_metrics,
            index_valuation,
            report: merged_report,
        })
    }
}
