use chrono::{NaiveDate, Utc};
use dsa_validator::{
    validate_daily_bars, BarStatus, BarSufficiency, CompletenessLevel, CorporateActionFlag,
    RawApiResponse, RawDailyBar, RawDailyBarsData, Shares, ValidationIssue, ValidatorError,
};
use pretty_assertions::assert_eq;
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

fn make_envelope(
    ok: bool,
    volume_unit: &str,
    bars: Vec<RawDailyBar>,
) -> RawApiResponse<RawDailyBarsData> {
    RawApiResponse {
        ok,
        source: Some("EfinanceFetcher".to_owned()),
        volume_unit: volume_unit.to_owned(),
        fetched_at: Utc::now(),
        upstream_commit: Some("603c6efd8cca3cac45d2a52d2522779000ec1b10".to_owned()),
        missing_fields: vec![],
        data: Some(RawDailyBarsData {
            code: "600519".to_owned(),
            count: bars.len(),
            bars,
        }),
    }
}

fn active_bar(date: &str, open: &str, high: &str, low: &str, close: &str, vol: u64) -> RawDailyBar {
    RawDailyBar {
        date: date.to_owned(),
        open: Some(dec(open)),
        high: Some(dec(high)),
        low: Some(dec(low)),
        close: Some(dec(close)),
        volume: Some(vol),
        amount: Some(dec("1000000")),
        pct_chg: None,
    }
}

#[test]
fn rejects_bad_envelope_ok_or_volume_unit_or_missing_data() {
    let not_ok = make_envelope(false, "shares", vec![]);
    assert!(matches!(
        validate_daily_bars(&not_ok),
        Err(ValidatorError::UpstreamEnvelopeNotOk { .. })
    ));

    let wrong_unit = make_envelope(true, "lots", vec![]);
    assert!(matches!(
        validate_daily_bars(&wrong_unit),
        Err(ValidatorError::UnitMismatch { .. })
    ));

    let missing_data = RawApiResponse::<RawDailyBarsData> {
        ok: true,
        source: Some("AkshareFetcher".to_owned()),
        volume_unit: "shares".to_owned(),
        fetched_at: Utc::now(),
        upstream_commit: None,
        missing_fields: vec![],
        data: None,
    };
    assert!(matches!(
        validate_daily_bars(&missing_data),
        Err(ValidatorError::MissingPayload { .. })
    ));
}

#[test]
fn sorts_ascending_and_deduplicates_keeping_latest_entry() {
    let bars = vec![
        active_bar("2026-12-03", "10.5", "10.8", "10.4", "10.6", 30_000),
        active_bar("2026-12-01", "10.0", "10.2", "9.9", "10.1", 10_000),
        active_bar("2026-12-02", "10.1", "10.4", "10.0", "10.3", 20_000),
        // Duplicate of 2026-12-02 with updated close=10.35 and volume=25_000
        active_bar("2026-12-02", "10.1", "10.5", "10.0", "10.35", 25_000),
    ];

    let res = validate_daily_bars(&make_envelope(true, "shares", bars)).expect("valid");
    assert_eq!(res.bars.len(), 3);
    assert_eq!(
        res.bars[0].date,
        NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
    );
    assert_eq!(
        res.bars[1].date,
        NaiveDate::from_ymd_opt(2026, 12, 2).unwrap()
    );
    assert_eq!(
        res.bars[2].date,
        NaiveDate::from_ymd_opt(2026, 12, 3).unwrap()
    );
    // Latest duplicate kept
    assert_eq!(res.bars[1].close, Some(dec("10.35")));
    assert_eq!(res.bars[1].volume, Shares::new(25_000));
    assert!(res.report.issues.contains(&ValidationIssue::DuplicateDate {
        date: NaiveDate::from_ymd_opt(2026, 12, 2).unwrap()
    }));
}

