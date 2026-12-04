//! Cross-language Python Pandas vs Rust golden parity tests and discipline regressions.

use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use chrono::{Duration, NaiveDate, Utc};
use dsa_ta_engine::{
    analyze_security, InstrumentType, MacdSignal, RiskVeto, SignalVerdict, TaEngineConfig,
    TrendStatus, CHASE_HIGH_BIAS5_REASON,
};
use dsa_validator::{
    AmountYuan, BarStatus, BarSufficiency, CompletenessLevel, CorporateActionFlag,
    DataQualityReport, Pct, RawApiResponse, RawDailyBarsData, RawSecurityBundleInput,
    SecurityValidationBundle, Shares, ValidatedBar, ValidatedEtfMetrics, WindowMetric,
};
use pretty_assertions::assert_eq;
use rust_decimal::Decimal;
use serde::Deserialize;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

#[derive(Debug, Deserialize)]
struct GoldenCheckpoint {
    label: String,
    bar_count: usize,
    active_bar_count: usize,
    ma5: Option<Decimal>,
    ma10: Option<Decimal>,
    ma20: Option<Decimal>,
    ma60: Option<Decimal>,
    bias_ma5: Option<Decimal>,
    dif: Option<Decimal>,
    dea: Option<Decimal>,
    macd_bar: Option<Decimal>,
    rsi6: Option<Decimal>,
    rsi12: Option<Decimal>,
    rsi24: Option<Decimal>,
    boll_upper: Option<Decimal>,
    boll_middle: Option<Decimal>,
    boll_lower: Option<Decimal>,
    atr14: Option<Decimal>,
}

#[derive(Debug, Deserialize)]
struct GoldenVectorsFile {
    envelope: RawApiResponse<RawDailyBarsData>,
    checkpoints: Vec<GoldenCheckpoint>,
}

fn assert_metric_parity(
    label: &str,
    name: &str,
    actual: &WindowMetric<Decimal>,
    expected: Option<Decimal>,
) {
    let tolerance = Decimal::new(1, 4); // 0.0001
    match expected {
        None => assert!(
            matches!(actual, WindowMetric::Incomplete { .. }),
            "[{label}] {name}: expected WindowMetric::Incomplete, got {actual:?}"
        ),
        Some(exp) => {
            let val = actual.as_value().unwrap_or_else(|| {
                panic!("[{label}] {name}: expected Valid({exp}), got {actual:?}")
            });
            let diff = (*val - exp).abs();
            assert!(
                diff < tolerance,
                "[{label}] {name} parity drift >= 0.0001: rust={val}, python={exp}, diff={diff}"
            );
        }
    }
}

fn assert_decimal_parity(label: &str, name: &str, actual: Decimal, expected: Decimal) {
    let tolerance = Decimal::new(1, 4); // 0.0001
    let diff = (actual - expected).abs();
    assert!(
        diff < tolerance,
        "[{label}] {name} parity drift >= 0.0001: rust={actual}, python={expected}, diff={diff}"
    );
}

// ======================================================================
// 1. Python Pandas vs Rust Golden Vector Parity (< 0.0001 across all checkpoints)
// ======================================================================

#[test]
fn golden_vectors_pandas_vs_rust_parity_within_0_0001() {
    let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("golden_vectors.json");
    let raw_json = fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", fixture_path.display()));
    let golden: GoldenVectorsFile =
        serde_json::from_str(&raw_json).expect("valid golden_vectors.json");

    let all_bars = &golden.envelope.data.as_ref().expect("envelope data").bars;
    assert_eq!(all_bars.len(), 120);
    assert_eq!(golden.checkpoints.len(), 3);

    let config = TaEngineConfig::default();

    for cp in &golden.checkpoints {
        let mut sliced_envelope = golden.envelope.clone();
        let sliced_bars = all_bars[..cp.bar_count].to_vec();
        if let Some(data) = sliced_envelope.data.as_mut() {
            data.count = sliced_bars.len();
            data.bars = sliced_bars;
        }

        // Full end-to-end pipeline: dsa-validator -> dsa-ta-engine
        let bundle = SecurityValidationBundle::validate(RawSecurityBundleInput {
            daily_bars: &sliced_envelope,
            realtime_quote: None,
            capital_flow: None,
            etf_metrics: None,
            index_valuation: None,
        })
        .unwrap_or_else(|e| panic!("[{}] validator failed: {e}", cp.label));

        let snap = analyze_security(&bundle, &config);

        assert_eq!(
            snap.trend.active_bar_count, cp.active_bar_count,
            "[{}] active bar count mismatch (suspended filtering)",
            cp.label
        );

        // Moving averages & Bias5
        assert_metric_parity(&cp.label, "ma5", &snap.trend.ma5, cp.ma5);
        assert_metric_parity(&cp.label, "ma10", &snap.trend.ma10, cp.ma10);
        assert_metric_parity(&cp.label, "ma20", &snap.trend.ma20, cp.ma20);
        assert_metric_parity(&cp.label, "ma60", &snap.trend.ma60, cp.ma60);
        assert_metric_parity(&cp.label, "bias_ma5", &snap.trend.bias_ma5, cp.bias_ma5);

        // MACD(12, 26, 9) with A-share bar = (dif - dea) * 2
        let macd = snap
            .momentum
            .macd
            .as_value()
            .unwrap_or_else(|| panic!("[{}] expected valid MACD", cp.label));
        assert_decimal_parity(&cp.label, "dif", macd.dif, cp.dif.expect("golden dif"));
        assert_decimal_parity(&cp.label, "dea", macd.dea, cp.dea.expect("golden dea"));
        assert_decimal_parity(
            &cp.label,
            "macd_bar",
            macd.macd_bar,
            cp.macd_bar.expect("golden macd_bar"),
        );

        // Wilder RSI(6, 12, 24)
        assert_metric_parity(&cp.label, "rsi6", &snap.momentum.rsi6, cp.rsi6);
        assert_metric_parity(&cp.label, "rsi12", &snap.momentum.rsi12, cp.rsi12);
        assert_metric_parity(&cp.label, "rsi24", &snap.momentum.rsi24, cp.rsi24);

        // BOLL(20, 2) with sample std dev (ddof=1)
        let boll = snap
            .volatility
            .bollinger
            .as_value()
            .unwrap_or_else(|| panic!("[{}] expected valid BOLL", cp.label));
        assert_decimal_parity(
            &cp.label,
            "boll_upper",
            boll.upper,
            cp.boll_upper.expect("golden boll_upper"),
        );
        assert_decimal_parity(
            &cp.label,
            "boll_middle",
            boll.middle,
            cp.boll_middle.expect("golden boll_middle"),
        );
        assert_decimal_parity(
            &cp.label,
            "boll_lower",
            boll.lower,
            cp.boll_lower.expect("golden boll_lower"),
        );

        // ATR(14)
        assert_metric_parity(&cp.label, "atr14", &snap.volatility.atr14, cp.atr14);
    }
}

