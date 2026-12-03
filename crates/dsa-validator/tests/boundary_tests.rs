use chrono::{NaiveDate, Utc};
use dsa_validator::{
    AmountYuan, BarStatus, BarSufficiency, CompletenessLevel, CorporateActionFlag,
    DataQualityReport, IssueSeverity, Pct, RawApiResponse, RawCapitalFlowData, RawDailyBar,
    RawDailyBarsData, RawEtfMetricsData, RawIndexValuationData, RawRealtimeQuote,
    RawUpstreamFailureResponse, Shares, ValidatedBar, ValidationIssue, ValidatorError,
    WindowMetric,
};
use pretty_assertions::assert_eq;
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

#[test]
fn deserializes_daily_bars_envelope_with_strict_nulls() {
    let payload = r#"{
        "ok": true,
        "source": "EfinanceFetcher",
        "volume_unit": "shares",
        "fetched_at": "2026-12-03T12:00:00Z",
        "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
        "missing_fields": ["open", "volume", "amount"],
        "data": {
            "code": "600519",
            "count": 2,
            "bars": [
                {
                    "date": "2026-12-02",
                    "open": 1510.25,
                    "high": 1528.5,
                    "low": 1502.0,
                    "close": 1522.0,
                    "volume": 2480000,
                    "amount": 3774560000.0,
                    "pct_chg": 0.79
                },
                {
                    "date": "2026-12-03",
                    "open": null,
                    "high": 1535.0,
                    "low": 1518.0,
                    "close": 1530.5,
                    "volume": null,
                    "amount": null,
                    "pct_chg": 0.0
                }
            ]
        }
    }"#;

    let resp: RawApiResponse<RawDailyBarsData> =
        serde_json::from_str(payload).expect("valid ApiResponse<DailyBarsData>");
    assert!(resp.ok);
    assert_eq!(resp.source.as_deref(), Some("EfinanceFetcher"));
    assert_eq!(resp.volume_unit, "shares");

    let data = resp.data.expect("data present");
    assert_eq!(data.count, 2);
    assert_eq!(data.bars[0].open, Some(dec("1510.25")));
    assert_eq!(data.bars[0].volume, Some(2_480_000));
    // Nulls stay None; legitimate 0.0 stays Some(0.0)
    assert_eq!(data.bars[1].open, None);
    assert_eq!(data.bars[1].volume, None);
    assert_eq!(data.bars[1].amount, None);
    assert_eq!(data.bars[1].pct_chg, Some(Decimal::ZERO));
}

#[test]
fn rejects_non_finite_strings_and_negative_volume() {
    for bad_token in [
        "NaN",
        "nan",
        "Infinity",
        "-Infinity",
        "+Infinity",
        "inf",
        "-inf",
    ] {
        let json = format!(r#"{{"date":"2026-12-03","open":"{bad_token}"}}"#);
        let res: Result<RawDailyBar, _> = serde_json::from_str(&json);
        assert!(
            res.is_err(),
            "expected error for non-finite open token '{bad_token}', got {res:?}"
        );
    }

    let neg_vol_json = r#"{"date":"2026-12-03","volume":-100}"#;
    let res: Result<RawDailyBar, _> = serde_json::from_str(neg_vol_json);
    assert!(res.is_err(), "negative volume must be rejected");

    let nan_vol_json = r#"{"date":"2026-12-03","volume":"NaN"}"#;
    let res: Result<RawDailyBar, _> = serde_json::from_str(nan_vol_json);
    assert!(res.is_err(), "NaN string volume must be rejected");
}

#[test]
fn deserializes_realtime_etf_valuation_capital_flow_and_502_payloads() {
    let quote_json = r#"{
        "code": "510300",
        "name": "沪深300ETF",
        "price": 4.123,
        "volume": 150000,
        "amount": 618450.0,
        "pe_ratio": null,
        "is_stale": false,
        "stale_seconds": 3
    }"#;
    let quote: RawRealtimeQuote = serde_json::from_str(quote_json).expect("valid quote");
    assert_eq!(quote.price, Some(dec("4.123")));
    assert_eq!(quote.volume, Some(150_000));
    assert_eq!(quote.pe_ratio, None);

    let etf_json = r#"{
        "code": "563360",
        "name": "A500ETF",
        "price": 1.05,
        "iopv": 1.045,
        "premium_discount_rate": 0.4785,
        "latest_shares": 10000000000.0,
        "total_mv": null,
        "volume": 10000000,
        "recent_share_changes": [
            {"date": "2026-12-02", "shares": 10000000000.0, "share_change": 200000000.0, "share_change_pct": 2.0408}
        ],
        "errors": []
    }"#;
    let etf: RawEtfMetricsData = serde_json::from_str(etf_json).expect("valid etf metrics");
    assert_eq!(etf.iopv, Some(dec("1.045")));
    assert_eq!(etf.total_mv, None);
    assert_eq!(etf.recent_share_changes.len(), 1);

    let val_json = r#"{
        "code": "000300",
        "name": "沪深300",
        "trade_date": "2026-12-03",
        "pe_ttm": 12.0,
        "pe_percentile": 75.0,
        "pb": 1.3,
        "pb_percentile": 75.0,
        "sample_count": 4,
        "margin_balance": {
            "trade_date": "2026-12-02",
            "sse_margin_balance": 900000000000.0,
            "szse_margin_balance": 850000000000.0,
            "total_margin_balance": 1750000000000.0,
            "margin_securities_balance": null,
            "total_margin_trading_balance": null
        },
        "errors": []
    }"#;
    let val: RawIndexValuationData = serde_json::from_str(val_json).expect("valid valuation");
    assert_eq!(val.pe_ttm, Some(dec("12.0")));
    assert_eq!(val.sample_count, Some(4));
    assert_eq!(
        val.margin_balance
            .as_ref()
            .and_then(|m| m.total_margin_balance),
        Some(dec("1750000000000.0"))
    );

    let cf_json = r#"{
        "code": "600519",
        "status": "ok",
        "stock_flow": {"main_net_inflow": 123456.78, "retail_net": null},
        "sector_rankings": {"top": [], "bottom": []},
        "source_chain": [{"provider": "akshare", "result": "ok"}],
        "errors": []
    }"#;
    let cf: RawCapitalFlowData = serde_json::from_str(cf_json).expect("valid capital flow");
    assert_eq!(cf.status.as_deref(), Some("ok"));

    let fail_json = r#"{
        "ok": false,
        "error": "All daily bar providers failed for 600519",
        "source": null,
        "volume_unit": "shares",
        "fetched_at": "2026-12-03T12:00:05Z",
        "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
        "missing_fields": [],
        "provider_errors": [
            {"provider": "EfinanceFetcher", "error": "timeout"}
        ]
    }"#;
    let fail: RawUpstreamFailureResponse =
        serde_json::from_str(fail_json).expect("valid 502 payload");
    assert!(!fail.ok);
    assert_eq!(fail.provider_errors.len(), 1);
}

