//! Volume averages, daily volume ratio, and 5-state volume-price pattern analysis.
//!
//! Strictly filters `ValidatedBar` slices to [`BarStatus::Active`] ONLY so
//! suspended zero-volume days never depress `vma5`, `vma10`, or `daily_vol_ratio`.

use dsa_validator::{BarStatus, ValidatedBar, WindowMetric};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::math::sma;

pub const VMA_SHORT_PERIOD: usize = 5;
pub const VMA_MEDIUM_PERIOD: usize = 10;
pub const VOL_RATIO_MIN_ACTIVE_BARS: usize = 6; // 5 prior active days + today

const VMA_SCALE_DP: u32 = 2;
const RATIO_SCALE_DP: u32 = 4;

/// 5-state volume-price cooperation pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumePattern {
    /// 放量上攻: `daily_vol_ratio >= 1.5` with positive price advance.
    HeavyBreakout,
    /// 缩量回踩支撑: `daily_vol_ratio <= 0.8` on a controlled pullback holding MA support (positive dip signal).
    ShrinkPullback,
    /// 放量下跌: `daily_vol_ratio >= 1.5` with price decline.
    HeavyDrop,
    /// 缩量震荡整理: `daily_vol_ratio <= 0.8` without a support-holding pullback setup.
    ShrinkConsolidation,
    /// 量价常态: normal volume regime (`0.8 < daily_vol_ratio < 1.5`) or flat move.
    Normal,
}

impl VolumePattern {
    /// Return `true` when this pattern represents a constructive low-risk dip-buy signal (`ShrinkPullback`).
    #[must_use]
    pub const fn is_positive_dip_signal(self) -> bool {
        matches!(self, Self::ShrinkPullback)
    }
}

/// Complete volume moving average and volume-price pattern snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeAnalysis {
    pub active_bar_count: usize,
    /// 5-day moving average volume (in shares).
    pub vma5: WindowMetric<Decimal>,
    /// 10-day moving average volume (in shares).
    pub vma10: WindowMetric<Decimal>,
    /// Today's volume divided by the **prior 5 active days'** average volume.
    pub daily_vol_ratio: WindowMetric<Decimal>,
    pub pattern: WindowMetric<VolumePattern>,
    /// Convenience flag highlighting [`VolumePattern::ShrinkPullback`] as a constructive dip signal.
    pub is_positive_dip_signal: bool,
}

fn heavy_volume_threshold() -> Decimal {
    Decimal::new(15, 1) // 1.5
}

fn shrink_volume_threshold() -> Decimal {
    Decimal::new(8, 1) // 0.8
}

fn compute_vma(volumes: &[Decimal], period: usize) -> WindowMetric<Decimal> {
    if volumes.len() < period {
        return WindowMetric::Incomplete {
            expected_days: period,
            actual_days: volumes.len(),
            reason: format!(
                "VMA{period} requires {period} active bars, only {} available",
                volumes.len()
            ),
        };
    }
    match sma(volumes, period) {
        Some(avg) => WindowMetric::Valid(avg.round_dp(VMA_SCALE_DP)),
        None => WindowMetric::Unavailable {
            reason: format!("arithmetic overflow computing VMA{period}"),
        },
    }
}

fn compute_daily_vol_ratio(volumes: &[Decimal]) -> WindowMetric<Decimal> {
    if volumes.len() < VOL_RATIO_MIN_ACTIVE_BARS {
        return WindowMetric::Incomplete {
            expected_days: VOL_RATIO_MIN_ACTIVE_BARS,
            actual_days: volumes.len(),
            reason: format!(
                "daily_vol_ratio requires {VOL_RATIO_MIN_ACTIVE_BARS} active bars (5 prior + today), only {} available",
                volumes.len()
            ),
        };
    }

    let today_vol = volumes[volumes.len() - 1];
    let prior_slice = &volumes[..volumes.len() - 1];
    let Some(prior_avg) = sma(prior_slice, VMA_SHORT_PERIOD) else {
        return WindowMetric::Unavailable {
            reason: "failed to compute prior 5-day average volume".to_owned(),
        };
    };

    if prior_avg <= Decimal::ZERO {
        return WindowMetric::Unavailable {
            reason: "prior 5-day average volume is zero".to_owned(),
        };
    }

    match today_vol.checked_div(prior_avg) {
        Some(ratio) => WindowMetric::Valid(ratio.round_dp(RATIO_SCALE_DP)),
        None => WindowMetric::Unavailable {
            reason: "arithmetic overflow computing daily_vol_ratio".to_owned(),
        },
    }
}

