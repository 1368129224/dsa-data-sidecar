//! Completeness & bounds validators for realtime quotes, ETF metrics, and index valuation.

use std::collections::BTreeSet;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::domain::{BarSufficiency, CompletenessLevel, DataQualityReport};
use crate::error::{IssueSeverity, ValidationIssue, ValidatorError};
use crate::raw::{RawApiResponse, RawEtfMetricsData, RawIndexValuationData, RawRealtimeQuote};
use crate::units::{AmountYuan, Pct, Shares, EXPECTED_VOLUME_UNIT};

const MAX_PERCENT_BOUND: i64 = 100;
const MAX_ETF_PREMIUM_DISCOUNT_ABS: i64 = 30;

// ======================================================================
// 1. Validated Domain Structs
// ======================================================================

/// Validated realtime quote snapshot (zero floats, explicit `Shares` volume).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedRealtimeQuote {
    pub code: String,
    pub name: Option<String>,
    pub market: Option<String>,
    pub currency: Option<String>,
    pub price: Decimal,
    pub change_pct: Option<Pct>,
    pub change_amount: Option<Decimal>,
    pub open_price: Option<Decimal>,
    pub high: Option<Decimal>,
    pub low: Option<Decimal>,
    pub pre_close: Option<Decimal>,
    pub volume: Option<Shares>,
    pub amount: Option<AmountYuan>,
    pub volume_ratio: Option<Decimal>,
    pub turnover_rate: Option<Pct>,
    pub amplitude: Option<Pct>,
    pub pe_ratio: Option<Decimal>,
    pub pb_ratio: Option<Decimal>,
    pub total_mv: Option<AmountYuan>,
    pub circ_mv: Option<AmountYuan>,
    pub provider_timestamp: Option<String>,
    pub quote_date: Option<String>,
    pub is_stale: Option<bool>,
    pub stale_seconds: Option<i64>,
}

/// Output of [`validate_realtime_quote`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedRealtimeQuoteResult {
    pub quote: ValidatedRealtimeQuote,
    pub report: DataQualityReport,
}

/// Validated daily ETF share-change entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedEtfShareChange {
    pub date: Option<String>,
    pub shares: Option<Decimal>,
    pub share_change: Option<Decimal>,
    pub share_change_pct: Option<Pct>,
}

/// Validated onshore ETF metrics (IOPV, premium/discount, share changes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedEtfMetrics {
    pub code: String,
    pub name: Option<String>,
    pub price: Decimal,
    pub iopv: Option<Decimal>,
    pub premium_discount_rate: Option<Pct>,
    pub latest_shares: Option<Decimal>,
    pub total_mv: Option<AmountYuan>,
    pub circ_mv: Option<AmountYuan>,
    pub volume: Option<Shares>,
    pub amount: Option<AmountYuan>,
    pub recent_share_changes: Vec<ValidatedEtfShareChange>,
}

/// Output of [`validate_etf_metrics`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedEtfMetricsResult {
    pub metrics: ValidatedEtfMetrics,
    pub report: DataQualityReport,
}

/// Validated two-market margin balance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedMarginBalance {
    pub trade_date: Option<String>,
    pub sse_margin_balance: Option<AmountYuan>,
    pub szse_margin_balance: Option<AmountYuan>,
    pub total_margin_balance: Option<AmountYuan>,
    pub margin_securities_balance: Option<AmountYuan>,
    pub total_margin_trading_balance: Option<AmountYuan>,
}

/// Validated broad-based index valuation & percentile report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedIndexValuation {
    pub code: String,
    pub name: Option<String>,
    pub trade_date: Option<String>,
    pub pe_ttm: Option<Decimal>,
    pub pe_static: Option<Decimal>,
    pub pe_percentile: Option<Pct>,
    pub pb: Option<Decimal>,
    pub pb_percentile: Option<Pct>,
    pub sample_count: Option<u64>,
    pub margin_balance: Option<ValidatedMarginBalance>,
}

/// Output of [`validate_index_valuation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedIndexValuationResult {
    pub valuation: ValidatedIndexValuation,
    pub report: DataQualityReport,
}

// ======================================================================
// 2. Shared Envelope & Bounds Helpers
// ======================================================================

fn verify_envelope<'a, T>(
    resp: &'a RawApiResponse<T>,
    context: &str,
) -> Result<&'a T, ValidatorError> {
    if !resp.ok {
        return Err(ValidatorError::UpstreamEnvelopeNotOk {
            source_name: resp.source.clone(),
            message: format!("upstream {context} envelope reported ok=false"),
        });
    }
    if resp.volume_unit.trim() != EXPECTED_VOLUME_UNIT {
        return Err(ValidatorError::UnitMismatch {
            expected: EXPECTED_VOLUME_UNIT.to_owned(),
            actual: resp.volume_unit.clone(),
        });
    }
    resp.data
        .as_ref()
        .ok_or_else(|| ValidatorError::MissingPayload {
            context: format!("{context} response data is null"),
        })
}

