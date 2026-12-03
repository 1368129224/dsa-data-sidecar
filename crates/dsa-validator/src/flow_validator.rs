//! Strict capital-flow rolling window completeness gate (`validate_capital_flow`).
//!
//! Enforces zero partial-window summing: 5-day and 10-day main-force net inflow
//! totals are ONLY marked [`WindowMetric::Valid`] when every single required
//! active trading date exists with a non-null `main_net_inflow` AND the latest
//! flow observation does not lag behind the latest active K-line date.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::domain::{BarSufficiency, CompletenessLevel, DataQualityReport, WindowMetric};
use crate::error::{ValidationIssue, ValidatorError};
use crate::raw::{RawApiResponse, RawCapitalFlowData, RawDailyCapitalFlow};
use crate::units::{AmountYuan, Pct, EXPECTED_VOLUME_UNIT};

/// Short capital-flow completeness window (5 active trading days).
pub const CAPITAL_FLOW_SHORT_WINDOW_DAYS: usize = 5;

/// Medium capital-flow completeness window (10 active trading days).
pub const CAPITAL_FLOW_MEDIUM_WINDOW_DAYS: usize = 10;

/// Single validated daily capital-flow entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedDailyCapitalFlow {
    pub date: NaiveDate,
    pub main_net_inflow: Option<AmountYuan>,
}

/// Exact rolling-window summary emitted ONLY when all `window_days` days are complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapitalFlowWindowSummary {
    pub window_days: usize,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    /// Exact sum of `main_net_inflow` over all `window_days` days (Yuan).
    pub total_main_net_inflow: AmountYuan,
    /// Number of days in the window with strictly positive `main_net_inflow > 0`.
    pub positive_inflow_days: usize,
    /// Percentage of days with positive net inflow (`positive_inflow_days / window_days * 100`).
    pub inflow_days_ratio: Pct,
}

/// Validated capital-flow output with strict 5-day and 10-day window gates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedCapitalFlow {
    pub code: String,
    pub status: Option<String>,
    pub latest_flow_date: Option<NaiveDate>,
    pub latest_main_net_inflow: Option<AmountYuan>,
    pub window_5d: WindowMetric<CapitalFlowWindowSummary>,
    pub window_10d: WindowMetric<CapitalFlowWindowSummary>,
    pub daily_flows: Vec<ValidatedDailyCapitalFlow>,
    pub report: DataQualityReport,
}

fn parse_flow_date(raw: &str) -> Result<NaiveDate, ValidatorError> {
    let trimmed = raw.trim();
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Ok(d);
    }
    if trimmed.len() >= 10 {
        let prefix = &trimmed[..10];
        let sep = trimmed.as_bytes().get(10).copied();
        if matches!(sep, Some(b'T' | b' ')) {
            if let Ok(d) = NaiveDate::parse_from_str(prefix, "%Y-%m-%d") {
                return Ok(d);
            }
        }
    }
    if trimmed.len() == 8 {
        if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y%m%d") {
            return Ok(d);
        }
    }
    Err(ValidatorError::InvalidDate {
        raw: raw.to_owned(),
        reason: "expected YYYY-MM-DD, YYYYMMDD, or ISO-8601 date prefix".to_owned(),
    })
}

fn extract_raw_daily_flows(
    data: &RawCapitalFlowData,
) -> Result<Vec<RawDailyCapitalFlow>, ValidatorError> {
    if !data.daily_flows.is_empty() {
        return Ok(data.daily_flows.clone());
    }

    // Check common array keys inside upstream `stock_flow` dict
    for key in ["daily_flows", "daily", "records", "history"] {
        if let Some(val) = data.stock_flow.get(key) {
            if val.is_array() {
                let parsed: Vec<RawDailyCapitalFlow> = serde_json::from_value(val.clone())?;
                return Ok(parsed);
            }
        }
    }

    // Fallback: single-day scalar dict containing explicit `date` + `main_net_inflow`
    if let Some(date_val) = data.stock_flow.get("date").and_then(|v| v.as_str()) {
        let mut single_obj = serde_json::Map::new();
        single_obj.insert(
            "date".to_owned(),
            serde_json::Value::String(date_val.to_owned()),
        );
        if let Some(inflow_val) = data.stock_flow.get("main_net_inflow") {
            single_obj.insert("main_net_inflow".to_owned(), inflow_val.clone());
        }
        let parsed: RawDailyCapitalFlow =
            serde_json::from_value(serde_json::Value::Object(single_obj))?;
        return Ok(vec![parsed]);
    }

    Ok(Vec::new())
}

