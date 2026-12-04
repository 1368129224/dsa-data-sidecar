use std::str::FromStr;

use chrono::{Duration, NaiveDate};
use dsa_ta_engine::{
    analyze_trend, classify_trend_status, ema_series, sample_std_dev, sma, wilder_rma_series,
    BiasSafety, TrendStatus,
};
use dsa_validator::{
    AmountYuan, BarStatus, CorporateActionFlag, Shares, ValidatedBar, WindowMetric,
};
use pretty_assertions::assert_eq;
use rust_decimal::Decimal;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

fn make_active_bar(day_offset: i64, close: Decimal) -> ValidatedBar {
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    ValidatedBar {
        date: start + Duration::days(day_offset),
        open: Some(close),
        high: Some(close + dec("0.5")),
        low: Some(close - dec("0.5")),
        close: Some(close),
        volume: Shares::new(100_000),
        amount: Some(AmountYuan::new(close * Decimal::from(100_000))),
        pct_chg: None,
        status: BarStatus::Active,
        corporate_action: CorporateActionFlag::None,
    }
}

fn make_suspended_bar(day_offset: i64, close: Option<Decimal>) -> ValidatedBar {
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    ValidatedBar {
        date: start + Duration::days(day_offset),
        open: close,
        high: close,
        low: close,
        close,
        volume: Shares::ZERO,
        amount: None,
        pct_chg: None,
        status: BarStatus::Suspended,
        corporate_action: CorporateActionFlag::None,
    }
}

// ======================================================================
// 1. Math Primitives: Pandas & A-Share Formula Parity
// ======================================================================

#[test]
fn math_primitives_match_pandas_and_tonghuashun_golden_values() {
    let series: Vec<Decimal> = [
        "10.0", "10.5", "10.2", "10.8", "11.1", "10.9", "11.4", "11.8", "11.5", "12.0", "12.4",
        "12.2",
    ]
    .into_iter()
    .map(dec)
    .collect();

    // SMA(5) of trailing [11.8, 11.5, 12.0, 12.4, 12.2] = 59.9 / 5 = 11.98
    assert_eq!(sma(&series, 5), Some(dec("11.98")));
    assert_eq!(sma(&series, 0), None);
    assert_eq!(sma(&series, 20), None);

    // EMA(5) & EMA(12) matching pandas.Series.ewm(span=N, adjust=False).mean()
    let ema5 = ema_series(&series, 5);
    assert_eq!(ema5.len(), series.len());
    assert_eq!(ema5[0], dec("10.0"));
    assert_eq!(ema5.last().unwrap().round_dp(8), dec("11.95391059"));

    let ema12 = ema_series(&series, 12);
    assert_eq!(ema12[0], dec("10.0"));
    assert_eq!(ema12.last().unwrap().round_dp(8), dec("11.40340739"));

    // Wilder RMA(6) matching Tonghuashun SMA(X, 6, 1) / pandas ewm(alpha=1/6, adjust=False)
    let rma6 = wilder_rma_series(&series, 6);
    assert_eq!(rma6[0], dec("10.0"));
    assert_eq!(rma6.last().unwrap().round_dp(8), dec("11.46693253"));

    // Sample std dev (ddof=1) matching pandas rolling(5).std(ddof=1)
    assert_eq!(sample_std_dev(&series, 5), Some(dec("0.349285")));
    assert_eq!(sample_std_dev(&series, 1), None);
    assert_eq!(
        sample_std_dev(&[dec("5.0"), dec("5.0"), dec("5.0")], 3),
        Some(Decimal::ZERO)
    );
}

#[test]
fn recursive_smoothers_handle_long_high_priced_series_without_overflow() {
    // 250 bars around 1500+ RMB (e.g. Kweichow Moutai) with long span=60
    let closes: Vec<Decimal> = (0..250)
        .map(|i| dec("1500.00") + Decimal::from(i) * dec("1.37"))
        .collect();
    let ema60 = ema_series(&closes, 60);
    let rma60 = wilder_rma_series(&closes, 60);
    assert_eq!(ema60.len(), 250);
    assert_eq!(rma60.len(), 250);
    assert!(ema60.last().unwrap() > &dec("1700"));
    assert!(sample_std_dev(&closes, 20).is_some());
}

// ======================================================================
// 2. Active-Bars-Only Filtering, Bias Precision & Window Sufficiency
// ======================================================================

