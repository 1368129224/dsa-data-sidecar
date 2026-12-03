//! Raw JSON boundary types mirroring `sidecar_api/schemas.py`.
//!
//! Strict boundary invariants (AGENTS.md Rules #7 & #8):
//! - Zero `f32`/`f64` fields stored anywhere in structs.
//! - Every nullable numeric field is `Option<Decimal>` or `Option<u64>`.
//! - Never silently default `null` or missing values to `0`.
//! - Custom deserializers explicitly reject non-finite strings (`"NaN"`,
//!   `"Infinity"`, `"-Infinity"`, `"inf"`, `"-inf"`).

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize};

fn default_none<T>() -> Option<T> {
    None
}

fn is_forbidden_non_finite_token(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "nan" | "+nan" | "-nan" | "inf" | "+inf" | "-inf" | "infinity" | "+infinity" | "-infinity"
    )
}

/// Custom deserializer for `Option<Decimal>` that accepts JSON `null`, numbers,
/// or finite decimal strings while strictly rejecting `"NaN"` / `"Infinity"`.
pub fn deserialize_opt_decimal<'de, D>(deserializer: D) -> Result<Option<Decimal>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptDecimalVisitor;

    impl<'de> Visitor<'de> for OptDecimalVisitor {
        type Value = Option<Decimal>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("null, a finite number, or a finite decimal string")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: Deserializer<'de>,
        {
            deserializer.deserialize_any(StrictDecimalVisitor).map(Some)
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(Decimal::from(value)))
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(Decimal::from(value)))
        }

        fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            StrictDecimalVisitor.visit_f64(value).map(Some)
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            StrictDecimalVisitor.visit_str(value).map(Some)
        }
    }

    struct StrictDecimalVisitor;

    impl Visitor<'_> for StrictDecimalVisitor {
        type Value = Decimal;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a finite number or finite decimal string")
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Decimal::from(value))
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Decimal::from(value))
        }

        fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            if !value.is_finite() {
                return Err(E::custom(format!(
                    "non-finite float '{value}' is forbidden"
                )));
            }
            Decimal::try_from(value).map_err(|err| {
                E::custom(format!("cannot convert float '{value}' to Decimal: {err}"))
            })
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            let trimmed = value.trim();
            if is_forbidden_non_finite_token(trimmed) {
                return Err(E::custom(format!(
                    "non-finite string '{trimmed}' is forbidden"
                )));
            }
            Decimal::from_str(trimmed)
                .or_else(|_| Decimal::from_scientific(trimmed))
                .map_err(|err| E::custom(format!("invalid decimal string '{trimmed}': {err}")))
        }
    }

    deserializer.deserialize_option(OptDecimalVisitor)
}

/// Custom deserializer for `Option<u64>` that accepts JSON `null`, non-negative
/// integers, or integer strings while strictly rejecting negative values and
/// `"NaN"` / `"Infinity"` strings.
pub fn deserialize_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptU64Visitor;

    impl<'de> Visitor<'de> for OptU64Visitor {
        type Value = Option<u64>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("null or a non-negative integer")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(None)
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: Deserializer<'de>,
        {
            deserializer.deserialize_any(StrictU64Visitor).map(Some)
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(Some(value))
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            StrictU64Visitor.visit_i64(value).map(Some)
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            StrictU64Visitor.visit_str(value).map(Some)
        }
    }

    struct StrictU64Visitor;

    impl Visitor<'_> for StrictU64Visitor {
        type Value = u64;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a non-negative integer or integer string")
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(value)
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            u64::try_from(value)
                .map_err(|_| E::custom(format!("negative integer '{value}' is invalid for u64")))
        }

        fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            if !value.is_finite() {
                return Err(E::custom(format!(
                    "non-finite float '{value}' is forbidden"
                )));
            }
            Err(E::custom(format!(
                "floating-point value '{value}' is not a valid u64 integer"
            )))
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            let trimmed = value.trim();
            if is_forbidden_non_finite_token(trimmed) {
                return Err(E::custom(format!(
                    "non-finite string '{trimmed}' is forbidden"
                )));
            }
            trimmed
                .parse::<u64>()
                .map_err(|err| E::custom(format!("invalid u64 string '{trimmed}': {err}")))
        }
    }

    deserializer.deserialize_option(OptU64Visitor)
}

// ======================================================================
// Unified Envelope & Error Payloads (mirroring sidecar_api/schemas.py)
// ======================================================================

/// Raw response envelope matching `sidecar_api.schemas.ApiResponse[T]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawApiResponse<T> {
    pub ok: bool,
    pub source: Option<String>,
    pub volume_unit: String,
    pub fetched_at: DateTime<Utc>,
    pub upstream_commit: Option<String>,
    #[serde(default)]
    pub missing_fields: Vec<String>,
    pub data: Option<T>,
}

