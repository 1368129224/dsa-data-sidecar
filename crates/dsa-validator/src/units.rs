//! Strongly typed financial & market-data unit newtypes (zero floats).

use std::fmt;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::error::ValidatorError;

/// Canonical upstream volume unit required by AGENTS.md Rule #9.
pub const EXPECTED_VOLUME_UNIT: &str = "shares";

const SHARES_PER_LOT: u64 = 100;
const YUAN_PER_WAN: i64 = 10_000;
const YUAN_PER_YI: i64 = 100_000_000;
const ONE_HUNDRED: i64 = 100;

/// Stock or ETF trading volume strictly expressed in **shares (股)**.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Shares(pub u64);

impl Shares {
    /// Zero shares.
    pub const ZERO: Self = Self(0);

    /// Construct a `Shares` value directly from a verified share count.
    #[must_use]
    pub const fn new(shares: u64) -> Self {
        Self(shares)
    }

    /// Construct `Shares` only after verifying that `volume_unit == "shares"`.
    pub fn from_checked_unit(raw_volume: u64, volume_unit: &str) -> Result<Self, ValidatorError> {
        if volume_unit.trim() != EXPECTED_VOLUME_UNIT {
            return Err(ValidatorError::UnitMismatch {
                expected: EXPECTED_VOLUME_UNIT.to_owned(),
                actual: volume_unit.to_owned(),
            });
        }
        Ok(Self(raw_volume))
    }

    /// Safely convert a signed integer share count, rejecting negative values.
    pub fn try_from_i64(raw: i64) -> Result<Self, ValidatorError> {
        u64::try_from(raw)
            .map(Self)
            .map_err(|_| ValidatorError::NegativeValue {
                field: "volume".to_owned(),
                value: Decimal::from(raw),
            })
    }

    /// Convert lots (手, 1 lot = 100 shares) to `Shares`, returning `None` on overflow.
    #[must_use]
    pub fn from_lots(lots: u64) -> Option<Self> {
        lots.checked_mul(SHARES_PER_LOT).map(Self)
    }

    /// Return the raw share count as `u64`.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Convert the share count to an exact `Decimal`.
    #[must_use]
    pub fn as_decimal(self) -> Decimal {
        Decimal::from(self.0)
    }

    /// Return `true` when share volume is zero.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Checked addition of two share counts.
    #[must_use]
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        self.0.checked_add(rhs.0).map(Self)
    }
}

impl fmt::Display for Shares {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} shares", self.0)
    }
}

/// Monetary amount in **CNY Yuan (元)** backed by exact [`Decimal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AmountYuan(pub Decimal);

impl AmountYuan {
    /// Zero Yuan.
    pub const ZERO: Self = Self(Decimal::ZERO);

    /// Construct an `AmountYuan` value (may be negative for net capital outflows).
    #[must_use]
    pub const fn new(yuan: Decimal) -> Self {
        Self(yuan)
    }

    /// Construct a non-negative `AmountYuan` (e.g., turnover amount), rejecting negatives.
    pub fn try_non_negative(yuan: Decimal) -> Result<Self, ValidatorError> {
        if yuan.is_sign_negative() {
            return Err(ValidatorError::NegativeValue {
                field: "amount".to_owned(),
                value: yuan,
            });
        }
        Ok(Self(yuan))
    }

    /// Convert an amount in Wan Yuan (万元, 10^4) to `AmountYuan`.
    #[must_use]
    pub fn from_wan(wan: Decimal) -> Option<Self> {
        wan.checked_mul(Decimal::from(YUAN_PER_WAN)).map(Self)
    }

    /// Convert an amount in Yi Yuan (亿元, 10^8) to `AmountYuan`.
    #[must_use]
    pub fn from_yi(yi: Decimal) -> Option<Self> {
        yi.checked_mul(Decimal::from(YUAN_PER_YI)).map(Self)
    }

    /// Return the underlying exact `Decimal` value in Yuan.
    #[must_use]
    pub const fn as_decimal(self) -> Decimal {
        self.0
    }

    /// Express the amount in Yi Yuan (亿元, `self / 1e8`).
    #[must_use]
    pub fn in_yi(self) -> Decimal {
        self.0 / Decimal::from(YUAN_PER_YI)
    }

    /// Return `true` when amount is zero.
    #[must_use]
    pub fn is_zero(self) -> bool {
        self.0.is_zero()
    }

    /// Checked addition.
    #[must_use]
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        self.0.checked_add(rhs.0).map(Self)
    }

    /// Checked subtraction.
    #[must_use]
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        self.0.checked_sub(rhs.0).map(Self)
    }

    /// Compute implied volume-weighted average price (`amount / shares`), returning `None` if `shares == 0`.
    #[must_use]
    pub fn average_price(self, shares: Shares) -> Option<Decimal> {
        if shares.is_zero() {
            return None;
        }
        self.0.checked_div(shares.as_decimal())
    }
}

impl fmt::Display for AmountYuan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "¥{}", self.0)
    }
}

/// Percentage value expressed in **percentage points** (e.g., `1.25` represents `1.25%`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Pct(pub Decimal);

impl Pct {
    /// `0%`.
    pub const ZERO: Self = Self(Decimal::ZERO);

    /// Construct a `Pct` directly from percentage points.
    #[must_use]
    pub const fn new(percent_points: Decimal) -> Self {
        Self(percent_points)
    }

    /// Convert a decimal ratio (e.g., `0.0125`) into percentage points (`1.25%`).
    #[must_use]
    pub fn from_ratio(ratio: Decimal) -> Option<Self> {
        ratio.checked_mul(Decimal::from(ONE_HUNDRED)).map(Self)
    }

    /// Compute percentage change `((current - prev) / prev) * 100`.
    /// Returns `None` if `prev <= 0` or arithmetic overflows.
    #[must_use]
    pub fn from_price_change(prev: Decimal, current: Decimal) -> Option<Self> {
        if prev <= Decimal::ZERO {
            return None;
        }
        let delta = current.checked_sub(prev)?;
        let ratio = delta.checked_div(prev)?;
        Self::from_ratio(ratio)
    }

    /// Return the underlying percentage points as `Decimal`.
    #[must_use]
    pub const fn as_decimal(self) -> Decimal {
        self.0
    }

    /// Convert percentage points back to a decimal ratio (e.g., `1.25%` -> `0.0125`).
    #[must_use]
    pub fn to_ratio(self) -> Decimal {
        self.0 / Decimal::from(ONE_HUNDRED)
    }

    /// Absolute value of this percentage.
    #[must_use]
    pub fn abs(self) -> Self {
        Self(self.0.abs())
    }

    /// Checked addition.
    #[must_use]
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        self.0.checked_add(rhs.0).map(Self)
    }

    /// Checked subtraction.
    #[must_use]
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        self.0.checked_sub(rhs.0).map(Self)
    }
}

impl fmt::Display for Pct {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}%", self.0)
    }
}
