use std::str::FromStr;

use chrono::{Duration, NaiveDate, Utc};
use dsa_ta_engine::{
    analyze_security, classify_instrument_type, AnalysisSnapshot, InstrumentType, RiskVeto,
    SignalVerdict, TaEngineConfig, CHASE_HIGH_BIAS5_REASON,
};
use dsa_validator::{
    AmountYuan, BarStatus, BarSufficiency, CompletenessLevel, CorporateActionFlag,
    DataQualityReport, Pct, SecurityValidationBundle, Shares, ValidatedBar, ValidatedEtfMetrics,
    ValidatedIndexValuation, WindowMetric,
};
use pretty_assertions::assert_eq;
use rust_decimal::Decimal;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

fn active_bar(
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

fn make_bundle(
    code: &str,
    bars: Vec<ValidatedBar>,
    etf_metrics: Option<ValidatedEtfMetrics>,
    index_valuation: Option<ValidatedIndexValuation>,
) -> SecurityValidationBundle {
    let active_bars = bars.iter().filter(|b| b.is_active()).count();
    let suspended_bars = bars.len() - active_bars;
    SecurityValidationBundle {
        code: code.to_owned(),
        report: DataQualityReport {
            code: code.to_owned(),
            source: Some("EfinanceFetcher".to_owned()),
            upstream_commit: Some("603c6efd8cca3cac45d2a52d2522779000ec1b10".to_owned()),
            fetched_at: Utc::now(),
            completeness: CompletenessLevel::Complete,
            sufficiency: BarSufficiency::from_active_bar_count(active_bars),
            total_bars: bars.len(),
            active_bars,
            suspended_bars,
            missing_fields: vec![],
            corporate_action_flags: vec![],
            issues: vec![],
        },
        bars,
        realtime_quote: None,
        capital_flow: None,
        etf_metrics,
        index_valuation,
    }
}

// ======================================================================
// 1. Degraded Pro-Rata Scoring on Incomplete History
// ======================================================================

#[test]
fn scorer_pro_rates_available_dimensions_and_lists_degraded_dimensions() {
    // Only 10 active bars -> bias_safety (20), volume (15), rsi (10) are valid (max=45);
    // trend (30), macd (15), box_support (10) are Incomplete!
    let mut bars: Vec<ValidatedBar> = (0..9)
        .map(|i| {
            let c = dec("10.00") + Decimal::from(i) * dec("0.10");
            active_bar(
                i,
                c,
                c + dec("0.05"),
                c - dec("0.05"),
                c,
                100_000,
                Some(dec("1.0")),
            )
        })
        .collect();
    // Day 10: mild shrink-volume pullback holding above MA10 -> ShrinkPullback (15), OptimalDip (20)
    bars.push(active_bar(
        9,
        dec("10.80"),
        dec("10.80"),
        dec("10.72"),
        dec("10.74"),
        60_000,
        Some(dec("-0.56")),
    ));

    let bundle = make_bundle("600519", bars, None, None);
    let snap = analyze_security(&bundle, &TaEngineConfig::default());

    assert_eq!(snap.instrument_type, InstrumentType::Stock);
    assert!(snap.etf_allocation.is_none());
    assert_eq!(snap.score.available_max_score, 45);
    assert_eq!(
        snap.score.degraded_dimensions,
        vec![
            "trend".to_owned(),
            "macd".to_owned(),
            "box_support".to_owned()
        ]
    );
    assert!(snap.score.trend.is_none());
    assert!(snap.score.macd.is_none());
    assert!(snap.score.box_support.is_none());
    assert!(snap.score.bias_safety.is_some());
    assert!(snap.score.volume.is_some());
    assert!(snap.score.rsi.is_some());
    // Pro-rated score matches round(raw_score * 100 / 45)
    let expected = ((Decimal::from(snap.score.raw_score) * Decimal::from(100)) / Decimal::from(45))
        .round_dp(0);
    assert_eq!(Decimal::from(snap.score.total_score), expected);
}

// ======================================================================
// 2. Hard Veto A: ChaseHighBias5 (bias_ma5 > 5.0% -> Wait with Chinese reason)
// ======================================================================

#[test]
fn chase_high_bias5_veto_suppresses_buy_to_wait_with_required_chinese_reason() {
    // Build a 35-day steady bullish uptrend with a sudden +10% spike on the final bar ->
    // StrongBull + HeavyBreakout + MACD BullishContinuation, but bias_ma5 > 5%!
    let mut bars: Vec<ValidatedBar> = (0..34)
        .map(|i| {
            let c = dec("10.00") + Decimal::from(i) * dec("0.10");
            active_bar(
                i,
                c - dec("0.05"),
                c + dec("0.08"),
                c - dec("0.08"),
                c,
                100_000,
                Some(dec("0.8")),
            )
        })
        .collect();
    // Final day spikes from 13.30 to 14.70 (+10.5% -> bias_ma5 ~ +9.3% > 5.0%)
    bars.push(active_bar(
        34,
        dec("13.40"),
        dec("14.75"),
        dec("13.35"),
        dec("14.70"),
        220_000,
        Some(dec("10.53")),
    ));

    let bundle = make_bundle("600519", bars, None, None);
    let snap = analyze_security(&bundle, &TaEngineConfig::default());

    let bias5 = *snap.trend.bias_ma5.as_value().expect("valid bias_ma5");
    assert!(bias5 > dec("5"), "expected bias_ma5 > 5%, got {bias5}");

    // Must contain ChaseHighBias5 with exact required Chinese reason
    assert!(snap.risk_vetoes.iter().any(|v| matches!(
        v,
        RiskVeto::ChaseHighBias5 { reason, .. } if reason == CHASE_HIGH_BIAS5_REASON
    )));
    // Verdict must NEVER be Buy or StrongBuy when bias_ma5 > 5%
    assert!(!matches!(
        snap.final_verdict,
        SignalVerdict::Buy | SignalVerdict::StrongBuy
    ));
    assert_eq!(snap.final_verdict, SignalVerdict::Wait);
}

// ======================================================================
// 3. Hard Veto B: BoxBreakdownStopLoss (close > 5% below prior 20d box low)
// ======================================================================

#[test]
fn box_breakdown_stop_loss_forces_sell_or_strong_sell() {
    // 25 active bars oscillating cleanly inside [10.00, 11.00]
    let mut bars: Vec<ValidatedBar> = (0..25)
        .map(|i| {
            let c = if i % 2 == 0 {
                dec("10.40")
            } else {
                dec("10.60")
            };
            active_bar(
                i,
                dec("10.50"),
                dec("11.00"),
                dec("10.00"),
                c,
                100_000,
                Some(dec("0.1")),
            )
        })
        .collect();
    // Day 26 breaks sharply down to 9.30 -> 7.0% below prior day's 20d box floor (10.00), > 5.0%
    bars.push(active_bar(
        25,
        dec("10.20"),
        dec("10.25"),
        dec("9.25"),
        dec("9.30"),
        260_000,
        Some(dec("-10.58")),
    ));

    let bundle = make_bundle("600519", bars, None, None);
    let snap = analyze_security(&bundle, &TaEngineConfig::default());

    assert_eq!(
        snap.stop_levels.prior_donchian_low_20,
        WindowMetric::Valid(dec("10.00"))
    );
    assert!(snap.risk_vetoes.iter().any(|v| matches!(
        v,
        RiskVeto::BoxBreakdownStopLoss {
            prior_donchian_low_20,
            drop_below_low_pct,
            ..
        } if *prior_donchian_low_20 == dec("10.00") && *drop_below_low_pct == dec("7.0000")
    )));
    assert!(matches!(
        snap.final_verdict,
        SignalVerdict::Sell | SignalVerdict::StrongSell
    ));
}

// ======================================================================
// 4. Instrument Type Classification & ETF Phased Allocation State Machine
// ======================================================================

#[test]
fn etf_allocation_state_machine_handles_broad_base_vs_high_beta_undervalued_and_premium_veto() {
    // Auto-detection prefix rules
    assert_eq!(
        classify_instrument_type("600519", None),
        InstrumentType::Stock
    );
    assert_eq!(
        classify_instrument_type("510300", None),
        InstrumentType::BroadBaseEtf
    );
    assert_eq!(
        classify_instrument_type("SH563360", None),
        InstrumentType::BroadBaseEtf
    );
    assert_eq!(
        classify_instrument_type("159915", None),
        InstrumentType::HighBetaStarChiNextEtf
    );
    assert_eq!(
        classify_instrument_type("588000", None),
        InstrumentType::HighBetaStarChiNextEtf
    );
    assert_eq!(
        classify_instrument_type("589000", None),
        InstrumentType::HighBetaStarChiNextEtf
    );
    assert_eq!(
        classify_instrument_type("600519", Some(InstrumentType::BroadBaseEtf)),
        InstrumentType::BroadBaseEtf
    );

    // Case A: Broad-base ETF 563360 (thresholds 4% / 8% / 12%)
    // 60 active bars: peak close = 1.0000, latest close = 0.9100 -> drawdown = 9.0000% (Batch 1 & 2 triggered!)
    let mut bars_563360 = Vec::new();
    for i in 0..60_i64 {
        let close = if i == 10 {
            dec("1.0000")
        } else if i == 59 {
            dec("0.9100")
        } else {
            dec("0.9500")
        };
        bars_563360.push(active_bar(
            i,
            close,
            close + dec("0.01"),
            close - dec("0.01"),
            close,
            50_000_000,
            Some(Decimal::ZERO),
        ));
    }

    let etf_metrics = ValidatedEtfMetrics {
        code: "563360".to_owned(),
        name: Some("中证A500ETF".to_owned()),
        price: dec("0.9100"),
        iopv: Some(dec("0.8988")),
        premium_discount_rate: Some(Pct::new(dec("1.25"))), // > 0.8% -> triggers high_premium_veto!
        latest_shares: Some(dec("14000000000")),
        total_mv: None,
        circ_mv: None,
        volume: Some(Shares::new(50_000_000)),
        amount: None,
        recent_share_changes: vec![],
    };
    let index_val = ValidatedIndexValuation {
        code: "000510".to_owned(),
        name: Some("中证A500".to_owned()),
        trade_date: Some("2026-12-03".to_owned()),
        pe_ttm: Some(dec("11.8")),
        pe_static: Some(dec("11.5")),
        pe_percentile: Some(Pct::new(dec("22.5"))), // < 30% -> undervalued_bonus!
        pb: Some(dec("1.35")),
        pb_percentile: Some(Pct::new(dec("25.0"))),
        sample_count: Some(2500),
        margin_balance: None,
    };

    let bundle_563360 = make_bundle("563360", bars_563360, Some(etf_metrics), Some(index_val));
    let snap_563360 = analyze_security(&bundle_563360, &TaEngineConfig::default());

    let plan = snap_563360
        .etf_allocation
        .as_ref()
        .expect("ETF allocation plan must be present");
    assert_eq!(plan.instrument_type, InstrumentType::BroadBaseEtf);
    assert_eq!(plan.thresholds_pct, [dec("4"), dec("8"), dec("12")]);
    assert_eq!(plan.high_60d_close, WindowMetric::Valid(dec("1.0000")));
    assert_eq!(
        plan.drawdown_from_60d_high_pct,
        WindowMetric::Valid(dec("9.0000"))
    );
    assert!(plan.batch_1_triggered);
    assert!(plan.batch_2_triggered);
    assert!(!plan.batch_3_triggered);
    assert_eq!(plan.triggered_batch_stage, 2);
    assert!(plan.undervalued_bonus);
    assert!(plan.high_premium_veto);
    assert!(snap_563360
        .risk_vetoes
        .iter()
        .any(|v| matches!(v, RiskVeto::HighEtfPremium { .. })));

    // Case B: High-beta STAR/ChiNext ETF 588000 (thresholds 8% / 14% / 20%)
    // 60 active bars: peak close = 2.0000, latest close = 1.5800 -> drawdown = 21.0000% (all 3 batches triggered!)
    let mut bars_588000 = Vec::new();
    for i in 0..60_i64 {
        let close = if i == 5 {
            dec("2.0000")
        } else if i == 59 {
            dec("1.5800")
        } else {
            dec("1.8000")
        };
        bars_588000.push(active_bar(
            i,
            close,
            close + dec("0.02"),
            close - dec("0.02"),
            close,
            80_000_000,
            Some(Decimal::ZERO),
        ));
    }
    let bundle_588000 = make_bundle("588000", bars_588000, None, None);
    let snap_588000 = analyze_security(&bundle_588000, &TaEngineConfig::default());
    let plan_588 = snap_588000
        .etf_allocation
        .as_ref()
        .expect("588000 ETF plan");
    assert_eq!(
        plan_588.instrument_type,
        InstrumentType::HighBetaStarChiNextEtf
    );
    assert_eq!(plan_588.thresholds_pct, [dec("8"), dec("14"), dec("20")]);
    assert_eq!(
        plan_588.drawdown_from_60d_high_pct,
        WindowMetric::Valid(dec("21.0000"))
    );
    assert!(plan_588.batch_1_triggered);
    assert!(plan_588.batch_2_triggered);
    assert!(plan_588.batch_3_triggered);
    assert_eq!(plan_588.triggered_batch_stage, 3);
    assert!(!plan_588.high_premium_veto);

    // Full JSON round-trip check for downstream Agent/MCP consumption
    let json = serde_json::to_string_pretty(&snap_563360).expect("serialize AnalysisSnapshot");
    assert!(!json.contains("NaN") && !json.contains("Infinity"));
    let roundtrip: AnalysisSnapshot =
        serde_json::from_str(&json).expect("deserialize AnalysisSnapshot");
    assert_eq!(roundtrip, snap_563360);
}
