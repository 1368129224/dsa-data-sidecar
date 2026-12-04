//! Instrument classification and ETF phased-allocation state machine (`EtfAllocationPlan`).
//!
//! Strictly obeys AGENTS.md Rules #7, #8, and #11:
//! - Pure `Decimal` drawdown and valuation thresholds (zero floats).
//! - Computes 60-day high drawdown exclusively from `BarStatus::Active` bars.
//! - Applies distinct drawdown tiers for broad-base ETFs (`4% / 8% / 12%`) vs
//!   20%-limit STAR/ChiNext ETFs (`8% / 14% / 20%`).
//! - Integrates index PE percentile (`< 30%` undervalued bonus) and intraday
//!   IOPV premium (`> 0.8%` `high_premium_veto`).

use dsa_validator::{SecurityValidationBundle, WindowMetric};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::trend::active_closes;

/// Lookback window for peak-to-current ETF drawdown calculation (60 active trading days).
pub const ETF_DRAWDOWN_LOOKBACK_DAYS: usize = 60;

/// Default intraday ETF premium veto threshold (`0.8%`).
#[must_use]
pub fn default_etf_high_premium_veto_pct() -> Decimal {
    Decimal::new(8, 1) // 0.8
}

/// Default index PE percentile threshold for undervalued bonus (`30.0%`).
#[must_use]
pub fn default_undervalued_pe_percentile_pct() -> Decimal {
    Decimal::from(30)
}

/// Standard Chinese message emitted when `high_premium_veto` is triggered.
pub const HIGH_ETF_PREMIUM_REASON: &str = "场内ETF溢价率超0.8%，触发高溢价熔断，禁止市价追买";

/// Instrument classification for strategy routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstrumentType {
    /// Individual equity (A-share / HK / US stock).
    Stock,
    /// Broad-base / standard 10%-limit onshore ETF (e.g. `510xxx`, `563xxx`).
    BroadBaseEtf,
    /// High-beta 20%-limit STAR / ChiNext onshore ETF (e.g. `1599xx`, `588xxx`, `589xxx`).
    HighBetaStarChiNextEtf,
}

impl InstrumentType {
    /// Return `true` for ETF instrument variants.
    #[must_use]
    pub const fn is_etf(self) -> bool {
        matches!(self, Self::BroadBaseEtf | Self::HighBetaStarChiNextEtf)
    }

    /// Return the 3 phased-entry drawdown thresholds (`[batch_1, batch_2, batch_3]`, in `%`) for ETFs.
    #[must_use]
    pub fn drawdown_thresholds_pct(self) -> Option<[Decimal; 3]> {
        match self {
            Self::BroadBaseEtf => Some([Decimal::from(4), Decimal::from(8), Decimal::from(12)]),
            Self::HighBetaStarChiNextEtf => {
                Some([Decimal::from(8), Decimal::from(14), Decimal::from(20)])
            }
            Self::Stock => None,
        }
    }
}

fn strip_cn_code_affixes(raw: &str) -> String {
    let upper = raw.trim().to_ascii_uppercase();
    let without_suffix = upper
        .strip_suffix(".SH")
        .or_else(|| upper.strip_suffix(".SZ"))
        .or_else(|| upper.strip_suffix(".BJ"))
        .or_else(|| upper.strip_suffix(".SS"))
        .unwrap_or(&upper);
    let without_prefix = without_suffix
        .strip_prefix("SH")
        .or_else(|| without_suffix.strip_prefix("SZ"))
        .or_else(|| without_suffix.strip_prefix("BJ"))
        .unwrap_or(without_suffix);
    without_prefix.to_owned()
}

/// Automatically identify instrument type from security code (with optional external override).
///
/// Prefix rules (6-digit onshore codes):
/// - `588xxx` / `589xxx` / `1599xx` -> [`InstrumentType::HighBetaStarChiNextEtf`] (20% 双创 ETF)
/// - `510xxx` / `563xxx` and other `51xxxx` / `56xxxx` / `159xxx` -> [`InstrumentType::BroadBaseEtf`]
/// - Everything else -> [`InstrumentType::Stock`]
#[must_use]
pub fn classify_instrument_type(
    code: &str,
    override_type: Option<InstrumentType>,
) -> InstrumentType {
    if let Some(explicit) = override_type {
        return explicit;
    }

    let clean = strip_cn_code_affixes(code);
    if clean.len() == 6 && clean.chars().all(|c| c.is_ascii_digit()) {
        if clean.starts_with("588") || clean.starts_with("589") || clean.starts_with("1599") {
            return InstrumentType::HighBetaStarChiNextEtf;
        }
        if clean.starts_with("510")
            || clean.starts_with("563")
            || clean.starts_with("511")
            || clean.starts_with("512")
            || clean.starts_with("513")
            || clean.starts_with("515")
            || clean.starts_with("516")
            || clean.starts_with("518")
            || clean.starts_with("560")
            || clean.starts_with("561")
            || clean.starts_with("562")
            || clean.starts_with("159")
        {
            return InstrumentType::BroadBaseEtf;
        }
    }

    InstrumentType::Stock
}

