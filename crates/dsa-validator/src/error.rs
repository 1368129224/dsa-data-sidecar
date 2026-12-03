//! Error types and per-field validation issues for market-data boundary checks.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Severity level assigned to an individual [`ValidationIssue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    /// Informational signal (e.g., trading suspension) that does not invalidate data.
    Info,
    /// Degraded quality warning (e.g., missing non-critical metric or suspected split gap).
    Warning,
    /// Hard invariant violation that rejects a bar or payload.
    Error,
}

/// Structured anomaly recorded during single-field or cross-field validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValidationIssue {
    /// Upstream `volume_unit` does not equal `"shares"`.
    #[error("volume unit mismatch: expected '{expected}', got '{actual}'")]
    UnitMismatch { expected: String, actual: String },

    /// Duplicate records encountered for the same trading date (latest retained).
    #[error("duplicate bar record on {date}; kept latest entry")]
    DuplicateDate { date: NaiveDate },

    /// OHLC high/low exceeded open/close body within epsilon tolerance and was clamped.
    #[error("OHLC envelope clamped within tolerance on {date}: raw H={raw_high}, L={raw_low} -> H={clamped_high}, L={clamped_low}")]
    OhlcEnvelopeClamped {
        date: NaiveDate,
        raw_high: Decimal,
        raw_low: Decimal,
        clamped_high: Decimal,
        clamped_low: Decimal,
    },

    /// A price field (open/high/low/close/pre_close/price/iopv) is zero or negative.
    #[error("non-positive price for field '{field}' on {date:?}: {value}")]
    NonPositivePrice {
        date: Option<NaiveDate>,
        field: String,
        value: Decimal,
    },

    /// OHLC envelope violated (`high < max(open, close, low)` or `low > min(open, close, high)`).
    #[error("OHLC envelope inversion on {date}: O={open}, H={high}, L={low}, C={close}")]
    OhlcEnvelopeInversion {
        date: NaiveDate,
        open: Decimal,
        high: Decimal,
        low: Decimal,
        close: Decimal,
    },

    /// Negative volume encountered at boundary.
    #[error("negative volume on {date:?}: {raw_value}")]
    NegativeVolume {
        date: Option<NaiveDate>,
        raw_value: i64,
    },

    /// Negative monetary turnover amount encountered.
    #[error("negative amount on {date:?}: {value}")]
    NegativeAmount {
        date: Option<NaiveDate>,
        value: Decimal,
    },

    /// Security appears suspended (zero volume with flat OHLC).
    #[error("suspended bar detected on {date}: {reason}")]
    SuspendedBar { date: NaiveDate, reason: String },

    /// Required or tracked market field is `null` / absent.
    #[error("missing critical field '{field}' on {date:?}")]
    MissingCriticalField {
        date: Option<NaiveDate>,
        field: String,
    },

    /// Suspected unadjusted split/dividend jump between consecutive trading sessions.
    #[error(
        "suspected unadjusted split/dividend gap on {date}: prev_close={prev_close}, open={open}, close={close}, jump={jump_pct}%"
    )]
    SuspectedUnadjustedGap {
        date: NaiveDate,
        prev_close: Decimal,
        open: Decimal,
        close: Decimal,
        jump_pct: Decimal,
    },

    /// Implied VWAP (`amount / volume`) lies outside the bar's `[low, high]` range.
    #[error("amount/volume implied price {implied_price} outside [{low}, {high}] on {date:?}")]
    ImpliedPriceOutOfRange {
        date: Option<NaiveDate>,
        implied_price: Decimal,
        low: Decimal,
        high: Decimal,
    },

    /// Upstream realtime quote exceeded freshness threshold.
    #[error("stale quote detected: {stale_seconds}s old")]
    StaleQuote { stale_seconds: i64 },

    /// Optional numeric metric violated physical or statistical bounds and was reset to `None`.
    #[error("out-of-bounds field '{field}': value {value} outside [{min}, {max}]")]
    OutOfBoundsField {
        field: String,
        value: Decimal,
        min: Decimal,
        max: Decimal,
    },

    /// Date string could not be parsed into a valid calendar date.
    #[error("invalid date format: '{raw}'")]
    InvalidDateFormat { raw: String },

    /// Non-finite string/number (e.g., `"NaN"`, `"Infinity"`) rejected at boundary.
    #[error("non-finite number in field '{field}': '{raw}'")]
    NonFiniteNumber { field: String, raw: String },
}

impl ValidationIssue {
    /// Classify the severity of this validation issue.
    #[must_use]
    pub fn severity(&self) -> IssueSeverity {
        match self {
            Self::SuspendedBar { .. } | Self::OhlcEnvelopeClamped { .. } => IssueSeverity::Info,
            Self::DuplicateDate { .. }
            | Self::SuspectedUnadjustedGap { .. }
            | Self::ImpliedPriceOutOfRange { .. }
            | Self::StaleQuote { .. }
            | Self::OutOfBoundsField { .. } => IssueSeverity::Warning,
            Self::UnitMismatch { .. }
            | Self::NonPositivePrice { .. }
            | Self::OhlcEnvelopeInversion { .. }
            | Self::NegativeVolume { .. }
            | Self::NegativeAmount { .. }
            | Self::MissingCriticalField { .. }
            | Self::InvalidDateFormat { .. }
            | Self::NonFiniteNumber { .. } => IssueSeverity::Error,
        }
    }
}

/// Top-level error returned by `dsa-validator` operations.
#[derive(Debug, Error)]
pub enum ValidatorError {
    /// Upstream `volume_unit` failed strict `"shares"` verification.
    #[error("volume unit mismatch: expected '{expected}', got '{actual}'")]
    UnitMismatch { expected: String, actual: String },

    /// Upstream `ApiResponse` envelope reported `ok == false`.
    #[error("upstream response not ok (source={source_name:?}): {message}")]
    UpstreamEnvelopeNotOk {
        source_name: Option<String>,
        message: String,
    },

    /// Upstream `ApiResponse.data` was `null`.
    #[error("missing payload in upstream response: {context}")]
    MissingPayload { context: String },

    /// Invalid date string received from upstream.
    #[error("invalid date '{raw}': {reason}")]
    InvalidDate { raw: String, reason: String },

    /// Duplicate trading date encountered in a bar series.
    #[error("duplicate bar date encountered: {date}")]
    DuplicateDate { date: NaiveDate },

    /// Bar series is not strictly ordered by ascending date.
    #[error("unsorted bars: {current} appeared after {prev}")]
    UnsortedBars { prev: NaiveDate, current: NaiveDate },

    /// Negative value supplied to a non-negative domain newtype.
    #[error("negative value for '{field}': {value}")]
    NegativeValue { field: String, value: Decimal },

    /// Invalid numeric conversion or overflow.
    #[error("invalid numeric value for '{field}': {reason}")]
    InvalidNumericField { field: String, reason: String },

    /// Payload failed validation with one or more hard errors.
    #[error("validation rejected payload with {} issue(s)", issues.len())]
    ValidationRejected { issues: Vec<ValidationIssue> },

    /// JSON deserialization failure.
    #[error("failed to deserialize upstream payload: {0}")]
    DeserializationFailed(#[from] serde_json::Error),
}
