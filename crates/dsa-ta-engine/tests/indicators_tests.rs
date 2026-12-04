use std::str::FromStr;

use chrono::{Duration, NaiveDate};
use dsa_ta_engine::{
    analyze_momentum, analyze_volatility, analyze_volume, classify_macd_signal,
    classify_volume_pattern, MacdSignal, RsiZone, VolumePattern,
};
use dsa_validator::{
    AmountYuan, BarStatus, CorporateActionFlag, Pct, Shares, ValidatedBar, WindowMetric,
};
use pretty_assertions::assert_eq;
use rust_decimal::Decimal;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

fn bar_ohlcv(
    day: i64,
    open: Decimal,
    high: Decimal,
    low: Decimal,
    close: Decimal,
    vol: u64,
    pct_chg: Option<Decimal>,
) -> ValidatedBar {
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    ValidatedBar {
        date: start + Duration::days(day),
        open: Some(open),
        high: Some(high),
        low: Some(low),
        close: Some(close),
        volume: Shares::new(vol),
        amount: Some(AmountYuan::new(close * Decimal::from(vol))),
        pct_chg: pct_chg.map(Pct::new),
        status: BarStatus::Active,
        corporate_action: CorporateActionFlag::None,
    }
}

fn suspended(day: i64) -> ValidatedBar {
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    ValidatedBar {
        date: start + Duration::days(day),
        open: None,
        high: None,
        low: None,
        close: None,
        volume: Shares::ZERO,
        amount: None,
        pct_chg: None,
        status: BarStatus::Suspended,
        corporate_action: CorporateActionFlag::None,
    }
}

// ======================================================================
// 1. Exact Pandas & A-Share Formula Parity + Suspended Bar Immunity
// ======================================================================

#[test]
fn macd_rsi_boll_match_pandas_golden_values_and_ignore_suspended_days() {
    let closes_str = [
        "10.00", "10.20", "10.10", "10.35", "10.50", "10.40", "10.65", "10.80", "10.70", "10.95",
        "11.10", "11.00", "11.25", "11.50", "11.35", "11.60", "11.80", "11.75", "12.00", "12.20",
        "12.10", "12.40", "12.60", "12.50", "12.80", "13.00", "12.90", "13.20", "13.40", "13.50",
    ];

    let mut bars: Vec<ValidatedBar> = Vec::new();
    let mut day_cursor = 0_i64;
    for (idx, c_str) in closes_str.iter().enumerate() {
        let c = dec(c_str);
        bars.push(bar_ohlcv(
            day_cursor,
            c - dec("0.05"),
            c + dec("0.20"),
            c - dec("0.15"),
            c,
            100_000,
            None,
        ));
        day_cursor += 1;
        // Inject suspended zero-volume bars at idx 5 and 18 — must NOT distort any indicator!
        if idx == 5 || idx == 18 {
            bars.push(suspended(day_cursor));
            day_cursor += 1;
        }
    }

    let mom = analyze_momentum(&bars);
    assert_eq!(mom.active_bar_count, 30);

    // MACD(12, 26, 9) exact parity with Pandas (bar = (dif - dea) * 2)
    let macd = mom.macd.as_value().expect("valid MACD");
    assert_eq!(macd.dif, dec("0.701050"));
    assert_eq!(macd.dea, dec("0.610313"));
    assert_eq!(macd.macd_bar, dec("0.181475"));
    assert_eq!(macd.signal, MacdSignal::BullishContinuation);

    // Wilder RSI(6, 12, 24) exact parity with Tonghuashun SMA(X, N, 1) / Pandas ewm(alpha=1/N)
    assert_eq!(mom.rsi6, WindowMetric::Valid(dec("87.9197")));
    assert_eq!(mom.rsi12, WindowMetric::Valid(dec("86.6846")));
    assert_eq!(mom.rsi24, WindowMetric::Valid(dec("89.0425")));
    assert_eq!(mom.rsi_zone, WindowMetric::Valid(RsiZone::Overbought));

    // BOLL(20, 2) with ddof=1 exact parity with Pandas
    let vol = analyze_volatility(&bars);
    assert_eq!(vol.active_bar_count, 30);
    let boll = vol.bollinger.as_value().expect("valid BOLL");
    assert_eq!(boll.middle, dec("12.197500"));
    assert_eq!(boll.std_dev, dec("0.776204"));
    assert_eq!(boll.upper, dec("13.749908"));
    assert_eq!(boll.lower, dec("10.645092"));
    assert_eq!(boll.bandwidth_pct, dec("25.4545"));
    assert_eq!(boll.percent_b, Some(dec("0.9195")));

    // Donchian 20-day box + objective stops
    let box20 = vol.donchian_box.as_value().expect("valid Donchian box");
    // Trailing 20 bars: closes[10..30] -> min close=11.00 (low=10.85), max close=13.50 (high=13.70)
    assert_eq!(box20.donchian_high_20, dec("13.70"));
    assert_eq!(box20.donchian_low_20, dec("10.85"));
    assert_eq!(box20.box_breakdown_stop, dec("10.3075")); // 10.85 * 0.95
    assert_eq!(box20.box_position_pct, Some(dec("92.9825"))); // (13.50 - 10.85) / 2.85 * 100

    let atr14 = *vol.atr14.as_value().expect("valid ATR14");
    assert!(atr14 > Decimal::ZERO);
    let atr_stop = *vol.atr_trailing_stop.as_value().expect("valid ATR stop");
    assert_eq!(atr_stop, (dec("13.50") - Decimal::TWO * atr14).round_dp(4));
}