#[test]
fn separates_suspended_bars_and_drops_incomplete_bars_with_recent_5_day_rejection() {
    // 7 distinct days:
    // Day 1 (old, index 0): incomplete non-suspended -> dropped, Degraded only
    // Day 2: suspended with ALL prices None -> BarStatus::Suspended, prices kept None
    // Days 3..7: active
    let mut bars_old_incomplete = vec![
        RawDailyBar {
            date: "2026-11-23".to_owned(),
            open: None, // missing critical field outside recent 5 days
            high: Some(dec("10.2")),
            low: Some(dec("9.9")),
            close: Some(dec("10.0")),
            volume: Some(10_000),
            amount: None,
            pct_chg: None,
        },
        RawDailyBar {
            date: "2026-11-24".to_owned(),
            open: None,
            high: None,
            low: None,
            close: None,
            volume: Some(0), // suspended even with null prices!
            amount: None,
            pct_chg: None,
        },
        active_bar("2026-11-25", "10.0", "10.2", "9.9", "10.1", 10_000),
        active_bar("2026-11-26", "10.1", "10.3", "10.0", "10.2", 12_000),
        active_bar("2026-11-27", "10.2", "10.4", "10.1", "10.3", 13_000),
        active_bar("2026-11-30", "10.3", "10.5", "10.2", "10.4", 14_000),
        active_bar("2026-12-01", "10.4", "10.6", "10.3", "10.5", 15_000),
    ];

    let res_old = validate_daily_bars(&make_envelope(true, "shares", bars_old_incomplete.clone()))
        .expect("valid");
    assert_eq!(res_old.report.completeness, CompletenessLevel::Degraded);
    assert_eq!(res_old.report.active_bars, 5);
    assert_eq!(res_old.report.suspended_bars, 1);
    assert_eq!(res_old.report.sufficiency, BarSufficiency::ShortOnly);
    assert_eq!(res_old.bars.len(), 6); // 1 incomplete dropped, 1 suspended + 5 active kept
    assert_eq!(res_old.bars[0].status, BarStatus::Suspended);
    assert_eq!(res_old.bars[0].open, None);
    assert_eq!(res_old.bars[0].volume, Shares::ZERO);
    assert!(res_old.report.missing_fields.contains(&"open".to_owned()));

    // Now make a bar inside the recent 5 trading days incomplete -> CompletenessLevel::Rejected
    bars_old_incomplete[5].close = None;
    let res_recent =
        validate_daily_bars(&make_envelope(true, "shares", bars_old_incomplete)).expect("valid");
    assert_eq!(res_recent.report.completeness, CompletenessLevel::Rejected);
    assert_eq!(res_recent.report.active_bars, 4);
    assert_eq!(res_recent.report.sufficiency, BarSufficiency::Insufficient);
}