fn evaluate_flow_window(
    window_days: usize,
    sorted_active_dates: &[NaiveDate],
    flow_by_date: &BTreeMap<NaiveDate, Option<Decimal>>,
    latest_valid_flow_date: Option<NaiveDate>,
) -> WindowMetric<CapitalFlowWindowSummary> {
    if sorted_active_dates.len() < window_days {
        return WindowMetric::Incomplete {
            expected_days: window_days,
            actual_days: sorted_active_dates.len(),
            reason: format!(
                "only {} active bar date(s) available for {}-day capital-flow window",
                sorted_active_dates.len(),
                window_days
            ),
        };
    }

    let target_dates = &sorted_active_dates[sorted_active_dates.len() - window_days..];
    let Some(&latest_bar_date) = target_dates.last() else {
        return WindowMetric::Unavailable {
            reason: "no active bar dates provided".to_owned(),
        };
    };
    let start_date = target_dates[0];

    let mut present_values: Vec<Decimal> = Vec::with_capacity(window_days);
    let mut missing_dates: Vec<NaiveDate> = Vec::new();
    for &d in target_dates {
        match flow_by_date.get(&d).copied().flatten() {
            Some(v) => present_values.push(v),
            None => missing_dates.push(d),
        }
    }
    let actual_days = present_values.len();

    // Gate A: Latest capital-flow date must not lag behind the latest active K-line date
    match latest_valid_flow_date {
        None => {
            return WindowMetric::Incomplete {
                expected_days: window_days,
                actual_days: 0,
                reason: format!(
                    "no valid capital-flow observations available up to latest active bar date {latest_bar_date}"
                ),
            };
        }
        Some(latest_flow) if latest_flow < latest_bar_date => {
            return WindowMetric::Incomplete {
                expected_days: window_days,
                actual_days,
                reason: format!(
                    "latest capital-flow date ({latest_flow}) lags behind latest active bar date ({latest_bar_date})"
                ),
            };
        }
        Some(_) => {}
    }

    // Gate B: All N required active trading days must exist with non-null main_net_inflow
    if actual_days < window_days {
        let missing_list = missing_dates
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return WindowMetric::Incomplete {
            expected_days: window_days,
            actual_days,
            reason: format!(
                "missing or null main_net_inflow on {} of {} required day(s): [{}]",
                missing_dates.len(),
                window_days,
                missing_list
            ),
        };
    }

    // Exact Decimal summation (zero floats, zero partial-window faking)
    let mut total = Decimal::ZERO;
    let mut positive_days: usize = 0;
    for val in present_values {
        match total.checked_add(val) {
            Some(sum) => total = sum,
            None => {
                return WindowMetric::Unavailable {
                    reason: format!("decimal overflow summing {window_days}-day main_net_inflow"),
                };
            }
        }
        if val > Decimal::ZERO {
            positive_days += 1;
        }
    }

    let ratio_pct =
        (Decimal::from(positive_days) / Decimal::from(window_days)) * Decimal::from(100);

    WindowMetric::Valid(CapitalFlowWindowSummary {
        window_days,
        start_date,
        end_date: latest_bar_date,
        total_main_net_inflow: AmountYuan::new(total),
        positive_inflow_days: positive_days,
        inflow_days_ratio: Pct::new(ratio_pct),
    })
}