/// Classify the 5-state [`VolumePattern`] from volume ratio, daily return, close,
/// and available moving-average support levels (`ma5`, `ma10`, `ma20`).
#[must_use]
pub fn classify_volume_pattern(
    vol_ratio: Decimal,
    daily_pct_chg: Decimal,
    latest_close: Decimal,
    ma5: Option<Decimal>,
    ma10: Option<Decimal>,
    ma20: Option<Decimal>,
) -> VolumePattern {
    let heavy = heavy_volume_threshold();
    let shrink = shrink_volume_threshold();

    // Heavy volume regime (>= 1.5x prior 5-day average)
    if vol_ratio >= heavy {
        if daily_pct_chg > Decimal::ZERO {
            return VolumePattern::HeavyBreakout;
        }
        if daily_pct_chg < Decimal::ZERO {
            return VolumePattern::HeavyDrop;
        }
        return VolumePattern::Normal;
    }

    // Shrinking volume regime (<= 0.8x prior 5-day average)
    if vol_ratio <= shrink {
        // Support check for ShrinkPullback: mild pullback holding above medium/short MA support
        let holding_support = match (ma20, ma10, ma5) {
            (Some(m20), Some(m10), _) => latest_close >= m20 || latest_close >= m10,
            (Some(m20), None, _) => latest_close >= m20,
            (None, Some(m10), _) => latest_close >= m10,
            (None, None, Some(m5)) => latest_close >= (m5 * Decimal::new(98, 2)),
            (None, None, None) => false,
        };
        if daily_pct_chg < Decimal::ZERO && holding_support {
            return VolumePattern::ShrinkPullback;
        }
        return VolumePattern::ShrinkConsolidation;
    }

    VolumePattern::Normal
}

/// Compute `vma5`, `vma10`, `daily_vol_ratio`, and [`VolumePattern`] exclusively
/// from `Active` bars.
#[must_use]
pub fn analyze_volume(bars: &[ValidatedBar]) -> VolumeAnalysis {
    let active_bars: Vec<&ValidatedBar> = bars
        .iter()
        .filter(|bar| matches!(bar.status, BarStatus::Active))
        .filter(|bar| bar.close.is_some())
        .collect();
    let active_bar_count = active_bars.len();

    let volumes: Vec<Decimal> = active_bars
        .iter()
        .map(|bar| bar.volume.as_decimal())
        .collect();
    let closes: Vec<Decimal> = active_bars.iter().filter_map(|bar| bar.close).collect();

    let vma5 = compute_vma(&volumes, VMA_SHORT_PERIOD);
    let vma10 = compute_vma(&volumes, VMA_MEDIUM_PERIOD);
    let daily_vol_ratio = compute_daily_vol_ratio(&volumes);

    let pattern = match (&daily_vol_ratio, active_bars.last()) {
        (WindowMetric::Valid(ratio), Some(latest_bar)) => {
            let latest_close = latest_bar.close.unwrap_or(Decimal::ZERO);
            // Derive daily_pct_chg from upstream pct_chg or consecutive active closes
            let daily_pct_chg = latest_bar.pct_chg.map(|p| p.as_decimal()).or_else(|| {
                if closes.len() >= 2 {
                    let prev = closes[closes.len() - 2];
                    if prev > Decimal::ZERO {
                        Some(((latest_close - prev) / prev) * Decimal::from(100))
                    } else {
                        None
                    }
                } else {
                    None
                }
            });

            match daily_pct_chg {
                Some(pct) => {
                    let ma5 = sma(&closes, 5);
                    let ma10 = sma(&closes, 10);
                    let ma20 = sma(&closes, 20);
                    WindowMetric::Valid(classify_volume_pattern(
                        *ratio,
                        pct,
                        latest_close,
                        ma5,
                        ma10,
                        ma20,
                    ))
                }
                None => WindowMetric::Unavailable {
                    reason: "cannot determine daily price change for volume pattern".to_owned(),
                },
            }
        }
        (
            WindowMetric::Incomplete {
                expected_days,
                actual_days,
                reason,
            },
            _,
        ) => WindowMetric::Incomplete {
            expected_days: *expected_days,
            actual_days: *actual_days,
            reason: reason.clone(),
        },
        (WindowMetric::Unavailable { reason }, _) => WindowMetric::Unavailable {
            reason: reason.clone(),
        },
        _ => WindowMetric::Unavailable {
            reason: "no active bars available for volume pattern".to_owned(),
        },
    };

    let is_positive_dip_signal = pattern
        .as_value()
        .is_some_and(|p| p.is_positive_dip_signal());

    VolumeAnalysis {
        active_bar_count,
        vma5,
        vma10,
        daily_vol_ratio,
        pattern,
        is_positive_dip_signal,
    }
}
