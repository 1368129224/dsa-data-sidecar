//! Fixture-backed end-to-end contract validation tests for `dsa-validator`.
//!
//! Covers all four architectural boundary contracts:
//! - Sample A: Complete 60-day datasets for `563360` (中证A500ETF) and `600519` (贵州茅台)
//! - Sample B: Strict null preservation (`volume_ratio: null`) and incomplete 5-day flow refusal
//! - Sample C: Volume unit mismatch (`"lots"`) immediate `ValidatorError::UnitMismatch` rejection
//! - Sample D: Suspended bar (`volume == 0`), qfq `0.0002` rounding clamp, and 5% ex-dividend jump detection

use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use chrono::NaiveDate;
use dsa_validator::{
    validate_capital_flow, validate_daily_bars, validate_realtime_quote, AmountYuan, BarStatus,
    BarSufficiency, CompletenessLevel, CorporateActionFlag, Pct, RawApiResponse,
    RawCapitalFlowData, RawDailyBarsData, RawEtfMetricsData, RawRealtimeQuote,
    RawSecurityBundleInput, SecurityValidationBundle, Shares, ValidationIssue, ValidatorError,
    WindowMetric,
};
use pretty_assertions::assert_eq;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

fn load_fixture<T: DeserializeOwned>(filename: &str) -> T {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(filename);
    let content = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()));
    serde_json::from_str(&content)
        .unwrap_or_else(|e| panic!("failed to deserialize fixture {filename}: {e}"))
}

// ======================================================================
// Sample Test A: Full Healthy Datasets (563360 & 600519)
// ======================================================================

#[test]
fn sample_a_full_healthy_600519_and_563360_are_complete_full_ready_and_exact() {
    // 1. 600519 (Stock): 60 active bars + realtime quote + 10-day exact capital flow
    let raw_bars_600519: RawApiResponse<RawDailyBarsData> =
        load_fixture("sample_a_600519_bars_60d.json");
    let raw_quote_600519: RawApiResponse<RawRealtimeQuote> =
        load_fixture("sample_a_600519_quote.json");
    let raw_flow_600519: RawApiResponse<RawCapitalFlowData> =
        load_fixture("sample_a_600519_capital_flow_10d.json");

    let bundle_600519 = SecurityValidationBundle::validate(RawSecurityBundleInput {
        daily_bars: &raw_bars_600519,
        realtime_quote: Some(&raw_quote_600519),
        capital_flow: Some(&raw_flow_600519),
        etf_metrics: None,
        index_valuation: None,
    })
    .expect("600519 bundle must pass validation");

    assert_eq!(bundle_600519.code, "600519");
    assert_eq!(
        bundle_600519.report.completeness,
        CompletenessLevel::Complete
    );
    assert_eq!(bundle_600519.report.sufficiency, BarSufficiency::FullReady);
    assert_eq!(bundle_600519.report.active_bars, 60);
    assert_eq!(bundle_600519.report.suspended_bars, 0);
    assert!(bundle_600519.report.missing_fields.is_empty());
    assert!(bundle_600519.report.issues.is_empty());
    assert!(bundle_600519.report.corporate_action_flags.is_empty());

    // Exact Decimal capital-flow totals without floating-point precision drift
    let cf = bundle_600519
        .capital_flow
        .as_ref()
        .expect("capital flow present");
    match &cf.window_5d {
        WindowMetric::Valid(w5) => {
            assert_eq!(w5.window_days, 5);
            assert_eq!(w5.total_main_net_inflow, AmountYuan::new(dec("500000.30")));
            assert_eq!(w5.positive_inflow_days, 3);
            assert_eq!(w5.inflow_days_ratio, Pct::new(dec("60")));
        }
        other => panic!("expected WindowMetric::Valid for 5d flow, got {other:?}"),
    }
    match &cf.window_10d {
        WindowMetric::Valid(w10) => {
            assert_eq!(w10.window_days, 10);
            assert_eq!(
                w10.total_main_net_inflow,
                AmountYuan::new(dec("5300000.50"))
            );
            assert_eq!(w10.positive_inflow_days, 7);
            assert_eq!(w10.inflow_days_ratio, Pct::new(dec("70")));
        }
        other => panic!("expected WindowMetric::Valid for 10d flow, got {other:?}"),
    }

    // 2. 563360 (中证A500ETF): 60 active bars + realtime quote + ETF IOPV/share metrics
    let raw_bars_563360: RawApiResponse<RawDailyBarsData> =
        load_fixture("sample_a_563360_bars_60d.json");
    let raw_quote_563360: RawApiResponse<RawRealtimeQuote> =
        load_fixture("sample_a_563360_quote.json");
    let raw_etf_563360: RawApiResponse<RawEtfMetricsData> =
        load_fixture("sample_a_563360_etf_metrics.json");

    let bundle_563360 = SecurityValidationBundle::validate(RawSecurityBundleInput {
        daily_bars: &raw_bars_563360,
        realtime_quote: Some(&raw_quote_563360),
        capital_flow: None,
        etf_metrics: Some(&raw_etf_563360),
        index_valuation: None,
    })
    .expect("563360 ETF bundle must pass validation");

    assert_eq!(bundle_563360.code, "563360");
    assert_eq!(
        bundle_563360.report.completeness,
        CompletenessLevel::Complete
    );
    assert_eq!(bundle_563360.report.sufficiency, BarSufficiency::FullReady);
    assert_eq!(bundle_563360.report.active_bars, 60);
    assert!(bundle_563360.report.missing_fields.is_empty());
    assert!(bundle_563360.report.issues.is_empty());

    let etf = bundle_563360
        .etf_metrics
        .as_ref()
        .expect("etf metrics present");
    assert_eq!(etf.volume, Some(Shares::new(79_500_000)));
    assert_eq!(etf.premium_discount_rate, Some(Pct::new(dec("0.0943"))));
    assert_eq!(etf.recent_share_changes.len(), 2);
}

