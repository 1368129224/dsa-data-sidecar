//! Clean validated domain types produced after passing boundary validation.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::{IssueSeverity, ValidationIssue};
use crate::units::{AmountYuan, Pct, Shares};

/// Trading activity state of a validated daily bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarStatus {
    /// Normal active trading session.
    Active,
    /// Security suspended (zero volume with flat price).
    Suspended,
}

/// Corporate action / price-adjustment anomaly flag attached to a bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CorporateActionFlag {
    /// No anomalous price discontinuity detected.
    None,
    /// Consecutive-session jump suggests an unadjusted split or dividend ex-date.
    SuspectedUnadjustedGap { jump_pct: Pct },
}

/// A validated daily OHLCV bar with strict unit safety and zero floats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedBar {
    pub date: NaiveDate,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Shares,
    pub amount: Option<AmountYuan>,
    pub pct_chg: Option<Pct>,
    pub status: BarStatus,
    pub corporate_action: CorporateActionFlag,
}

impl ValidatedBar {
    /// Return `true` when this bar represents an active trading session.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self.status, BarStatus::Active)
    }

    /// Return `true` when a suspected unadjusted corporate action gap was flagged.
    #[must_use]
    pub const fn has_corporate_action_warning(&self) -> bool {
        matches!(
            self.corporate_action,
            CorporateActionFlag::SuspectedUnadjustedGap { .. }
        )
    }
}

/// Sufficiency tier of active bars available for downstream window calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarSufficiency {
    /// Fewer than 5 active bars — insufficient for even short-horizon indicators.
    Insufficient,
    /// 5..20 active bars — short-horizon windows (e.g., 5d/10d) available.
    ShortOnly,
    /// 20..60 active bars — medium-horizon windows (e.g., 20d/MACD/RSI) ready.
    MediumReady,
    /// 60+ active bars — full multi-horizon indicator suite ready.
    FullReady,
}

impl BarSufficiency {
    /// Classify bar sufficiency from the count of active (non-suspended) bars.
    #[must_use]
    pub const fn from_active_bar_count(active_bars: usize) -> Self {
        match active_bars {
            0..=4 => Self::Insufficient,
            5..=19 => Self::ShortOnly,
            20..=59 => Self::MediumReady,
            _ => Self::FullReady,
        }
    }
}

/// Explicit tri-state wrapper for windowed indicators and rolling metrics.
///
/// Prevents silently substituting `0` when a rolling window lacks enough bars
/// or when upstream inputs are missing (AGENTS.md Rule #8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum WindowMetric<T> {
    /// Sufficient valid observations were present to compute an exact value.
    Valid(T),
    /// Window had fewer valid observations than required.
    Incomplete { required: usize, actual: usize },
    /// Metric cannot be computed (e.g., missing upstream field or zero denominator).
    Unavailable { reason: String },
}

impl<T> WindowMetric<T> {
    /// Return `true` if the metric is [`WindowMetric::Valid`].
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        matches!(self, Self::Valid(_))
    }

    /// Borrow the inner value if [`WindowMetric::Valid`].
    #[must_use]
    pub const fn as_value(&self) -> Option<&T> {
        match self {
            Self::Valid(v) => Some(v),
            Self::Incomplete { .. } | Self::Unavailable { .. } => None,
        }
    }

    /// Consume and return the inner value if [`WindowMetric::Valid`].
    #[must_use]
    pub fn into_value(self) -> Option<T> {
        match self {
            Self::Valid(v) => Some(v),
            Self::Incomplete { .. } | Self::Unavailable { .. } => None,
        }
    }

    /// Transform the inner value while preserving `Incomplete` / `Unavailable` states.
    #[must_use]
    pub fn map<U, F>(self, f: F) -> WindowMetric<U>
    where
        F: FnOnce(T) -> U,
    {
        match self {
            Self::Valid(v) => WindowMetric::Valid(f(v)),
            Self::Incomplete { required, actual } => WindowMetric::Incomplete { required, actual },
            Self::Unavailable { reason } => WindowMetric::Unavailable { reason },
        }
    }
}

/// Overall completeness classification for a validated dataset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletenessLevel {
    /// All required fields present and zero validation warnings/errors.
    Complete,
    /// Usable dataset with non-fatal warnings, suspended bars, or optional missing fields.
    Degraded,
    /// Fatal invariant violations or insufficient data; downstream should reject/circuit-break.
    Rejected,
}

/// Audit report summarizing data completeness, bar sufficiency, and detected anomalies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataQualityReport {
    pub code: String,
    pub source: Option<String>,
    pub upstream_commit: Option<String>,
    pub fetched_at: DateTime<Utc>,
    pub completeness: CompletenessLevel,
    pub sufficiency: BarSufficiency,
    pub total_bars: usize,
    pub active_bars: usize,
    pub suspended_bars: usize,
    pub missing_fields: Vec<String>,
    pub issues: Vec<ValidationIssue>,
}

impl DataQualityReport {
    /// Return `true` if any recorded issue has [`IssueSeverity::Error`].
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.issues
            .iter()
            .any(|issue| issue.severity() == IssueSeverity::Error)
    }

    /// Return `true` if any recorded issue has [`IssueSeverity::Warning`].
    #[must_use]
    pub fn has_warnings(&self) -> bool {
        self.issues
            .iter()
            .any(|issue| issue.severity() == IssueSeverity::Warning)
    }

    /// Return `true` when the dataset was not rejected (`Complete` or `Degraded`).
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        !matches!(self.completeness, CompletenessLevel::Rejected)
    }
}
