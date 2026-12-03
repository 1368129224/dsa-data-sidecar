//! Strict historical daily bar sequence validator (`validate_daily_bars`).

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::domain::{
    BarStatus, BarSufficiency, CompletenessLevel, CorporateActionFlag, DataQualityReport,
    ValidatedBar,
};
use crate::error::{IssueSeverity, ValidationIssue, ValidatorError};
use crate::raw::{RawApiResponse, RawDailyBar, RawDailyBarsData};
use crate::units::{AmountYuan, Pct, Shares, EXPECTED_VOLUME_UNIT};

/// Number of most-recent distinct trading sessions in which an incomplete non-suspended
/// bar causes overall `CompletenessLevel::Rejected`.
pub const RECENT_INCOMPLETE_WINDOW_DAYS: usize = 5;

/// Forward-adjustment (`qfq`) rounding tolerance (`0.0005`) for OHLC envelope validation.
#[must_use]
pub fn ohlc_qfq_epsilon() -> Decimal {
    Decimal::new(5, 4)
}

/// Absolute percentage-point deviation threshold (`0.5%`) for suspected ex-dividend detection.
#[must_use]
pub fn ex_dividend_pct_deviation_threshold() -> Decimal {
    Decimal::new(5, 1)
}

/// Output produced by [`validate_daily_bars`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedBarsResult {
    pub code: String,
    pub bars: Vec<ValidatedBar>,
    pub report: DataQualityReport,
}

fn parse_bar_date(raw: &str) -> Result<NaiveDate, ValidatorError> {
    let trimmed = raw.trim();
    if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Ok(d);
    }
    if trimmed.len() >= 10 {
        let prefix = &trimmed[..10];
        let sep = trimmed.as_bytes().get(10).copied();
        if matches!(sep, Some(b'T' | b' ')) {
            if let Ok(d) = NaiveDate::parse_from_str(prefix, "%Y-%m-%d") {
                return Ok(d);
            }
        }
    }
    if trimmed.len() == 8 {
        if let Ok(d) = NaiveDate::parse_from_str(trimmed, "%Y%m%d") {
            return Ok(d);
        }
    }
    Err(ValidatorError::InvalidDate {
        raw: raw.to_owned(),
        reason: "expected YYYY-MM-DD, YYYYMMDD, or ISO-8601 date prefix".to_owned(),
    })
}