// ======================================================================
// Sample Test B: Strict Null Preservation & Incomplete Window Refusal
// ======================================================================

#[test]
fn sample_b_preserves_null_volume_ratio_and_blocks_partial_5d_capital_flow() {
    let raw_bars: RawApiResponse<RawDailyBarsData> = load_fixture("sample_a_600519_bars_60d.json");
    let bars_res = validate_daily_bars(&raw_bars).expect("valid reference bars");
    let active_dates: Vec<NaiveDate> = bars_res
        .bars
        .iter()
        .filter(|b| b.is_active())
        .map(|b| b.date)
        .collect();

    // 1. Realtime quote with `"volume_ratio": null` -> None (never 0) + missing_fields + Degraded
    let raw_null_quote: RawApiResponse<RawRealtimeQuote> = load_fixture("sample_b_null_quote.json");
    let quote_res = validate_realtime_quote(&raw_null_quote).expect("valid degraded quote");
    assert_eq!(quote_res.quote.volume_ratio, None);
    assert_eq!(quote_res.report.completeness, CompletenessLevel::Degraded);
    assert!(quote_res
        .report
        .missing_fields
        .contains(&"volume_ratio".to_owned()));

    // 2. 5-day capital flow with day 3 `main_net_inflow: null` -> strictly WindowMetric::Incomplete
    let raw_flow_null_day3: RawApiResponse<RawCapitalFlowData> =
        load_fixture("sample_b_flow_null_day3.json");
    let cf_null_res =
        validate_capital_flow(&raw_flow_null_day3, &active_dates).expect("valid degraded flow");
    assert!(matches!(
        cf_null_res.window_5d,
        WindowMetric::Incomplete {
            expected_days: 5,
            actual_days: 4,
            ..
        }
    ));
    assert!(!cf_null_res.window_5d.is_valid());
    assert_eq!(cf_null_res.report.completeness, CompletenessLevel::Degraded);

    // 3. Capital flow returning only 4 of 5 days -> strictly WindowMetric::Incomplete (never summed as 5d)
    let raw_flow_4d: RawApiResponse<RawCapitalFlowData> =
        load_fixture("sample_b_flow_only_4_days.json");
    let cf_4d_res =
        validate_capital_flow(&raw_flow_4d, &active_dates).expect("valid degraded 4d flow");
    assert!(matches!(
        cf_4d_res.window_5d,
        WindowMetric::Incomplete {
            expected_days: 5,
            actual_days: 4,
            ..
        }
    ));
    assert!(!cf_4d_res.window_5d.is_valid());

    // 4. Combined through SecurityValidationBundle -> Degraded with both missing fields reported
    let bundle = SecurityValidationBundle::validate(RawSecurityBundleInput {
        daily_bars: &raw_bars,
        realtime_quote: Some(&raw_null_quote),
        capital_flow: Some(&raw_flow_null_day3),
        etf_metrics: None,
        index_valuation: None,
    })
    .expect("bundle validation ok");
    assert_eq!(bundle.report.completeness, CompletenessLevel::Degraded);
    assert!(bundle
        .report
        .missing_fields
        .contains(&"volume_ratio".to_owned()));
    assert!(bundle
        .report
        .missing_fields
        .contains(&"capital_flow_5d".to_owned()));
    assert_eq!(
        bundle.realtime_quote.as_ref().and_then(|q| q.volume_ratio),
        None
    );
}