/// Validate capital-flow response against the verified `Active` bar dates.
///
/// Computes strict 5-day and 10-day rolling windows: missing even 1 day,
/// having any `null` `main_net_inflow`, or lagging behind the latest active
/// bar date transitions that window into [`WindowMetric::Incomplete`].
pub fn validate_capital_flow(
    resp: &RawApiResponse<RawCapitalFlowData>,
    active_bar_dates: &[NaiveDate],
) -> Result<ValidatedCapitalFlow, ValidatorError> {
    if !resp.ok {
        return Err(ValidatorError::UpstreamEnvelopeNotOk {
            source_name: resp.source.clone(),
            message: "upstream capital-flow envelope reported ok=false".to_owned(),
        });
    }
    if resp.volume_unit.trim() != EXPECTED_VOLUME_UNIT {
        return Err(ValidatorError::UnitMismatch {
            expected: EXPECTED_VOLUME_UNIT.to_owned(),
            actual: resp.volume_unit.clone(),
        });
    }
    let Some(data) = resp.data.as_ref() else {
        return Err(ValidatorError::MissingPayload {
            context: "capital-flow response data is null".to_owned(),
        });
    };

    let mut issues: Vec<ValidationIssue> = Vec::new();
    let mut missing_fields_set: BTreeSet<String> = resp.missing_fields.iter().cloned().collect();

    // Sort and deduplicate active bar dates ascending
    let sorted_active_dates: Vec<NaiveDate> = active_bar_dates
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    // Parse & deduplicate daily capital flows ascending (keeping latest on duplicate date)
    let raw_flows = extract_raw_daily_flows(data)?;
    let mut flow_by_date: BTreeMap<NaiveDate, Option<Decimal>> = BTreeMap::new();
    for item in &raw_flows {
        let date = parse_flow_date(&item.date)?;
        if flow_by_date.insert(date, item.main_net_inflow).is_some() {
            issues.push(ValidationIssue::DuplicateDate { date });
        }
        if item.main_net_inflow.is_none() {
            missing_fields_set.insert("main_net_inflow".to_owned());
            issues.push(ValidationIssue::MissingCriticalField {
                date: Some(date),
                field: "main_net_inflow".to_owned(),
            });
        }
    }

    let latest_valid_pair = flow_by_date
        .iter()
        .rev()
        .find_map(|(&date, &val)| val.map(|v| (date, v)));
    let latest_flow_date = latest_valid_pair.map(|(d, _)| d);
    let latest_main_net_inflow = latest_valid_pair.map(|(_, v)| AmountYuan::new(v));

    let window_5d = evaluate_flow_window(
        CAPITAL_FLOW_SHORT_WINDOW_DAYS,
        &sorted_active_dates,
        &flow_by_date,
        latest_flow_date,
    );
    let window_10d = evaluate_flow_window(
        CAPITAL_FLOW_MEDIUM_WINDOW_DAYS,
        &sorted_active_dates,
        &flow_by_date,
        latest_flow_date,
    );

    if !window_5d.is_valid() {
        missing_fields_set.insert("capital_flow_5d".to_owned());
    }
    if !window_10d.is_valid() {
        missing_fields_set.insert("capital_flow_10d".to_owned());
    }

    let daily_flows: Vec<ValidatedDailyCapitalFlow> = flow_by_date
        .into_iter()
        .map(|(date, inflow)| ValidatedDailyCapitalFlow {
            date,
            main_net_inflow: inflow.map(AmountYuan::new),
        })
        .collect();

    let missing_fields: Vec<String> = missing_fields_set.into_iter().collect();
    let completeness = if window_5d.is_valid()
        && window_10d.is_valid()
        && missing_fields.is_empty()
        && issues.is_empty()
    {
        CompletenessLevel::Complete
    } else {
        CompletenessLevel::Degraded
    };

    let report = DataQualityReport {
        code: data.code.clone(),
        source: resp.source.clone(),
        upstream_commit: resp.upstream_commit.clone(),
        fetched_at: resp.fetched_at,
        completeness,
        sufficiency: BarSufficiency::from_active_bar_count(sorted_active_dates.len()),
        total_bars: sorted_active_dates.len(),
        active_bars: sorted_active_dates.len(),
        suspended_bars: 0,
        missing_fields,
        corporate_action_flags: Vec::new(),
        issues,
    };

    Ok(ValidatedCapitalFlow {
        code: data.code.clone(),
        status: data.status.clone(),
        latest_flow_date,
        latest_main_net_inflow,
        window_5d,
        window_10d,
        daily_flows,
        report,
    })
}