#[test]
fn unit_newtypes_enforce_safety_and_exact_decimal_math() {
    let shares = Shares::from_checked_unit(10_000, "shares").expect("valid shares unit");
    assert_eq!(shares.as_u64(), 10_000);
    assert_eq!(Shares::from_lots(100), Some(Shares(10_000)));

    let err = Shares::from_checked_unit(100, "lots").expect_err("lots must be rejected");
    assert!(matches!(err, ValidatorError::UnitMismatch { .. }));

    let neg = Shares::try_from_i64(-1).expect_err("negative shares rejected");
    assert!(matches!(neg, ValidatorError::NegativeValue { .. }));

    let amt = AmountYuan::try_non_negative(dec("150000")).expect("non-negative amount");
    assert_eq!(amt.average_price(shares), Some(dec("15")));
    assert_eq!(amt.average_price(Shares::ZERO), None);
    assert_eq!(AmountYuan::from_wan(dec("15")), Some(amt));

    let pct = Pct::from_price_change(dec("100"), dec("105")).expect("valid change");
    assert_eq!(pct, Pct::new(dec("5")));
    assert_eq!(pct.to_ratio(), dec("0.05"));
    assert_eq!(Pct::from_price_change(Decimal::ZERO, dec("10")), None);
}

#[test]
fn domain_models_classify_sufficiency_metrics_and_quality_report() {
    assert_eq!(
        BarSufficiency::from_active_bar_count(4),
        BarSufficiency::Insufficient
    );
    assert_eq!(
        BarSufficiency::from_active_bar_count(5),
        BarSufficiency::ShortOnly
    );
    assert_eq!(
        BarSufficiency::from_active_bar_count(20),
        BarSufficiency::MediumReady
    );
    assert_eq!(
        BarSufficiency::from_active_bar_count(60),
        BarSufficiency::FullReady
    );

    let bar = ValidatedBar {
        date: NaiveDate::from_ymd_opt(2026, 12, 3).expect("valid date"),
        open: Some(dec("10.0")),
        high: Some(dec("10.5")),
        low: Some(dec("9.8")),
        close: Some(dec("10.2")),
        volume: Shares::new(50_000),
        amount: Some(AmountYuan::new(dec("510000"))),
        pct_chg: Some(Pct::new(dec("2.0"))),
        status: BarStatus::Active,
        corporate_action: CorporateActionFlag::None,
    };
    assert!(bar.is_active());
    assert!(bar.ohlc().is_some());
    assert!(!bar.has_corporate_action_warning());

    let valid_metric: WindowMetric<Decimal> = WindowMetric::Valid(dec("10.25"));
    assert!(valid_metric.is_valid());
    assert_eq!(valid_metric.as_value(), Some(&dec("10.25")));

    let incomplete: WindowMetric<Decimal> = WindowMetric::Incomplete {
        expected_days: 20,
        actual_days: 8,
        reason: "insufficient history".to_owned(),
    };
    assert!(!incomplete.is_valid());
    assert_eq!(incomplete.into_value(), None);

    let issue = ValidationIssue::SuspectedUnadjustedGap {
        date: bar.date,
        prev_close: dec("20.0"),
        open: dec("10.0"),
        close: dec("10.1"),
        jump_pct: dec("-49.5"),
    };
    assert_eq!(issue.severity(), IssueSeverity::Warning);

    let report = DataQualityReport {
        code: "600519".to_owned(),
        source: Some("EfinanceFetcher".to_owned()),
        upstream_commit: Some("603c6efd8cca3cac45d2a52d2522779000ec1b10".to_owned()),
        fetched_at: Utc::now(),
        completeness: CompletenessLevel::Degraded,
        sufficiency: BarSufficiency::MediumReady,
        total_bars: 25,
        active_bars: 25,
        suspended_bars: 0,
        missing_fields: vec!["amount".to_owned()],
        corporate_action_flags: vec![],
        issues: vec![issue],
    };
    assert!(report.is_usable());
    assert!(report.has_warnings());
    assert!(!report.has_errors());
}