// ======================================================================
// 2. Discipline Regression: bias_ma5 = 6.2% Suppresses Bullish Golden Cross to Wait
// ======================================================================

fn make_active_bar(day: i64, close: Decimal, vol: u64, pct_chg: Option<Decimal>) -> ValidatedBar {
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    ValidatedBar {
        date: start + Duration::days(day),
        open: Some(close - dec("0.02")),
        high: Some(close + dec("0.05")),
        low: Some(close - dec("0.05")),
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
) -> SecurityValidationBundle {
    let active_bars = bars.iter().filter(|b| b.is_active()).count();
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
            suspended_bars: bars.len() - active_bars,
            missing_fields: vec![],
            corporate_action_flags: vec![],
            issues: vec![],
        },
        bars,
        realtime_quote: None,
        capital_flow: None,
        etf_metrics,
        index_valuation: None,
    }
}

#[test]
fn discipline_bias_ma5_6_2_pct_vetoes_bullish_macd_golden_cross_to_wait() {
    // 1. Steady uptrend (days 0..28): 7.00 -> 10.10 so MA5 > MA10 > MA20 and MACD > 0
    // 2. Mild 7-day consolidation dip (days 28..35) ending with 4 closes summing to 39.38
    //    so DIF briefly slips below DEA while both stay positive
    // 3. Final day (day 35) surges to 10.62 on heavy volume ->
    //    MA5 = (39.38 + 10.62) / 5 = 10.00, bias_ma5 = (10.62 - 10.00) / 10.00 * 100 = 6.2000% EXACTLY!
    let mut closes: Vec<Decimal> = Vec::new();
    for i in 0..28_i64 {
        closes.push(dec("7.00") + Decimal::from(i) * dec("0.11"));
    }
    // Gentle 4-day pullback summing to 39.38: 9.84 + 9.84 + 9.85 + 9.85 = 39.38
    // DIF dips cleanly below DEA (both > 0) while MA5 > MA10 > MA20 stays bullish
    closes.extend([
        dec("9.84"),
        dec("9.84"),
        dec("9.85"),
        dec("9.85"),
        // Final breakout close: 10.62 -> exact bias_ma5 = 6.2000% + MACD GoldenCrossAboveZero
        dec("10.62"),
    ]);

    let mut bars = Vec::with_capacity(closes.len());
    for (idx, &c) in closes.iter().enumerate() {
        let vol = if idx == closes.len() - 1 {
            250_000
        } else {
            100_000
        };
        let pct = if idx == 0 {
            Some(Decimal::ZERO)
        } else {
            let prev = closes[idx - 1];
            Some((((c - prev) / prev) * Decimal::from(100)).round_dp(2))
        };
        let mut bar = make_active_bar(idx as i64, c, vol, pct);
        // Earlier intraday spike wick inside the 20-day box puts current breakout in lower-middle box
        if idx == 18 {
            bar.high = Some(dec("12.50"));
        }
        bars.push(bar);
    }

    let bundle = make_bundle("600519", bars, None);
    let snap = analyze_security(&bundle, &TaEngineConfig::default());

    // Confirm exact 6.2000% bias_ma5, bullish trend, AND MACD Golden Cross above zero
    assert_eq!(snap.trend.bias_ma5, WindowMetric::Valid(dec("6.2000")));
    assert!(matches!(
        snap.trend.trend_status,
        WindowMetric::Valid(TrendStatus::StrongBull | TrendStatus::Bull)
    ));
    let macd = snap.momentum.macd.as_value().expect("valid MACD");
    assert_eq!(macd.signal, MacdSignal::GoldenCrossAboveZero);

    // Raw score without bias chase veto would be Buy/StrongBuy, but ChaseHighBias5 MUST suppress to Wait!
    assert!(
        matches!(
            snap.raw_verdict,
            SignalVerdict::Buy | SignalVerdict::StrongBuy
        ),
        "expected bullish raw_verdict before veto, got {:?} (score={:?})",
        snap.raw_verdict,
        snap.score
    );
    assert_eq!(snap.final_verdict, SignalVerdict::Wait);
    assert!(snap.risk_vetoes.iter().any(|v| matches!(
        v,
        RiskVeto::ChaseHighBias5 { bias_ma5_pct, reason }
            if *bias_ma5_pct == dec("6.2000") && reason == CHASE_HIGH_BIAS5_REASON
    )));
}