// ======================================================================
// Sample Test C: Volume Unit Mismatch Immediate Rejection
// ======================================================================

#[test]
fn sample_c_rejects_lots_volume_unit_immediately_with_unit_mismatch() {
    let raw_lots_bars: RawApiResponse<RawDailyBarsData> =
        load_fixture("sample_c_unit_lots_bars.json");
    let bars_err = validate_daily_bars(&raw_lots_bars)
        .expect_err("volume_unit='lots' on daily bars must immediately fail");
    assert!(matches!(
        bars_err,
        ValidatorError::UnitMismatch {
            ref expected,
            ref actual,
        } if expected == "shares" && actual == "lots"
    ));

    let raw_lots_quote: RawApiResponse<RawRealtimeQuote> =
        load_fixture("sample_c_unit_lots_quote.json");
    let quote_err = validate_realtime_quote(&raw_lots_quote)
        .expect_err("volume_unit='lots' on realtime quote must immediately fail");
    assert!(matches!(
        quote_err,
        ValidatorError::UnitMismatch {
            ref expected,
            ref actual,
        } if expected == "shares" && actual == "lots"
    ));
}

// ======================================================================
// Sample Test D: Suspension + qfq 0.0002 Micro-Jitter Clamp + 5% Ex-Dividend Gap
// ======================================================================

#[test]
fn sample_d_handles_suspension_qfq_clamp_and_ex_dividend_detection() {
    let raw_bars: RawApiResponse<RawDailyBarsData> =
        load_fixture("sample_d_suspended_qfq_exdiv_bars.json");

    let res = validate_daily_bars(&raw_bars).expect("sample D should validate with warnings");
    assert_eq!(res.bars.len(), 5);
    assert_eq!(res.report.active_bars, 4);
    assert_eq!(res.report.suspended_bars, 1);
    assert_eq!(res.report.sufficiency, BarSufficiency::Insufficient);
    assert_eq!(res.report.completeness, CompletenessLevel::Degraded);

    // Day 2 (2026-11-30): Suspended with volume=0 and null prices preserved as None
    let suspended_bar = &res.bars[1];
    assert_eq!(
        suspended_bar.date,
        NaiveDate::from_ymd_opt(2026, 11, 30).unwrap()
    );
    assert_eq!(suspended_bar.status, BarStatus::Suspended);
    assert_eq!(suspended_bar.volume, Shares::ZERO);
    assert_eq!(suspended_bar.open, None);
    assert_eq!(suspended_bar.close, None);

    // Day 3 (2026-12-01): qfq micro-jitter (raw high=20.0000 was 0.0002 below close=20.0002)
    // safely clamped to high=20.0002
    let clamped_bar = &res.bars[2];
    assert_eq!(
        clamped_bar.date,
        NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
    );
    assert_eq!(clamped_bar.status, BarStatus::Active);
    assert_eq!(clamped_bar.high, Some(dec("20.0002")));
    assert_eq!(clamped_bar.close, Some(dec("20.0002")));
    assert!(res.report.issues.iter().any(|issue| matches!(
        issue,
        ValidationIssue::OhlcEnvelopeClamped {
            date,
            clamped_high,
            ..
        } if *date == NaiveDate::from_ymd_opt(2026, 12, 1).unwrap() && *clamped_high == dec("20.0002")
    )));

    // Day 4 (2026-12-02): Unadjusted 5% dividend drop (20.0002 -> 19.0002) vs pct_chg=0.2%
    // triggers CorporateActionFlag::SuspectedExDividend { date: 2026-12-02 }
    let ex_div_date = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
    let ex_div_bar = &res.bars[3];
    assert_eq!(ex_div_bar.date, ex_div_date);
    assert_eq!(
        ex_div_bar.corporate_action,
        CorporateActionFlag::SuspectedExDividend { date: ex_div_date }
    );
    assert_eq!(
        res.report.corporate_action_flags,
        vec![CorporateActionFlag::SuspectedExDividend { date: ex_div_date }]
    );

    // Day 5 (2026-12-03): Normal active bar without false-positive ex-dividend flag
    assert_eq!(res.bars[4].corporate_action, CorporateActionFlag::None);
}