#[test]
fn trend_filters_out_suspended_bars_and_computes_exact_bias_and_safety() {
    // 5 active bars: closes = [10, 10, 10, 10, 11] -> MA5 = 10.2, bias_ma5 = (11 - 10.2)/10.2 * 100 = 7.8431%
    // Interleave 2 suspended bars (one with null close, one with bogus price 999) — both MUST be ignored!
    let bars = vec![
        make_active_bar(0, dec("10.0")),
        make_suspended_bar(1, None),
        make_active_bar(2, dec("10.0")),
        make_active_bar(3, dec("10.0")),
        make_suspended_bar(4, Some(dec("999.0"))),
        make_active_bar(5, dec("10.0")),
        make_active_bar(6, dec("11.0")),
    ];

    let analysis = analyze_trend(&bars);
    assert_eq!(analysis.active_bar_count, 5);
    assert_eq!(analysis.latest_close, Some(dec("11.0")));
    assert_eq!(analysis.ma5, WindowMetric::Valid(dec("10.2")));
    assert!(matches!(
        analysis.ma10,
        WindowMetric::Incomplete {
            expected_days: 10,
            actual_days: 5,
            ..
        }
    ));
    assert!(matches!(
        analysis.ma20,
        WindowMetric::Incomplete {
            expected_days: 20,
            actual_days: 5,
            ..
        }
    ));
    assert!(matches!(
        analysis.ma60,
        WindowMetric::Incomplete {
            expected_days: 60,
            actual_days: 5,
            ..
        }
    ));
    assert_eq!(analysis.bias_ma5, WindowMetric::Valid(dec("7.8431")));
    assert_eq!(
        analysis.bias_safety,
        WindowMetric::Valid(BiasSafety::ChaseDanger)
    );
    assert!(matches!(
        analysis.trend_status,
        WindowMetric::Incomplete {
            expected_days: 20,
            actual_days: 5,
            ..
        }
    ));
}

#[test]
fn bias_safety_thresholds_and_all_seven_trend_states() {
    // BiasSafety boundaries: <= 2% OptimalDip, (2%, 5%] Acceptable, > 5% ChaseDanger
    assert_eq!(BiasSafety::classify(dec("-3.5000")), BiasSafety::OptimalDip);
    assert_eq!(BiasSafety::classify(dec("2.0000")), BiasSafety::OptimalDip);
    assert_eq!(BiasSafety::classify(dec("2.0001")), BiasSafety::Acceptable);
    assert_eq!(BiasSafety::classify(dec("5.0000")), BiasSafety::Acceptable);
    assert_eq!(BiasSafety::classify(dec("5.0001")), BiasSafety::ChaseDanger);

    // 1. StrongBull: MA5 > MA10 > MA20, close > MA5, spread expanding
    assert_eq!(
        classify_trend_status(
            dec("15.0"),
            dec("14.0"),
            dec("12.0"),
            dec("10.0"),
            Some(dec("9.0")),
            Some((dec("13.5"), dec("12.0"))),
        ),
        TrendStatus::StrongBull
    );
    // 2. Bull: MA5 > MA10 > MA20, close pulled back below MA5 (healthy dip)
    assert_eq!(
        classify_trend_status(
            dec("13.8"),
            dec("14.0"),
            dec("12.0"),
            dec("10.0"),
            None,
            Some((dec("14.2"), dec("12.0"))),
        ),
        TrendStatus::Bull
    );
    // 3. WeakBull: short-term bullish turn (MA5 > MA10, close > MA20, MA10 <= MA20)
    assert_eq!(
        classify_trend_status(
            dec("10.8"),
            dec("10.4"),
            dec("10.1"),
            dec("10.5"),
            None,
            None,
        ),
        TrendStatus::WeakBull
    );
    // 4. Consolidation: flat / intertwined moving averages
    assert_eq!(
        classify_trend_status(
            dec("10.0"),
            dec("10.0"),
            dec("10.0"),
            dec("10.0"),
            None,
            None,
        ),
        TrendStatus::Consolidation
    );
    // 5. WeakBear: short-term bearish breakdown (MA5 < MA10, close < MA20, MA10 >= MA20)
    assert_eq!(
        classify_trend_status(dec("9.5"), dec("9.9"), dec("10.2"), dec("10.0"), None, None,),
        TrendStatus::WeakBear
    );
    // 6. Bear: MA5 < MA10 < MA20, close bounced above MA5
    assert_eq!(
        classify_trend_status(
            dec("10.2"),
            dec("10.0"),
            dec("11.0"),
            dec("12.0"),
            None,
            Some((dec("9.8"), dec("11.0"))),
        ),
        TrendStatus::Bear
    );
    // 7. StrongBear: MA5 < MA10 < MA20, close < MA5, bearish spread expanding
    assert_eq!(
        classify_trend_status(
            dec("9.0"),
            dec("10.0"),
            dec("11.5"),
            dec("13.0"),
            Some(dec("14.0")),
            Some((dec("10.2"), dec("11.5"))),
        ),
        TrendStatus::StrongBear
    );
}

#[test]
fn full_60_bar_uptrend_produces_strong_bull_and_all_valid_windows() {
    let bars: Vec<ValidatedBar> = (0..65)
        .map(|i| make_active_bar(i, dec("10.00") + Decimal::from(i) * dec("0.20")))
        .collect();
    let analysis = analyze_trend(&bars);
    assert_eq!(analysis.active_bar_count, 65);
    assert!(analysis.ma5.is_valid());
    assert!(analysis.ma10.is_valid());
    assert!(analysis.ma20.is_valid());
    assert!(analysis.ma60.is_valid());
    assert!(analysis.bias_ma5.is_valid());
    assert!(analysis.bias_ma10.is_valid());
    assert!(analysis.bias_ma20.is_valid());
    assert_eq!(
        analysis.trend_status,
        WindowMetric::Valid(TrendStatus::StrongBull)
    );
    assert_eq!(
        analysis.bias_safety,
        WindowMetric::Valid(BiasSafety::OptimalDip)
    );
}
