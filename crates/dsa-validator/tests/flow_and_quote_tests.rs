use std::collections::BTreeMap;
use std::str::FromStr;

use chrono::{Duration, NaiveDate, Utc};
use dsa_validator::{
    validate_capital_flow, validate_etf_metrics, validate_index_valuation, validate_realtime_quote,
    AmountYuan, BarSufficiency, CompletenessLevel, Pct, RawApiResponse, RawCapitalFlowData,
    RawDailyBar, RawDailyBarsData, RawDailyCapitalFlow, RawEtfMetricsData, RawIndexValuationData,
    RawMarginBalanceData, RawRealtimeQuote, RawSecurityBundleInput, SecurityValidationBundle,
    Shares, ValidationIssue, ValidatorError, WindowMetric,
};
use pretty_assertions::assert_eq;
use rust_decimal::Decimal;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

fn envelope<T>(data: T) -> RawApiResponse<T> {
    RawApiResponse {
        ok: true,
        source: Some("akshare".to_owned()),
        volume_unit: "shares".to_owned(),
        fetched_at: Utc::now(),
        upstream_commit: Some("603c6efd8cca3cac45d2a52d2522779000ec1b10".to_owned()),
        missing_fields: vec![],
        data: Some(data),
    }
}

fn sequential_dates(count: usize) -> Vec<NaiveDate> {
    let start = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
    (0..count)
        .map(|i| start + Duration::days(i as i64))
        .collect()
}

// ======================================================================
// 1. Capital Flow Window Gate Tests
// ======================================================================

#[test]
fn capital_flow_computes_exact_5d_and_10d_when_all_days_present_and_fresh() {
    let dates = sequential_dates(10);
    // 10 days: 7 positive (+100 each), 3 negative (-50 each)
    // Last 5 days (indices 5..10): +100, -50, +100, +100, -50 -> sum = +200, positive = 3/5 = 60%
    // All 10 days: 7*(+100) + 3*(-50) = +550, positive = 7/10 = 70%
    let values = [
        "100", "100", "100", "100", "-50", "100", "-50", "100", "100", "-50",
    ];
    let daily_flows: Vec<RawDailyCapitalFlow> = dates
        .iter()
        .zip(values.iter())
        .map(|(d, v)| RawDailyCapitalFlow {
            date: d.format("%Y-%m-%d").to_string(),
            main_net_inflow: Some(dec(v)),
        })
        .collect();

    let raw_cf = envelope(RawCapitalFlowData {
        code: "600519".to_owned(),
        status: Some("ok".to_owned()),
        stock_flow: BTreeMap::new(),
        daily_flows,
        sector_rankings: BTreeMap::new(),
        source_chain: vec![],
        errors: vec![],
    });

    let res = validate_capital_flow(&raw_cf, &dates).expect("valid capital flow");
    assert_eq!(res.report.completeness, CompletenessLevel::Complete);
    assert_eq!(res.latest_flow_date, Some(dates[9]));
    assert_eq!(
        res.latest_main_net_inflow,
        Some(AmountYuan::new(dec("-50")))
    );

    match &res.window_5d {
        WindowMetric::Valid(w5) => {
            assert_eq!(w5.window_days, 5);
            assert_eq!(w5.total_main_net_inflow, AmountYuan::new(dec("200")));
            assert_eq!(w5.positive_inflow_days, 3);
            assert_eq!(w5.inflow_days_ratio, Pct::new(dec("60")));
        }
        other => panic!("expected Valid 5d window, got {other:?}"),
    }

    match &res.window_10d {
        WindowMetric::Valid(w10) => {
            assert_eq!(w10.window_days, 10);
            assert_eq!(w10.total_main_net_inflow, AmountYuan::new(dec("550")));
            assert_eq!(w10.positive_inflow_days, 7);
            assert_eq!(w10.inflow_days_ratio, Pct::new(dec("70")));
        }
        other => panic!("expected Valid 10d window, got {other:?}"),
    }
}