// ======================================================================
// 3. Discipline Regression: 159915 ChiNext ETF 9.5% Drawdown Batch 1 & 1.2% High Premium Veto
// ======================================================================

#[test]
fn discipline_159915_chinext_etf_9_5_pct_drawdown_triggers_batch_1_and_high_premium_veto() {
    // 60 active bars for 159915 (创业板ETF): 60-day peak = 2.0000, latest close = 1.8100 -> drawdown = 9.5000%
    let mut bars = Vec::with_capacity(60);
    for i in 0..60_i64 {
        let close = if i == 12 {
            dec("2.0000")
        } else if i == 59 {
            dec("1.8100")
        } else {
            dec("1.9000")
        };
        bars.push(make_active_bar(i, close, 40_000_000, Some(Decimal::ZERO)));
    }

    // Subcase A: 0.1% intraday premium (<= 0.8%) -> Batch 1 triggered (8% <= 9.5% < 14%), no premium veto
    let low_premium_etf = ValidatedEtfMetrics {
        code: "159915".to_owned(),
        name: Some("创业板ETF".to_owned()),
        price: dec("1.8100"),
        iopv: Some(dec("1.8082")),
        premium_discount_rate: Some(Pct::new(dec("0.10"))),
        latest_shares: Some(dec("20000000000")),
        total_mv: None,
        circ_mv: None,
        volume: Some(Shares::new(40_000_000)),
        amount: None,
        recent_share_changes: vec![],
    };
    let bundle_ok = make_bundle("159915", bars.clone(), Some(low_premium_etf));
    let snap_ok = analyze_security(&bundle_ok, &TaEngineConfig::default());

    assert_eq!(
        snap_ok.instrument_type,
        InstrumentType::HighBetaStarChiNextEtf
    );
    let plan_ok = snap_ok.etf_allocation.as_ref().expect("159915 ETF plan");
    assert_eq!(plan_ok.thresholds_pct, [dec("8"), dec("14"), dec("20")]);
    assert_eq!(
        plan_ok.drawdown_from_60d_high_pct,
        WindowMetric::Valid(dec("9.5000"))
    );
    assert!(plan_ok.batch_1_triggered);
    assert!(!plan_ok.batch_2_triggered);
    assert!(!plan_ok.batch_3_triggered);
    assert_eq!(plan_ok.triggered_batch_stage, 1);
    assert!(!plan_ok.high_premium_veto);
    assert!(!snap_ok
        .risk_vetoes
        .iter()
        .any(|v| matches!(v, RiskVeto::HighEtfPremium { .. })));

    // Subcase B: 1.2% intraday premium (> 0.8%) -> high_premium_veto MUST fire!
    let high_premium_etf = ValidatedEtfMetrics {
        code: "159915".to_owned(),
        name: Some("创业板ETF".to_owned()),
        price: dec("1.8100"),
        iopv: Some(dec("1.7885")),
        premium_discount_rate: Some(Pct::new(dec("1.20"))),
        latest_shares: Some(dec("20000000000")),
        total_mv: None,
        circ_mv: None,
        volume: Some(Shares::new(40_000_000)),
        amount: None,
        recent_share_changes: vec![],
    };
    let bundle_hi = make_bundle("159915", bars, Some(high_premium_etf));
    let snap_hi = analyze_security(&bundle_hi, &TaEngineConfig::default());

    let plan_hi = snap_hi.etf_allocation.as_ref().expect("159915 ETF plan");
    assert!(plan_hi.batch_1_triggered);
    assert!(plan_hi.high_premium_veto);
    assert!(plan_hi.high_premium_veto_reason.is_some());
    assert!(snap_hi.risk_vetoes.iter().any(|v| matches!(
        v,
        RiskVeto::HighEtfPremium {
            premium_discount_rate_pct,
            ..
        } if *premium_discount_rate_pct == dec("1.20")
    )));
}