// ======================================================================
// 2. All MACD Signal & RSI Zone Classifications
// ======================================================================

#[test]
fn macd_signals_and_rsi_zones_cover_all_variants() {
    assert_eq!(
        classify_macd_signal(dec("0.10"), dec("0.15"), dec("0.20"), dec("0.16")),
        MacdSignal::GoldenCrossAboveZero
    );
    assert_eq!(
        classify_macd_signal(dec("-0.20"), dec("-0.15"), dec("-0.10"), dec("-0.14")),
        MacdSignal::GoldenCrossBelowZero
    );
    assert_eq!(
        classify_macd_signal(dec("-0.05"), dec("-0.10"), dec("0.05"), dec("-0.02")),
        MacdSignal::CrossAboveZero
    );
    assert_eq!(
        classify_macd_signal(dec("0.05"), dec("0.10"), dec("-0.05"), dec("0.02")),
        MacdSignal::CrossBelowZero
    );
    assert_eq!(
        classify_macd_signal(dec("0.20"), dec("0.15"), dec("0.10"), dec("0.14")),
        MacdSignal::DeathCross
    );
    assert_eq!(
        classify_macd_signal(dec("0.20"), dec("0.10"), dec("0.25"), dec("0.12")),
        MacdSignal::BullishContinuation
    );
    assert_eq!(
        classify_macd_signal(dec("-0.20"), dec("-0.10"), dec("-0.25"), dec("-0.12")),
        MacdSignal::BearishContinuation
    );
    assert_eq!(
        classify_macd_signal(Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, Decimal::ZERO),
        MacdSignal::Neutral
    );

    assert_eq!(RsiZone::classify(dec("85")), RsiZone::Overbought);
    assert_eq!(RsiZone::classify(dec("65")), RsiZone::Strong);
    assert_eq!(RsiZone::classify(dec("50")), RsiZone::Neutral);
    assert_eq!(RsiZone::classify(dec("30")), RsiZone::Weak);
    assert_eq!(RsiZone::classify(dec("15")), RsiZone::Oversold);
}

// ======================================================================
// 3. Volume Averages, Prior-5 Volume Ratio & All 5 Volume Patterns
// ======================================================================