#[test]
fn capital_flow_refuses_partial_4_of_5_days_or_null_day_or_lagging_date() {
    let dates = sequential_dates(10);

    // Case A: Missing 1 day inside the 5-day window (only 4 of 5 days present) -> MUST be Incomplete!
    let mut flows_missing_one: Vec<RawDailyCapitalFlow> = dates
        .iter()
        .map(|d| RawDailyCapitalFlow {
            date: d.format("%Y-%m-%d").to_string(),
            main_net_inflow: Some(dec("100")),
        })
        .collect();
    flows_missing_one.remove(7); // drop 1 day inside last 5 days

    let raw_missing = envelope(RawCapitalFlowData {
        code: "600519".to_owned(),
        status: Some("ok".to_owned()),
        stock_flow: BTreeMap::new(),
        daily_flows: flows_missing_one,
        sector_rankings: BTreeMap::new(),
        source_chain: vec![],
        errors: vec![],
    });
    let res_missing = validate_capital_flow(&raw_missing, &dates).expect("valid");
    assert_eq!(res_missing.report.completeness, CompletenessLevel::Degraded);
    assert!(matches!(
        res_missing.window_5d,
        WindowMetric::Incomplete {
            expected_days: 5,
            actual_days: 4,
            ..
        }
    ));
    assert!(matches!(
        res_missing.window_10d,
        WindowMetric::Incomplete {
            expected_days: 10,
            actual_days: 9,
            ..
        }
    ));

    // Case B: One day in last 5 days has main_net_inflow = None -> MUST be Incomplete!
    let mut flows_with_null: Vec<RawDailyCapitalFlow> = dates
        .iter()
        .map(|d| RawDailyCapitalFlow {
            date: d.format("%Y-%m-%d").to_string(),
            main_net_inflow: Some(dec("100")),
        })
        .collect();
    flows_with_null[8].main_net_inflow = None;
    let raw_null = envelope(RawCapitalFlowData {
        code: "600519".to_owned(),
        status: Some("ok".to_owned()),
        stock_flow: BTreeMap::new(),
        daily_flows: flows_with_null,
        sector_rankings: BTreeMap::new(),
        source_chain: vec![],
        errors: vec![],
    });
    let res_null = validate_capital_flow(&raw_null, &dates).expect("valid");
    assert!(matches!(
        res_null.window_5d,
        WindowMetric::Incomplete {
            expected_days: 5,
            actual_days: 4,
            ..
        }
    ));

    // Case C: Latest capital flow lags 1 day behind latest K-line date -> MUST be Incomplete!
    let flows_lagging: Vec<RawDailyCapitalFlow> = dates[..9]
        .iter()
        .map(|d| RawDailyCapitalFlow {
            date: d.format("%Y-%m-%d").to_string(),
            main_net_inflow: Some(dec("100")),
        })
        .collect();
    let raw_lag = envelope(RawCapitalFlowData {
        code: "600519".to_owned(),
        status: Some("ok".to_owned()),
        stock_flow: BTreeMap::new(),
        daily_flows: flows_lagging,
        sector_rankings: BTreeMap::new(),
        source_chain: vec![],
        errors: vec![],
    });
    let res_lag = validate_capital_flow(&raw_lag, &dates).expect("valid");
    match res_lag.window_5d {
        WindowMetric::Incomplete {
            expected_days,
            actual_days,
            reason,
        } => {
            assert_eq!(expected_days, 5);
            assert_eq!(actual_days, 4);
            assert!(
                reason.contains("lags behind"),
                "unexpected reason: {reason}"
            );
        }
        other => panic!("expected Incomplete lag window, got {other:?}"),
    }
}

// ======================================================================
// 2. Realtime Quote, ETF Metrics, and Index Valuation Validators
// ======================================================================