/// Phased dip-buying allocation state machine for onshore ETFs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EtfAllocationPlan {
    pub instrument_type: InstrumentType,
    /// Peak closing price across the trailing 60 `Active` trading days.
    pub high_60d_close: WindowMetric<Decimal>,
    /// Exact drawdown percentage from the 60-day peak close (`>= 0`, 4 dp).
    pub drawdown_from_60d_high_pct: WindowMetric<Decimal>,
    /// Phased drawdown thresholds (`[4, 8, 12]` for broad-base; `[8, 14, 20]` for STAR/ChiNext).
    pub thresholds_pct: [Decimal; 3],
    pub batch_1_triggered: bool,
    pub batch_2_triggered: bool,
    pub batch_3_triggered: bool,
    /// Highest triggered batch stage (`0`, `1`, `2`, or `3`).
    pub triggered_batch_stage: u8,
    /// Tracking index PE historical percentile (`0..=100`) if provided in bundle.
    pub pe_percentile: Option<Decimal>,
    /// `true` when tracking index `pe_percentile < 30%`.
    pub undervalued_bonus: bool,
    /// Intraday ETF IOPV premium/discount rate (`%`) if provided in bundle.
    pub premium_discount_rate_pct: Option<Decimal>,
    /// `true` when intraday ETF premium exceeds `0.8%` (forbids market chase buying).
    pub high_premium_veto: bool,
    pub high_premium_veto_reason: Option<String>,
    pub notes: Vec<String>,
}

/// Evaluate the ETF phased allocation plan from a [`SecurityValidationBundle`].
///
/// Returns `None` when `instrument_type` is [`InstrumentType::Stock`].
#[must_use]
pub fn evaluate_etf_allocation(
    bundle: &SecurityValidationBundle,
    instrument_type: InstrumentType,
    high_premium_veto_pct: Decimal,
    undervalued_pe_percentile_pct: Decimal,
) -> Option<EtfAllocationPlan> {
    let thresholds_pct = instrument_type.drawdown_thresholds_pct()?;
    let closes = active_closes(&bundle.bars);

    let (high_60d_close, drawdown_from_60d_high_pct) = if closes.len() < ETF_DRAWDOWN_LOOKBACK_DAYS
    {
        let reason = format!(
            "60-day high drawdown requires {ETF_DRAWDOWN_LOOKBACK_DAYS} active bars, only {} available",
            closes.len()
        );
        (
            WindowMetric::Incomplete {
                expected_days: ETF_DRAWDOWN_LOOKBACK_DAYS,
                actual_days: closes.len(),
                reason: reason.clone(),
            },
            WindowMetric::Incomplete {
                expected_days: ETF_DRAWDOWN_LOOKBACK_DAYS,
                actual_days: closes.len(),
                reason,
            },
        )
    } else {
        let window = &closes[closes.len() - ETF_DRAWDOWN_LOOKBACK_DAYS..];
        let mut high_60 = window[0];
        for &c in &window[1..] {
            if c > high_60 {
                high_60 = c;
            }
        }
        let latest_close = window[window.len() - 1];
        if high_60 <= Decimal::ZERO {
            (
                WindowMetric::Unavailable {
                    reason: "non-positive 60-day peak close".to_owned(),
                },
                WindowMetric::Unavailable {
                    reason: "non-positive 60-day peak close".to_owned(),
                },
            )
        } else {
            let dd = (((high_60 - latest_close) / high_60) * Decimal::from(100))
                .max(Decimal::ZERO)
                .round_dp(4);
            (WindowMetric::Valid(high_60), WindowMetric::Valid(dd))
        }
    };

    let (batch_1_triggered, batch_2_triggered, batch_3_triggered) =
        match drawdown_from_60d_high_pct.as_value() {
            Some(&dd) => (
                dd >= thresholds_pct[0],
                dd >= thresholds_pct[1],
                dd >= thresholds_pct[2],
            ),
            None => (false, false, false),
        };

    let triggered_batch_stage = if batch_3_triggered {
        3
    } else if batch_2_triggered {
        2
    } else if batch_1_triggered {
        1
    } else {
        0
    };

    let pe_percentile = bundle
        .index_valuation
        .as_ref()
        .and_then(|v| v.pe_percentile)
        .map(|p| p.as_decimal());
    let undervalued_bonus = pe_percentile.is_some_and(|pct| pct < undervalued_pe_percentile_pct);

    let premium_discount_rate_pct = bundle
        .etf_metrics
        .as_ref()
        .and_then(|m| m.premium_discount_rate)
        .map(|p| p.as_decimal());
    let high_premium_veto =
        premium_discount_rate_pct.is_some_and(|pdr| pdr > high_premium_veto_pct);
    let high_premium_veto_reason = if high_premium_veto {
        Some(HIGH_ETF_PREMIUM_REASON.to_owned())
    } else {
        None
    };

    let mut notes = Vec::new();
    if let Some(&dd) = drawdown_from_60d_high_pct.as_value() {
        if triggered_batch_stage > 0 {
            notes.push(format!(
                "距60日高点回撤{dd}%，已触发第{triggered_batch_stage}批建仓阈值({}%/{}%/{}%)",
                thresholds_pct[0], thresholds_pct[1], thresholds_pct[2]
            ));
        } else {
            notes.push(format!(
                "距60日高点回撤{dd}%，尚未触发首档建仓阈值({}%)",
                thresholds_pct[0]
            ));
        }
    } else {
        notes.push("有效交易日不足60天，60日回撤分批建仓状态暂未就绪".to_owned());
    }

    if undervalued_bonus {
        if let Some(pe_pct) = pe_percentile {
            notes.push(format!("跟踪指数PE历史分位{pe_pct}% < 30%，触发低估加成"));
        }
    }
    if high_premium_veto {
        if let Some(pdr) = premium_discount_rate_pct {
            notes.push(format!(
                "场内IOPV溢价率{pdr}% > {high_premium_veto_pct}%，禁止市价追买"
            ));
        }
    }

    Some(EtfAllocationPlan {
        instrument_type,
        high_60d_close,
        drawdown_from_60d_high_pct,
        thresholds_pct,
        batch_1_triggered,
        batch_2_triggered,
        batch_3_triggered,
        triggered_batch_stage,
        pe_percentile,
        undervalued_bonus,
        premium_discount_rate_pct,
        high_premium_veto,
        high_premium_veto_reason,
        notes,
    })
}