fn check_inclusive_bounds(
    field: &str,
    value: Option<Decimal>,
    min: Decimal,
    max: Decimal,
    issues: &mut Vec<ValidationIssue>,
    missing_fields: &mut BTreeSet<String>,
) -> Option<Decimal> {
    match value {
        Some(v) if v < min || v > max => {
            issues.push(ValidationIssue::OutOfBoundsField {
                field: field.to_owned(),
                value: v,
                min,
                max,
            });
            missing_fields.insert(field.to_owned());
            None
        }
        other => other,
    }
}

fn require_positive_price(price: Option<Decimal>) -> Result<Decimal, ValidatorError> {
    match price {
        None => Err(ValidatorError::ValidationRejected {
            issues: vec![ValidationIssue::MissingCriticalField {
                date: None,
                field: "price".to_owned(),
            }],
        }),
        Some(p) if p <= Decimal::ZERO => Err(ValidatorError::ValidationRejected {
            issues: vec![ValidationIssue::NonPositivePrice {
                date: None,
                field: "price".to_owned(),
                value: p,
            }],
        }),
        Some(p) => Ok(p),
    }
}

// ======================================================================
// 3. Validators
// ======================================================================

/// Validate a realtime quote snapshot:
/// - Verifies `ok == true`, `volume_unit == "shares"`, and `price > 0`.
/// - Resets out-of-bounds `turnover_rate` (outside `[0, 100]`) to `None` with
///   [`ValidationIssue::OutOfBoundsField`].
/// - Preserves missing optional fields as `None`, records them in
///   `DataQualityReport.missing_fields`, and degrades completeness to
///   [`CompletenessLevel::Degraded`].
pub fn validate_realtime_quote(
    resp: &RawApiResponse<RawRealtimeQuote>,
) -> Result<ValidatedRealtimeQuoteResult, ValidatorError> {
    let raw = verify_envelope(resp, "realtime quote")?;
    let price = require_positive_price(raw.price)?;
    let volume = raw
        .volume
        .map(|v| Shares::from_checked_unit(v, &resp.volume_unit))
        .transpose()?;

    let mut issues: Vec<ValidationIssue> = Vec::new();
    let mut missing_fields_set: BTreeSet<String> = resp.missing_fields.iter().cloned().collect();

    let turnover_rate = check_inclusive_bounds(
        "turnover_rate",
        raw.turnover_rate,
        Decimal::ZERO,
        Decimal::from(MAX_PERCENT_BOUND),
        &mut issues,
        &mut missing_fields_set,
    );

    if raw.is_stale == Some(true) {
        issues.push(ValidationIssue::StaleQuote {
            stale_seconds: raw.stale_seconds.unwrap_or(0),
        });
    }

    let amount = match raw.amount {
        Some(a) if a.is_sign_negative() => {
            issues.push(ValidationIssue::OutOfBoundsField {
                field: "amount".to_owned(),
                value: a,
                min: Decimal::ZERO,
                max: Decimal::MAX,
            });
            missing_fields_set.insert("amount".to_owned());
            None
        }
        Some(a) => Some(AmountYuan::new(a)),
        None => None,
    };

    // Track optional metrics without substituting zeros
    for (field, is_missing) in [
        ("volume_ratio", raw.volume_ratio.is_none()),
        ("turnover_rate", turnover_rate.is_none()),
        ("pe_ratio", raw.pe_ratio.is_none()),
        ("pb_ratio", raw.pb_ratio.is_none()),
        ("volume", volume.is_none()),
        ("amount", amount.is_none()),
    ] {
        if is_missing {
            missing_fields_set.insert(field.to_owned());
        }
    }

    let missing_fields: Vec<String> = missing_fields_set.into_iter().collect();
    let has_warnings = issues
        .iter()
        .any(|i| i.severity() >= IssueSeverity::Warning);
    let completeness = if missing_fields.is_empty() && !has_warnings {
        CompletenessLevel::Complete
    } else {
        CompletenessLevel::Degraded
    };

    let quote = ValidatedRealtimeQuote {
        code: raw.code.clone(),
        name: raw.name.clone(),
        market: raw.market.clone(),
        currency: raw.currency.clone(),
        price,
        change_pct: raw.change_pct.map(Pct::new),
        change_amount: raw.change_amount,
        open_price: raw.open_price,
        high: raw.high,
        low: raw.low,
        pre_close: raw.pre_close,
        volume,
        amount,
        volume_ratio: raw.volume_ratio,
        turnover_rate: turnover_rate.map(Pct::new),
        amplitude: raw.amplitude.map(Pct::new),
        pe_ratio: raw.pe_ratio,
        pb_ratio: raw.pb_ratio,
        total_mv: raw.total_mv.map(AmountYuan::new),
        circ_mv: raw.circ_mv.map(AmountYuan::new),
        provider_timestamp: raw.provider_timestamp.clone(),
        quote_date: raw.quote_date.clone(),
        is_stale: raw.is_stale,
        stale_seconds: raw.stale_seconds,
    };

    let report = DataQualityReport {
        code: raw.code.clone(),
        source: resp.source.clone(),
        upstream_commit: resp.upstream_commit.clone(),
        fetched_at: resp.fetched_at,
        completeness,
        sufficiency: BarSufficiency::Insufficient,
        total_bars: 0,
        active_bars: 0,
        suspended_bars: 0,
        missing_fields,
        corporate_action_flags: Vec::new(),
        issues,
    };

    Ok(ValidatedRealtimeQuoteResult { quote, report })
}

