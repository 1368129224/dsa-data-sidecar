//! Pure `Decimal` mathematical primitives for technical analysis.
//!
//! Strictly adheres to AGENTS.md Rules #7 and #12:
//! - Zero `f32`/`f64` storage or intermediate calculations.
//! - `ema_series` matches `pandas.Series.ewm(span=N, adjust=False).mean()` (`alpha = 2 / (N + 1)`, `ema[0] = values[0]`).
//! - `wilder_rma_series` matches A-share Tonghuashun `SMA(X, N, 1)` (`alpha = 1 / N`, `rma[0] = values[0]`).
//! - `sample_std_dev` uses sample standard deviation (`ddof = 1`, dividing by `N - 1`) with `Decimal::sqrt()` rounded to 6 dp.

use rust_decimal::{Decimal, MathematicalOps};

/// Intermediate scale retained inside recursive smoothing loops to guarantee
/// high precision without overflowing `Decimal`'s 96-bit mantissa on high-priced assets.
const RECURSIVE_SCALE_DP: u32 = 12;

/// Intermediate scale for squared deviations `(x - mean)^2` to prevent mantissa overflow.
const VARIANCE_DIFF_SCALE_DP: u32 = 8;

/// Output scale for standard deviation square roots (`Decimal::sqrt()`).
pub const SQRT_OUTPUT_SCALE_DP: u32 = 6;

/// Compute the Simple Moving Average (SMA) over the trailing `period` observations.
///
/// Returns `None` if `period == 0`, `values.len() < period`, or arithmetic overflows.
#[must_use]
pub fn sma(values: &[Decimal], period: usize) -> Option<Decimal> {
    if period == 0 || values.len() < period {
        return None;
    }
    let window = &values[values.len() - period..];
    let mut sum = Decimal::ZERO;
    for &v in window {
        sum = sum.checked_add(v)?;
    }
    sum.checked_div(Decimal::from(period))
}

/// Compute the Exponential Moving Average (EMA) series matching
/// `pandas.Series.ewm(span=span, adjust=False).mean()`.
///
/// - Initialized at `ema[0] = values[0]`.
/// - Smoothing factor `alpha = 2 / (span + 1)`:
///   `ema[i] = (2 * values[i] + (span - 1) * ema[i - 1]) / (span + 1)`.
///
/// Returns an empty vector if `values.is_empty()` or `span == 0`.
#[must_use]
pub fn ema_series(values: &[Decimal], span: usize) -> Vec<Decimal> {
    if values.is_empty() || span == 0 {
        return Vec::new();
    }
    if span == 1 {
        return values.to_vec();
    }

    let mut out = Vec::with_capacity(values.len());
    let mut prev = values[0];
    out.push(prev);

    let two = Decimal::TWO;
    let span_minus_one = Decimal::from(span - 1);
    let span_plus_one = Decimal::from(span + 1);

    for &val in &values[1..] {
        let numerator = (two * val) + (span_minus_one * prev);
        let next = (numerator / span_plus_one).round_dp(RECURSIVE_SCALE_DP);
        out.push(next);
        prev = next;
    }
    out
}

/// Compute Wilder's Running Moving Average (RMA) series matching A-share
/// Tonghuashun / TDX `SMA(X, period, 1)` (`alpha = 1 / period`).
///
/// - Initialized at `rma[0] = values[0]`.
/// - Recurrence: `rma[i] = (values[i] + (period - 1) * rma[i - 1]) / period`.
///
/// Returns an empty vector if `values.is_empty()` or `period == 0`.
#[must_use]
pub fn wilder_rma_series(values: &[Decimal], period: usize) -> Vec<Decimal> {
    if values.is_empty() || period == 0 {
        return Vec::new();
    }
    if period == 1 {
        return values.to_vec();
    }

    let mut out = Vec::with_capacity(values.len());
    let mut prev = values[0];
    out.push(prev);

    let period_minus_one = Decimal::from(period - 1);
    let period_dec = Decimal::from(period);

    for &val in &values[1..] {
        let numerator = val + (period_minus_one * prev);
        let next = (numerator / period_dec).round_dp(RECURSIVE_SCALE_DP);
        out.push(next);
        prev = next;
    }
    out
}

/// Compute the trailing sample standard deviation (`ddof = 1`, dividing by `period - 1`),
/// rounded to 6 decimal places via `Decimal::sqrt()`.
///
/// Returns `None` if `period < 2`, `values.len() < period`, or arithmetic overflows.
#[must_use]
pub fn sample_std_dev(values: &[Decimal], period: usize) -> Option<Decimal> {
    if period < 2 || values.len() < period {
        return None;
    }
    let window = &values[values.len() - period..];
    let mean = sma(window, period)?.round_dp(VARIANCE_DIFF_SCALE_DP);

    let mut sum_sq = Decimal::ZERO;
    for &x in window {
        let diff = x.checked_sub(mean)?.round_dp(VARIANCE_DIFF_SCALE_DP);
        let sq = diff.checked_mul(diff)?;
        sum_sq = sum_sq.checked_add(sq)?;
    }

    let variance = sum_sq.checked_div(Decimal::from(period - 1))?;
    if variance.is_zero() {
        return Some(Decimal::ZERO);
    }
    variance
        .sqrt()
        .map(|root| root.round_dp(SQRT_OUTPUT_SCALE_DP))
}