/// Validate and normalize an upstream `ApiResponse<RawDailyBarsData>` payload.
///
/// Enforces:
/// 1. Envelope check (`ok == true`, `volume_unit == "shares"`, non-null `data`).
/// 2. Chronological ascending sort and duplicate-date deduplication (retaining latest record).
/// 3. Suspension (`volume == Some(0)`) vs incomplete bar separation (recent 5 days -> `Rejected`).
/// 4. Physical OHLC validity on `Active` bars with `qfq` epsilon clamping (`0.0005`).
/// 5. Consecutive `Active`-bar ex-dividend jump detection (`|theoretical - pct_chg| > 0.5%`).
/// 6. Active-bar `BarSufficiency` and `DataQualityReport` generation.
pub fn validate_daily_bars(
    resp: &RawApiResponse<RawDailyBarsData>,
) -> Result<ValidatedBarsResult, ValidatorError> {
    // 1. Envelope-level verification
    if !resp.ok {
        return Err(ValidatorError::UpstreamEnvelopeNotOk {
            source_name: resp.source.clone(),
            message: "upstream daily bars envelope reported ok=false".to_owned(),
        });
    }
    if resp.volume_unit.trim() != EXPECTED_VOLUME_UNIT {
        return Err(ValidatorError::UnitMismatch {
            expected: EXPECTED_VOLUME_UNIT.to_owned(),
            actual: resp.volume_unit.clone(),
        });
    }
    let Some(bars_data) = resp.data.as_ref() else {
        return Err(ValidatorError::MissingPayload {
            context: "daily bars response data is null".to_owned(),
        });
    };

    let mut issues: Vec<ValidationIssue> = Vec::new();
    let mut hard_errors: Vec<ValidationIssue> = Vec::new();
    let mut missing_fields_set: BTreeSet<String> = resp.missing_fields.iter().cloned().collect();

    // 2. Parse dates, sort ascending, and deduplicate (retaining latest entry)
    let mut deduped: BTreeMap<NaiveDate, &RawDailyBar> = BTreeMap::new();
    for raw_bar in &bars_data.bars {
        let date = parse_bar_date(&raw_bar.date)?;
        if deduped.insert(date, raw_bar).is_some() {
            issues.push(ValidationIssue::DuplicateDate { date });
        }
    }

    let total_deduped = deduped.len();
    let recent_cutoff_idx = total_deduped.saturating_sub(RECENT_INCOMPLETE_WINDOW_DAYS);
    let epsilon = ohlc_qfq_epsilon();

    let mut validated_bars: Vec<ValidatedBar> = Vec::with_capacity(total_deduped);
    let mut recent_incomplete = false;
    let mut older_incomplete = false;

    // 3 & 4. Suspension / incomplete separation + OHLC physical validation
    for (idx, (date, raw)) in deduped.into_iter().enumerate() {
        // Suspended bar: volume == Some(0), regardless of whether OHLC prices are null
        if raw.volume == Some(0) {
            let amount = match raw.amount {
                Some(a) if a.is_sign_negative() => {
                    hard_errors.push(ValidationIssue::NegativeAmount {
                        date: Some(date),
                        value: a,
                    });
                    continue;
                }
                Some(a) => Some(AmountYuan::new(a)),
                None => None,
            };
            issues.push(ValidationIssue::SuspendedBar {
                date,
                reason: "volume is zero".to_owned(),
            });
            validated_bars.push(ValidatedBar {
                date,
                open: raw.open,
                high: raw.high,
                low: raw.low,
                close: raw.close,
                volume: Shares::ZERO,
                amount,
                pct_chg: raw.pct_chg.map(Pct::new),
                status: BarStatus::Suspended,
                corporate_action: CorporateActionFlag::None,
            });
            continue;
        }

        // Non-suspended bar: check required OHLCV completeness
        let mut bar_missing: Vec<&'static str> = Vec::new();
        if raw.open.is_none() {
            bar_missing.push("open");
        }
        if raw.high.is_none() {
            bar_missing.push("high");
        }
        if raw.low.is_none() {
            bar_missing.push("low");
        }
        if raw.close.is_none() {
            bar_missing.push("close");
        }
        if raw.volume.is_none() {
            bar_missing.push("volume");
        }

        if !bar_missing.is_empty() {
            for field in bar_missing {
                missing_fields_set.insert(field.to_owned());
                issues.push(ValidationIssue::MissingCriticalField {
                    date: Some(date),
                    field: field.to_owned(),
                });
            }
            if idx >= recent_cutoff_idx {
                recent_incomplete = true;
            } else {
                older_incomplete = true;
            }
            // Drop incomplete non-suspended bar
            continue;
        }

        // All five core fields are guaranteed Some and volume > 0
        let (open, high, low, close, raw_vol) =
            match (raw.open, raw.high, raw.low, raw.close, raw.volume) {
                (Some(o), Some(h), Some(l), Some(c), Some(v)) => (o, h, l, c, v),
                _ => unreachable!("all OHLCV fields verified present"),
            };

        let shares = Shares::from_checked_unit(raw_vol, &resp.volume_unit)?;

        // Check positive prices
        let mut has_non_positive = false;
        for (field, val) in [
            ("open", open),
            ("high", high),
            ("low", low),
            ("close", close),
        ] {
            if val <= Decimal::ZERO {
                hard_errors.push(ValidationIssue::NonPositivePrice {
                    date: Some(date),
                    field: field.to_owned(),
                    value: val,
                });
                has_non_positive = true;
            }
        }
        if has_non_positive {
            continue;
        }

        let amount = match raw.amount {
            Some(a) if a.is_sign_negative() => {
                hard_errors.push(ValidationIssue::NegativeAmount {
                    date: Some(date),
                    value: a,
                });
                continue;
            }
            Some(a) => Some(AmountYuan::new(a)),
            None => None,
        };

        // OHLC envelope validation with qfq rounding epsilon (0.0005)
        let body_max = open.max(close);
        let body_min = open.min(close);

        if high + epsilon < body_max || low - epsilon > body_min || high + epsilon < low {
            hard_errors.push(ValidationIssue::OhlcEnvelopeInversion {
                date,
                open,
                high,
                low,
                close,
            });
            continue;
        }

        let clamped_high = if high < body_max { body_max } else { high };
        let clamped_low = if low > body_min { body_min } else { low };

        if clamped_high != high || clamped_low != low {
            issues.push(ValidationIssue::OhlcEnvelopeClamped {
                date,
                raw_high: high,
                raw_low: low,
                clamped_high,
                clamped_low,
            });
        }

        validated_bars.push(ValidatedBar {
            date,
            open: Some(open),
            high: Some(clamped_high),
            low: Some(clamped_low),
            close: Some(close),
            volume: shares,
            amount,
            pct_chg: raw.pct_chg.map(Pct::new),
            status: BarStatus::Active,
            corporate_action: CorporateActionFlag::None,
        });
    }

    if !hard_errors.is_empty() {
        return Err(ValidatorError::ValidationRejected {
            issues: hard_errors,
        });
    }

    // 5. Ex-dividend / unadjusted split jump detection across adjacent Active bars
    let pct_threshold = ex_dividend_pct_deviation_threshold();
    let one_hundred = Decimal::from(100);
    let mut corporate_action_flags: Vec<CorporateActionFlag> = Vec::new();
    let mut prev_active_close: Option<Decimal> = None;

    for bar in &mut validated_bars {
        if !bar.is_active() {
            continue;
        }
        let (Some(open), Some(close)) = (bar.open, bar.close) else {
            continue;
        };

        if let (Some(prev_close), Some(reported_pct)) = (prev_active_close, bar.pct_chg) {
            if let Some(delta) = close.checked_sub(prev_close) {
                if let Some(ratio) = delta.checked_div(prev_close) {
                    if let Some(theoretical_pct) = ratio.checked_mul(one_hundred) {
                        let deviation = (theoretical_pct - reported_pct.as_decimal()).abs();
                        if deviation > pct_threshold {
                            let flag = CorporateActionFlag::SuspectedExDividend { date: bar.date };
                            bar.corporate_action = flag;
                            corporate_action_flags.push(flag);
                            issues.push(ValidationIssue::SuspectedUnadjustedGap {
                                date: bar.date,
                                prev_close,
                                open,
                                close,
                                jump_pct: deviation,
                            });
                        }
                    }
                }
            }
        }

        prev_active_close = Some(close);
    }

    // 6. Compute Active bar sufficiency & completeness report
    let active_bars = validated_bars.iter().filter(|b| b.is_active()).count();
    let suspended_bars = validated_bars.len().saturating_sub(active_bars);
    let sufficiency = BarSufficiency::from_active_bar_count(active_bars);
    let missing_fields: Vec<String> = missing_fields_set.into_iter().collect();

    let has_warning_or_error = issues
        .iter()
        .any(|issue| issue.severity() >= IssueSeverity::Warning);

    let completeness = if recent_incomplete || active_bars == 0 {
        CompletenessLevel::Rejected
    } else if older_incomplete
        || !corporate_action_flags.is_empty()
        || suspended_bars > 0
        || !missing_fields.is_empty()
        || has_warning_or_error
    {
        CompletenessLevel::Degraded
    } else {
        CompletenessLevel::Complete
    };

    let report = DataQualityReport {
        code: bars_data.code.clone(),
        source: resp.source.clone(),
        upstream_commit: resp.upstream_commit.clone(),
        fetched_at: resp.fetched_at,
        completeness,
        sufficiency,
        total_bars: validated_bars.len(),
        active_bars,
        suspended_bars,
        missing_fields,
        corporate_action_flags,
        issues,
    };

    Ok(ValidatedBarsResult {
        code: bars_data.code.clone(),
        bars: validated_bars,
        report,
    })
}