/// Validate onshore ETF metrics (IOPV, premium/discount rate, share changes):
/// - Verifies `ok == true`, `volume_unit == "shares"`, and `price > 0`.
/// - Resets `premium_discount_rate` when `|value| > 30%` and non-positive `iopv`
///   to `None` with [`ValidationIssue::OutOfBoundsField`].
/// - Records missing optional metrics into `DataQualityReport.missing_fields`
///   and marks [`CompletenessLevel::Degraded`].
pub fn validate_etf_metrics(
    resp: &RawApiResponse<RawEtfMetricsData>,
) -> Result<ValidatedEtfMetricsResult, ValidatorError> {
    let raw = verify_envelope(resp, "etf metrics")?;
    let price = require_positive_price(raw.price)?;
    let volume = raw
        .volume
        .map(|v| Shares::from_checked_unit(v, &resp.volume_unit))
        .transpose()?;

    let mut issues: Vec<ValidationIssue> = Vec::new();
    let mut missing_fields_set: BTreeSet<String> = resp.missing_fields.iter().cloned().collect();

    let iopv = match raw.iopv {
        Some(v) if v <= Decimal::ZERO => {
            issues.push(ValidationIssue::OutOfBoundsField {
                field: "iopv".to_owned(),
                value: v,
                min: Decimal::new(1, 6),
                max: Decimal::MAX,
            });
            missing_fields_set.insert("iopv".to_owned());
            None
        }
        other => other,
    };

    let pdr_limit = Decimal::from(MAX_ETF_PREMIUM_DISCOUNT_ABS);
    let premium_discount_rate = check_inclusive_bounds(
        "premium_discount_rate",
        raw.premium_discount_rate,
        -pdr_limit,
        pdr_limit,
        &mut issues,
        &mut missing_fields_set,
    );

    let amount = match raw.amount {
        Some(a) if a.is_sign_negative() => {
            issues.push(ValidationIssue::OutOfBoundsField {
                field: "amount".to_owned(),
                value: a,
                min: Decimal::ZERO,
                max: Decimal::MAX,
            });
            missing_fields_set.insert("amount".to_owned());
            None
        }
        Some(a) => Some(AmountYuan::new(a)),
        None => None,
    };

    for (field, is_missing) in [
        ("iopv", iopv.is_none()),
        ("premium_discount_rate", premium_discount_rate.is_none()),
        ("latest_shares", raw.latest_shares.is_none()),
        ("volume", volume.is_none()),
        ("amount", amount.is_none()),
    ] {
        if is_missing {
            missing_fields_set.insert(field.to_owned());
        }
    }

    let recent_share_changes = raw
        .recent_share_changes
        .iter()
        .map(|item| ValidatedEtfShareChange {
            date: item.date.clone(),
            shares: item.shares,
            share_change: item.share_change,
            share_change_pct: item.share_change_pct.map(Pct::new),
        })
        .collect();

    let missing_fields: Vec<String> = missing_fields_set.into_iter().collect();
    let has_warnings = issues
        .iter()
        .any(|i| i.severity() >= IssueSeverity::Warning);
    let completeness = if missing_fields.is_empty() && !has_warnings {
        CompletenessLevel::Complete
    } else {
        CompletenessLevel::Degraded
    };

    let metrics = ValidatedEtfMetrics {
        code: raw.code.clone(),
        name: raw.name.clone(),
        price,
        iopv,
        premium_discount_rate: premium_discount_rate.map(Pct::new),
        latest_shares: raw.latest_shares,
        total_mv: raw.total_mv.map(AmountYuan::new),
        circ_mv: raw.circ_mv.map(AmountYuan::new),
        volume,
        amount,
        recent_share_changes,
    };

    let report = DataQualityReport {
        code: raw.code.clone(),
        source: resp.source.clone(),
        upstream_commit: resp.upstream_commit.clone(),
        fetched_at: resp.fetched_at,
        completeness,
        sufficiency: BarSufficiency::Insufficient,
        total_bars: 0,
        active_bars: 0,
        suspended_bars: 0,
        missing_fields,
        corporate_action_flags: Vec::new(),
        issues,
    };

    Ok(ValidatedEtfMetricsResult { metrics, report })
}