#[test]
fn volume_analysis_computes_vma_prior5_ratio_and_all_five_patterns() {
    // 10 active bars: first 9 bars have vol=100_000 and rising closes;
    // Day 10 pulls back mildly (-1.0%) on 60_000 shares (ratio = 0.60 <= 0.80) while holding above MA10 -> ShrinkPullback!
    let mut bars: Vec<ValidatedBar> = (0..9)
        .map(|i| {
            let c = dec("10.00") + Decimal::from(i) * dec("0.20");
            bar_ohlcv(
                i,
                c,
                c + dec("0.10"),
                c - dec("0.10"),
                c,
                100_000,
                Some(dec("1.5")),
            )
        })
        .collect();
    // Day 10: close=11.48 (still above MA10 ~10.85), vol=60_000 -> ShrinkPullback
    bars.push(bar_ohlcv(
        9,
        dec("11.60"),
        dec("11.60"),
        dec("11.45"),
        dec("11.48"),
        60_000,
        Some(dec("-1.03")),
    ));

    let v = analyze_volume(&bars);
    assert_eq!(v.active_bar_count, 10);
    // vma5 = (100k*4 + 60k) / 5 = 92_000
    assert_eq!(v.vma5, WindowMetric::Valid(dec("92000.00")));
    // vma10 = (100k*9 + 60k) / 10 = 96_000
    assert_eq!(v.vma10, WindowMetric::Valid(dec("96000.00")));
    // daily_vol_ratio = 60_000 / prior_5_avg(100_000) = 0.6000
    assert_eq!(v.daily_vol_ratio, WindowMetric::Valid(dec("0.6000")));
    assert_eq!(
        v.pattern,
        WindowMetric::Valid(VolumePattern::ShrinkPullback)
    );
    assert!(v.is_positive_dip_signal);

    // Direct check of all 5 VolumePattern variants
    assert_eq!(
        classify_volume_pattern(
            dec("1.8"),
            dec("3.5"),
            dec("12.0"),
            Some(dec("11.5")),
            Some(dec("11.0")),
            Some(dec("10.5"))
        ),
        VolumePattern::HeavyBreakout
    );
    assert_eq!(
        classify_volume_pattern(
            dec("0.6"),
            dec("-1.2"),
            dec("11.4"),
            Some(dec("11.5")),
            Some(dec("11.0")),
            Some(dec("10.5"))
        ),
        VolumePattern::ShrinkPullback
    );
    assert_eq!(
        classify_volume_pattern(
            dec("2.1"),
            dec("-4.5"),
            dec("10.2"),
            Some(dec("11.0")),
            Some(dec("11.2")),
            Some(dec("11.5"))
        ),
        VolumePattern::HeavyDrop
    );
    assert_eq!(
        classify_volume_pattern(
            dec("0.7"),
            dec("-1.0"),
            dec("9.5"),
            Some(dec("10.5")),
            Some(dec("10.8")),
            Some(dec("11.0"))
        ),
        VolumePattern::ShrinkConsolidation
    );
    assert_eq!(
        classify_volume_pattern(
            dec("1.1"),
            dec("0.5"),
            dec("11.0"),
            Some(dec("10.9")),
            Some(dec("10.8")),
            Some(dec("10.5"))
        ),
        VolumePattern::Normal
    );
}

// ======================================================================
// 4. Extreme Edge Cases: Consecutive Limit-Up, Zero Volatility, Short Samples
// ======================================================================