#[test]
fn ohlc_clamps_within_qfq_epsilon_and_rejects_beyond_tolerance_or_non_positive() {
    // Within epsilon=0.0005: open=10.0000, close=10.0004, high=10.0000 (0.0004 below close), low=10.0004 (0.0004 above open)
    let clampable = vec![active_bar(
        "2026-12-03",
        "10.0000",
        "10.0000",
        "10.0004",
        "10.0004",
        50_000,
    )];
    let res = validate_daily_bars(&make_envelope(true, "shares", clampable)).expect("clamped ok");
    assert_eq!(res.bars.len(), 1);
    assert_eq!(res.bars[0].high, Some(dec("10.0004")));
    assert_eq!(res.bars[0].low, Some(dec("10.0000")));
    assert_eq!(res.report.completeness, CompletenessLevel::Complete);
    assert!(res
        .report
        .issues
        .iter()
        .any(|i| matches!(i, ValidationIssue::OhlcEnvelopeClamped { .. })));

    // Beyond epsilon=0.0005: high=9.9990 vs open=10.0000 (delta = 0.0010 > 0.0005) -> Error!
    let inverted = vec![active_bar(
        "2026-12-03",
        "10.0000",
        "9.9990",
        "9.9900",
        "10.0000",
        50_000,
    )];
    let err = validate_daily_bars(&make_envelope(true, "shares", inverted))
        .expect_err("must reject envelope inversion");
    match err {
        ValidatorError::ValidationRejected { issues } => {
            assert!(issues
                .iter()
                .any(|i| matches!(i, ValidationIssue::OhlcEnvelopeInversion { .. })));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Non-positive price -> Error!
    let non_pos = vec![active_bar("2026-12-03", "0", "10.0", "9.5", "9.8", 50_000)];
    let err_np = validate_daily_bars(&make_envelope(true, "shares", non_pos))
        .expect_err("must reject zero price");
    match err_np {
        ValidatorError::ValidationRejected { issues } => {
            assert!(issues
                .iter()
                .any(|i| matches!(i, ValidationIssue::NonPositivePrice { .. })));
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn detects_suspected_ex_dividend_gap_across_adjacent_active_bars() {
    let mut b1 = active_bar("2026-12-01", "20.00", "20.50", "19.80", "20.00", 100_000);
    b1.pct_chg = Some(dec("0.50"));

    // Intervening suspended day should be skipped when comparing adjacent Active bars
    let suspended = RawDailyBar {
        date: "2026-12-02".to_owned(),
        open: Some(dec("20.00")),
        high: Some(dec("20.00")),
        low: Some(dec("20.00")),
        close: Some(dec("20.00")),
        volume: Some(0),
        amount: Some(dec("0")),
        pct_chg: Some(dec("0")),
    };

    // Unadjusted 10-for-10 stock split: close drops from 20.00 -> 10.10 (theoretical -49.5%),
    // while exchange reports +1.00% pct_chg -> deviation = 50.5% > 0.5%
    let mut b3 = active_bar("2026-12-03", "10.00", "10.20", "9.95", "10.10", 200_000);
    b3.pct_chg = Some(dec("1.00"));

    // Normal next day: 10.10 -> 10.20 (+0.9901% theoretical vs +1.00% reported -> 0.01% <= 0.5%)
    let mut b4 = active_bar("2026-12-04", "10.10", "10.25", "10.05", "10.20", 180_000);
    b4.pct_chg = Some(dec("1.00"));

    let res = validate_daily_bars(&make_envelope(true, "shares", vec![b1, suspended, b3, b4]))
        .expect("valid");

    let ex_date = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
    assert_eq!(
        res.report.corporate_action_flags,
        vec![CorporateActionFlag::SuspectedExDividend { date: ex_date }]
    );
    assert_eq!(
        res.bars[2].corporate_action,
        CorporateActionFlag::SuspectedExDividend { date: ex_date }
    );
    assert_eq!(res.bars[3].corporate_action, CorporateActionFlag::None);
    assert_eq!(res.report.completeness, CompletenessLevel::Degraded);
}

#[test]
fn computes_exact_bar_sufficiency_tiers_from_active_count() {
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let make_n_bars = |n: usize| -> Vec<RawDailyBar> {
        (0..n)
            .map(|i| {
                let d = start + chrono::Duration::days(i as i64);
                active_bar(
                    &d.format("%Y-%m-%d").to_string(),
                    "10.0",
                    "10.5",
                    "9.8",
                    "10.2",
                    50_000,
                )
            })
            .collect()
    };

    for (count, expected) in [
        (4, BarSufficiency::Insufficient),
        (5, BarSufficiency::ShortOnly),
        (20, BarSufficiency::MediumReady),
        (60, BarSufficiency::FullReady),
    ] {
        let res =
            validate_daily_bars(&make_envelope(true, "shares", make_n_bars(count))).expect("valid");
        assert_eq!(res.report.active_bars, count);
        assert_eq!(res.report.sufficiency, expected);
        assert_eq!(res.report.completeness, CompletenessLevel::Complete);
    }
}