/// Validate broad-based index valuation (PE/PB, percentiles, margin balance):
/// - Resets out-of-bounds `pe_percentile` / `pb_percentile` (outside `[0, 100]`)
///   and non-positive `pb` to `None` with [`ValidationIssue::OutOfBoundsField`].
/// - Preserves missing optional metrics (`pe_ttm`, `pb`, `pe_percentile`,
///   `pb_percentile`, `margin_balance`) as `None`, logs them in
///   `DataQualityReport.missing_fields`, and marks [`CompletenessLevel::Degraded`].
pub fn validate_index_valuation(
    resp: &RawApiResponse<RawIndexValuationData>,
) -> Result<ValidatedIndexValuationResult, ValidatorError> {
    let raw = verify_envelope(resp, "index valuation")?;

    let mut issues: Vec<ValidationIssue> = Vec::new();
    let mut missing_fields_set: BTreeSet<String> = resp.missing_fields.iter().cloned().collect();

    let max_pct = Decimal::from(MAX_PERCENT_BOUND);
    let pe_percentile = check_inclusive_bounds(
        "pe_percentile",
        raw.pe_percentile,
        Decimal::ZERO,
        max_pct,
        &mut issues,
        &mut missing_fields_set,
    );
    let pb_percentile = check_inclusive_bounds(
        "pb_percentile",
        raw.pb_percentile,
        Decimal::ZERO,
        max_pct,
        &mut issues,
        &mut missing_fields_set,
    );

    let pb = match raw.pb {
        Some(v) if v <= Decimal::ZERO => {
            issues.push(ValidationIssue::OutOfBoundsField {
                field: "pb".to_owned(),
                value: v,
                min: Decimal::new(1, 6),
                max: Decimal::MAX,
            });
            missing_fields_set.insert("pb".to_owned());
            None
        }
        other => other,
    };

    let margin_balance = raw
        .margin_balance
        .as_ref()
        .map(|mb| ValidatedMarginBalance {
            trade_date: mb.trade_date.clone(),
            sse_margin_balance: mb.sse_margin_balance.map(AmountYuan::new),
            szse_margin_balance: mb.szse_margin_balance.map(AmountYuan::new),
            total_margin_balance: mb.total_margin_balance.map(AmountYuan::new),
            margin_securities_balance: mb.margin_securities_balance.map(AmountYuan::new),
            total_margin_trading_balance: mb.total_margin_trading_balance.map(AmountYuan::new),
        });

    for (field, is_missing) in [
        ("pe_ttm", raw.pe_ttm.is_none()),
        ("pb", pb.is_none()),
        ("pe_percentile", pe_percentile.is_none()),
        ("pb_percentile", pb_percentile.is_none()),
        ("margin_balance", margin_balance.is_none()),
    ] {
        if is_missing {
            missing_fields_set.insert(field.to_owned());
        }
    }

    let missing_fields: Vec<String> = missing_fields_set.into_iter().collect();
    let has_warnings = issues
        .iter()
        .any(|i| i.severity() >= IssueSeverity::Warning);
    let completeness = if missing_fields.is_empty() && !has_warnings {
        CompletenessLevel::Complete
    } else {
        CompletenessLevel::Degraded
    };

    let valuation = ValidatedIndexValuation {
        code: raw.code.clone(),
        name: raw.name.clone(),
        trade_date: raw.trade_date.clone(),
        pe_ttm: raw.pe_ttm,
        pe_static: raw.pe_static,
        pe_percentile: pe_percentile.map(Pct::new),
        pb,
        pb_percentile: pb_percentile.map(Pct::new),
        sample_count: raw.sample_count,
        margin_balance,
    };

    let report = DataQualityReport {
        code: raw.code.clone(),
        source: resp.source.clone(),
        upstream_commit: resp.upstream_commit.clone(),
        fetched_at: resp.fetched_at,
        completeness,
        sufficiency: BarSufficiency::Insufficient,
        total_bars: 0,
        active_bars: 0,
        suspended_bars: 0,
        missing_fields,
        corporate_action_flags: Vec::new(),
        issues,
    };

    Ok(ValidatedIndexValuationResult { valuation, report })
}