#[test]
fn extreme_edge_cases_never_panic_or_divide_by_zero() {
    // Case A: Consecutive one-tick limit-up boards (open == high == low == close, +10% every day for 30 days)
    let mut price = dec("10.00");
    let mut limit_up_bars = Vec::new();
    for i in 0..30_i64 {
        price = (price * dec("1.10")).round_dp(2);
        limit_up_bars.push(bar_ohlcv(
            i,
            price,
            price,
            price,
            price,
            50_000,
            Some(dec("10.0")),
        ));
    }
    let mom_lu = analyze_momentum(&limit_up_bars);
    assert_eq!(mom_lu.rsi6, WindowMetric::Valid(dec("100")));
    assert_eq!(mom_lu.rsi12, WindowMetric::Valid(dec("100")));
    assert_eq!(mom_lu.rsi24, WindowMetric::Valid(dec("100")));
    assert!(mom_lu.macd.is_valid());
    let vol_lu = analyze_volatility(&limit_up_bars);
    assert!(vol_lu.atr14.as_value().is_some_and(|a| *a > Decimal::ZERO));
    assert!(vol_lu.bollinger.is_valid());
    assert!(vol_lu.donchian_box.is_valid());

    // Case B: Completely flat zero-volatility series (O=H=L=C=10.00 for 30 days)
    let flat_bars: Vec<ValidatedBar> = (0..30_i64)
        .map(|i| {
            bar_ohlcv(
                i,
                dec("10.00"),
                dec("10.00"),
                dec("10.00"),
                dec("10.00"),
                100_000,
                Some(Decimal::ZERO),
            )
        })
        .collect();
    let mom_flat = analyze_momentum(&flat_bars);
    let macd_flat = mom_flat.macd.as_value().expect("valid flat MACD");
    assert_eq!(macd_flat.dif, Decimal::ZERO);
    assert_eq!(macd_flat.dea, Decimal::ZERO);
    assert_eq!(macd_flat.macd_bar, Decimal::ZERO);
    assert_eq!(macd_flat.signal, MacdSignal::Neutral);
    assert_eq!(mom_flat.rsi6, WindowMetric::Valid(dec("50")));
    assert_eq!(mom_flat.rsi12, WindowMetric::Valid(dec("50")));
    assert_eq!(mom_flat.rsi24, WindowMetric::Valid(dec("50")));

    let vol_flat = analyze_volatility(&flat_bars);
    let boll_flat = vol_flat.bollinger.as_value().expect("valid flat BOLL");
    assert_eq!(boll_flat.std_dev, Decimal::ZERO);
    assert_eq!(boll_flat.bandwidth_pct, Decimal::ZERO);
    assert_eq!(boll_flat.percent_b, None); // zero-width band safely returns None
    assert_eq!(vol_flat.atr14, WindowMetric::Valid(Decimal::ZERO));
    assert_eq!(
        vol_flat.atr_trailing_stop,
        WindowMetric::Valid(dec("10.0000"))
    );
    let box_flat = vol_flat.donchian_box.as_value().expect("valid flat box");
    assert_eq!(box_flat.box_position_pct, None); // zero-width box safely returns None
    assert_eq!(box_flat.box_breakdown_stop, dec("9.5000"));

    // Case C: Insufficient samples (0, 5, 25 active bars) gracefully return Incomplete
    let empty: Vec<ValidatedBar> = vec![];
    assert!(!analyze_momentum(&empty).macd.is_valid());
    assert!(!analyze_volatility(&empty).bollinger.is_valid());
    assert!(!analyze_volume(&empty).vma5.is_valid());

    let bars_25 = &flat_bars[..25];
    assert!(matches!(
        analyze_momentum(bars_25).macd,
        WindowMetric::Incomplete {
            expected_days: 26,
            actual_days: 25,
            ..
        }
    ));
    assert!(analyze_momentum(bars_25).rsi24.is_valid()); // 25 bars = 24 deltas -> valid RSI(24)
    assert!(analyze_volatility(&flat_bars[..13])
        .atr14
        .as_value()
        .is_none());
    assert!(analyze_volatility(&flat_bars[..19])
        .bollinger
        .as_value()
        .is_none());
    assert!(analyze_volume(&flat_bars[..5])
        .daily_vol_ratio
        .as_value()
        .is_none());
}