#[test]
fn realtime_quote_enforces_price_unit_missing_fields_and_turnover_bounds() {
    let raw_ok = envelope(RawRealtimeQuote {
        code: "600519".to_owned(),
        name: Some("贵州茅台".to_owned()),
        market: Some("cn".to_owned()),
        currency: Some("CNY".to_owned()),
        price: Some(dec("1520.0")),
        change_pct: Some(dec("1.25")),
        change_amount: Some(dec("18.75")),
        open_price: Some(dec("1505.0")),
        high: Some(dec("1525.0")),
        low: Some(dec("1500.0")),
        pre_close: Some(dec("1501.25")),
        volume: Some(120_000),
        amount: Some(dec("182400000")),
        volume_ratio: None,                // missing optional -> Degraded
        turnover_rate: Some(dec("145.5")), // > 100 -> out-of-bounds circuit break -> reset to None
        amplitude: Some(dec("1.67")),
        pe_ratio: Some(dec("22.5")),
        pb_ratio: Some(dec("7.2")),
        total_mv: Some(dec("1900000000000")),
        circ_mv: Some(dec("1900000000000")),
        provider_timestamp: None,
        quote_date: None,
        is_stale: Some(false),
        stale_seconds: Some(2),
        fallback_from: None,
        data_quality: Some("ok".to_owned()),
    });

    let res = validate_realtime_quote(&raw_ok).expect("valid quote");
    assert_eq!(res.quote.price, dec("1520.0"));
    assert_eq!(res.quote.volume, Some(Shares::new(120_000)));
    assert_eq!(res.quote.turnover_rate, None);
    assert_eq!(res.quote.volume_ratio, None);
    assert_eq!(res.report.completeness, CompletenessLevel::Degraded);
    assert!(res
        .report
        .missing_fields
        .contains(&"turnover_rate".to_owned()));
    assert!(res
        .report
        .missing_fields
        .contains(&"volume_ratio".to_owned()));
    assert!(res.report.issues.iter().any(|i| matches!(
        i,
        ValidationIssue::OutOfBoundsField { field, .. } if field == "turnover_rate"
    )));

    // Non-positive price rejected
    let mut bad_price = raw_ok.clone();
    bad_price.data.as_mut().unwrap().price = Some(Decimal::ZERO);
    assert!(matches!(
        validate_realtime_quote(&bad_price),
        Err(ValidatorError::ValidationRejected { .. })
    ));

    // Wrong volume_unit rejected
    let mut bad_unit = raw_ok;
    bad_unit.volume_unit = "lots".to_owned();
    assert!(matches!(
        validate_realtime_quote(&bad_unit),
        Err(ValidatorError::UnitMismatch { .. })
    ));
}

#[test]
fn etf_metrics_and_index_valuation_circuit_break_out_of_bounds_fields() {
    // ETF with |premium_discount_rate| = 35% (> 30%) and missing iopv
    let raw_etf = envelope(RawEtfMetricsData {
        code: "563360".to_owned(),
        name: Some("A500ETF".to_owned()),
        price: Some(dec("1.05")),
        iopv: None,
        premium_discount_rate: Some(dec("35.0")),
        latest_shares: Some(dec("10000000000")),
        total_mv: Some(dec("10500000000")),
        circ_mv: Some(dec("10500000000")),
        volume: Some(50_000_000),
        amount: Some(dec("52500000")),
        recent_share_changes: vec![],
        errors: vec![],
    });
    let etf_res = validate_etf_metrics(&raw_etf).expect("valid etf");
    assert_eq!(etf_res.metrics.iopv, None);
    assert_eq!(etf_res.metrics.premium_discount_rate, None);
    assert_eq!(etf_res.report.completeness, CompletenessLevel::Degraded);
    assert!(etf_res.report.missing_fields.contains(&"iopv".to_owned()));
    assert!(etf_res
        .report
        .missing_fields
        .contains(&"premium_discount_rate".to_owned()));
    assert!(etf_res.report.issues.iter().any(|i| matches!(
        i,
        ValidationIssue::OutOfBoundsField { field, .. } if field == "premium_discount_rate"
    )));

    // Index valuation with pe_percentile = 105 (> 100) and pb = None
    let raw_val = envelope(RawIndexValuationData {
        code: "000300".to_owned(),
        name: Some("沪深300".to_owned()),
        trade_date: Some("2026-12-03".to_owned()),
        pe_ttm: Some(dec("12.4")),
        pe_static: Some(dec("11.9")),
        pe_percentile: Some(dec("105.0")),
        pb: None,
        pb_percentile: Some(dec("-1.5")),
        sample_count: Some(2500),
        margin_balance: Some(RawMarginBalanceData {
            trade_date: Some("2026-12-02".to_owned()),
            sse_margin_balance: Some(dec("900000000000")),
            szse_margin_balance: Some(dec("850000000000")),
            total_margin_balance: Some(dec("1750000000000")),
            margin_securities_balance: None,
            total_margin_trading_balance: None,
        }),
        errors: vec![],
    });
    let val_res = validate_index_valuation(&raw_val).expect("valid valuation");
    assert_eq!(val_res.valuation.pe_percentile, None);
    assert_eq!(val_res.valuation.pb_percentile, None);
    assert_eq!(val_res.valuation.pb, None);
    assert_eq!(val_res.report.completeness, CompletenessLevel::Degraded);
    assert!(val_res
        .report
        .missing_fields
        .contains(&"pe_percentile".to_owned()));
    assert!(val_res
        .report
        .missing_fields
        .contains(&"pb_percentile".to_owned()));
    assert!(val_res.report.missing_fields.contains(&"pb".to_owned()));
    assert_eq!(val_res.report.issues.len(), 2);
}