/// Structured per-provider error entry matching `ProviderErrorDetail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawProviderErrorDetail {
    pub provider: String,
    pub error: String,
}

/// HTTP 502 error payload matching `UpstreamFailureResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawUpstreamFailureResponse {
    pub ok: bool,
    pub error: String,
    pub source: Option<String>,
    pub volume_unit: String,
    pub fetched_at: DateTime<Utc>,
    pub upstream_commit: Option<String>,
    #[serde(default)]
    pub missing_fields: Vec<String>,
    #[serde(default)]
    pub provider_errors: Vec<RawProviderErrorDetail>,
}

/// Health payload matching `HealthData`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawHealthData {
    pub status: String,
    #[serde(default)]
    pub loaded_fetchers: Vec<String>,
    pub upstream_commit: Option<String>,
    pub reloaded_at: Option<DateTime<Utc>>,
}

// ======================================================================
// Endpoint Payloads
// ======================================================================

/// Realtime quote matching `RealtimeQuoteData`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawRealtimeQuote {
    pub code: String,
    pub name: Option<String>,
    pub market: Option<String>,
    pub currency: Option<String>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub price: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub change_pct: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub change_amount: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub open_price: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub high: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub low: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub pre_close: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_u64")]
    pub volume: Option<u64>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub amount: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub volume_ratio: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub turnover_rate: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub amplitude: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub pe_ratio: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub pb_ratio: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub total_mv: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub circ_mv: Option<Decimal>,
    pub provider_timestamp: Option<String>,
    pub quote_date: Option<String>,
    pub is_stale: Option<bool>,
    pub stale_seconds: Option<i64>,
    pub fallback_from: Option<String>,
    pub data_quality: Option<String>,
}

/// Single historical daily bar matching `DailyBarItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawDailyBar {
    pub date: String,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub open: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub high: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub low: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub close: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_u64")]
    pub volume: Option<u64>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub amount: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub pct_chg: Option<Decimal>,
}

/// Daily bars collection matching `DailyBarsData`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawDailyBarsData {
    pub code: String,
    pub count: usize,
    #[serde(default)]
    pub bars: Vec<RawDailyBar>,
}

/// Single daily capital flow observation (nullable `main_net_inflow`, never zero-filled).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawDailyCapitalFlow {
    pub date: String,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub main_net_inflow: Option<Decimal>,
}

/// Capital flow payload matching `CapitalFlowData`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawCapitalFlowData {
    pub code: String,
    pub status: Option<String>,
    #[serde(default)]
    pub stock_flow: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub daily_flows: Vec<RawDailyCapitalFlow>,
    #[serde(default)]
    pub sector_rankings: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub source_chain: Vec<BTreeMap<String, serde_json::Value>>,
    #[serde(default)]
    pub errors: Vec<String>,
}

/// ETF daily share change entry matching `EtfShareChangeItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawEtfShareChangeItem {
    pub date: Option<String>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub shares: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub share_change: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub share_change_pct: Option<Decimal>,
}

/// ETF metrics payload matching `EtfMetricsData`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawEtfMetricsData {
    pub code: String,
    pub name: Option<String>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub price: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub iopv: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub premium_discount_rate: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub latest_shares: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub total_mv: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub circ_mv: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_u64")]
    pub volume: Option<u64>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub amount: Option<Decimal>,
    #[serde(default)]
    pub recent_share_changes: Vec<RawEtfShareChangeItem>,
    #[serde(default)]
    pub errors: Vec<String>,
}

/// Two-market margin balance payload matching `MarginBalanceData`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawMarginBalanceData {
    pub trade_date: Option<String>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub sse_margin_balance: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub szse_margin_balance: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub total_margin_balance: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub margin_securities_balance: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub total_margin_trading_balance: Option<Decimal>,
}

/// Broad-based index valuation payload matching `IndexValuationData`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawIndexValuationData {
    pub code: String,
    pub name: Option<String>,
    pub trade_date: Option<String>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub pe_ttm: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub pe_static: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub pe_percentile: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub pb: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_decimal")]
    pub pb_percentile: Option<Decimal>,
    #[serde(default = "default_none", deserialize_with = "deserialize_opt_u64")]
    pub sample_count: Option<u64>,
    pub margin_balance: Option<RawMarginBalanceData>,
    #[serde(default)]
    pub errors: Vec<String>,
}