// ======================================================================
// 3. SecurityValidationBundle Unified Aggregation Test
// ======================================================================

#[test]
fn security_validation_bundle_aggregates_all_components_and_reports() {
    let dates = sequential_dates(10);
    let bars: Vec<RawDailyBar> = dates
        .iter()
        .map(|d| RawDailyBar {
            date: d.format("%Y-%m-%d").to_string(),
            open: Some(dec("10.0")),
            high: Some(dec("10.5")),
            low: Some(dec("9.8")),
            close: Some(dec("10.2")),
            volume: Some(100_000),
            amount: Some(dec("1020000")),
            pct_chg: Some(dec("0.0")),
        })
        .collect();
    let raw_bars = envelope(RawDailyBarsData {
        code: "510300".to_owned(),
        count: bars.len(),
        bars,
    });

    let raw_quote = envelope(RawRealtimeQuote {
        code: "510300".to_owned(),
        name: Some("沪深300ETF".to_owned()),
        market: Some("cn".to_owned()),
        currency: Some("CNY".to_owned()),
        price: Some(dec("4.12")),
        change_pct: Some(dec("0.5")),
        change_amount: Some(dec("0.02")),
        open_price: Some(dec("4.10")),
        high: Some(dec("4.15")),
        low: Some(dec("4.09")),
        pre_close: Some(dec("4.10")),
        volume: Some(200_000),
        amount: Some(dec("824000")),
        volume_ratio: Some(dec("1.1")),
        turnover_rate: Some(dec("1.2")),
        amplitude: Some(dec("1.46")),
        pe_ratio: Some(dec("12.0")),
        pb_ratio: Some(dec("1.3")),
        total_mv: None,
        circ_mv: None,
        provider_timestamp: None,
        quote_date: None,
        is_stale: Some(false),
        stale_seconds: Some(1),
        fallback_from: None,
        data_quality: Some("ok".to_owned()),
    });

    // Only 5 days of capital flow -> 5d Valid, 10d Incomplete -> bundle Degraded
    let flows_5d: Vec<RawDailyCapitalFlow> = dates[5..]
        .iter()
        .map(|d| RawDailyCapitalFlow {
            date: d.format("%Y-%m-%d").to_string(),
            main_net_inflow: Some(dec("50000")),
        })
        .collect();
    let raw_cf = envelope(RawCapitalFlowData {
        code: "510300".to_owned(),
        status: Some("ok".to_owned()),
        stock_flow: BTreeMap::new(),
        daily_flows: flows_5d,
        sector_rankings: BTreeMap::new(),
        source_chain: vec![],
        errors: vec![],
    });

    let raw_etf = envelope(RawEtfMetricsData {
        code: "510300".to_owned(),
        name: Some("沪深300ETF".to_owned()),
        price: Some(dec("4.12")),
        iopv: Some(dec("4.11")),
        premium_discount_rate: Some(dec("0.24")),
        latest_shares: Some(dec("50000000000")),
        total_mv: Some(dec("206000000000")),
        circ_mv: Some(dec("206000000000")),
        volume: Some(200_000),
        amount: Some(dec("824000")),
        recent_share_changes: vec![],
        errors: vec![],
    });

    let bundle = SecurityValidationBundle::validate(RawSecurityBundleInput {
        daily_bars: &raw_bars,
        realtime_quote: Some(&raw_quote),
        capital_flow: Some(&raw_cf),
        etf_metrics: Some(&raw_etf),
        index_valuation: None,
    })
    .expect("bundle validation ok");

    assert_eq!(bundle.code, "510300");
    assert_eq!(bundle.bars.len(), 10);
    assert!(bundle.realtime_quote.is_some());
    assert!(bundle.etf_metrics.is_some());
    let cf = bundle.capital_flow.as_ref().expect("capital flow present");
    assert!(cf.window_5d.is_valid());
    assert!(matches!(
        cf.window_10d,
        WindowMetric::Incomplete {
            expected_days: 10,
            actual_days: 5,
            ..
        }
    ));
    assert_eq!(bundle.report.sufficiency, BarSufficiency::ShortOnly);
    assert_eq!(bundle.report.completeness, CompletenessLevel::Degraded);
    assert!(bundle
        .report
        .missing_fields
        .contains(&"capital_flow_10d".to_owned()));
}
