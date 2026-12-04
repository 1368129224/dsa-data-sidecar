//! Portfolio TOML configuration and runtime environment loader for `dsa-engine-hub`.
//!
//! Strictly obeys AGENTS.md Rule #7: zero `f32`/`f64` fields anywhere — all
//! weights, prices, and risk thresholds are stored as exact [`Decimal`].

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use dsa_ta_engine::{classify_instrument_type, InstrumentType, TaEngineConfig};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default sidecar base URL when `DSA_SIDECAR_URL` is unset.
pub const DEFAULT_SIDECAR_URL: &str = "http://127.0.0.1:18080";

/// Errors returned while loading or validating [`HubConfig`].
#[derive(Debug, Error)]
pub enum HubConfigError {
    #[error("failed to read portfolio config file '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse portfolio TOML '{path}': {source}")]
    TomlParse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error("invalid portfolio configuration: {0}")]
    Validation(String),
}

/// Strategic role of a holding inside the 80/20 Core-Satellite framework.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldingRole {
    /// Core broad-base ETF anchor (80% sleeve).
    CoreEtf,
    /// Satellite tactical swing / high-beta ETF or stock (20% sleeve).
    SatelliteSwing,
}

/// Engine filesystem paths, cache lookback windows, and HTTP client parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineSettings {
    #[serde(default = "default_db_path")]
    pub db_path: PathBuf,
    #[serde(default = "default_report_dir")]
    pub report_dir: PathBuf,
    #[serde(default = "default_incremental_days")]
    pub incremental_days: u32,
    #[serde(default = "default_full_history_days")]
    pub full_history_days: u32,
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_secs: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            db_path: default_db_path(),
            report_dir: default_report_dir(),
            incremental_days: default_incremental_days(),
            full_history_days: default_full_history_days(),
            connect_timeout_secs: default_connect_timeout_secs(),
            request_timeout_secs: default_request_timeout_secs(),
            max_retries: default_max_retries(),
        }
    }
}

fn default_db_path() -> PathBuf {
    PathBuf::from("./data/dsa_hub.db")
}
fn default_report_dir() -> PathBuf {
    PathBuf::from("./reports")
}
const fn default_incremental_days() -> u32 {
    5
}
const fn default_full_history_days() -> u32 {
    250
}
const fn default_connect_timeout_secs() -> u64 {
    5
}
const fn default_request_timeout_secs() -> u64 {
    15
}
const fn default_max_retries() -> u32 {
    2
}

/// 80/20 Core-Satellite target portfolio allocation constraints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationConfig {
    pub core_target_pct: Decimal,
    pub satellite_target_pct: Decimal,
    pub max_single_satellite_pct: Decimal,
}

impl Default for AllocationConfig {
    fn default() -> Self {
        Self {
            core_target_pct: Decimal::from(80),
            satellite_target_pct: Decimal::from(20),
            max_single_satellite_pct: Decimal::from(10),
        }
    }
}

/// Risk threshold profile scoped to either `CoreEtf` or `SatelliteSwing`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleRiskConfig {
    pub chase_bias_ma5_limit_pct: Decimal,
    pub box_breakdown_stop_pct: Decimal,
    pub etf_high_premium_veto_pct: Decimal,
    pub undervalued_pe_percentile_pct: Decimal,
    pub drawdown_batches_pct: [Decimal; 3],
}

/// Pair of risk profiles for the two portfolio sleeves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleRiskProfiles {
    pub core_etf: RoleRiskConfig,
    pub satellite_swing: RoleRiskConfig,
}

impl Default for RoleRiskProfiles {
    fn default() -> Self {
        Self {
            core_etf: RoleRiskConfig {
                chase_bias_ma5_limit_pct: Decimal::from(5),
                box_breakdown_stop_pct: Decimal::from(8),
                etf_high_premium_veto_pct: Decimal::new(8, 1),
                undervalued_pe_percentile_pct: Decimal::from(30),
                drawdown_batches_pct: [Decimal::from(4), Decimal::from(8), Decimal::from(12)],
            },
            satellite_swing: RoleRiskConfig {
                chase_bias_ma5_limit_pct: Decimal::from(5),
                box_breakdown_stop_pct: Decimal::from(5),
                etf_high_premium_veto_pct: Decimal::new(8, 1),
                undervalued_pe_percentile_pct: Decimal::from(30),
                drawdown_batches_pct: [Decimal::from(8), Decimal::from(14), Decimal::from(20)],
            },
        }
    }
}

impl RoleRiskProfiles {
    /// Return the default risk profile for a given [`HoldingRole`].
    #[must_use]
    pub const fn for_role(&self, role: HoldingRole) -> &RoleRiskConfig {
        match role {
            HoldingRole::CoreEtf => &self.core_etf,
            HoldingRole::SatelliteSwing => &self.satellite_swing,
        }
    }
}

/// Individual security / ETF entry tracked in `portfolio.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldingConfig {
    pub code: String,
    pub name: String,
    pub role: HoldingRole,
    pub benchmark_index: Option<String>,
    pub target_weight_pct: Decimal,
    #[serde(default)]
    pub shares: u64,
    pub avg_cost: Option<Decimal>,
    pub instrument_type_override: Option<InstrumentType>,
    pub chase_bias_ma5_limit_pct: Option<Decimal>,
    pub box_breakdown_stop_pct: Option<Decimal>,
    pub etf_high_premium_veto_pct: Option<Decimal>,
}

impl HoldingConfig {
    /// Resolve the effective [`InstrumentType`] for this holding.
    #[must_use]
    pub fn resolved_instrument_type(&self) -> InstrumentType {
        let fallback_override = match (self.instrument_type_override, self.role) {
            (Some(explicit), _) => Some(explicit),
            (None, HoldingRole::CoreEtf) => {
                let detected = classify_instrument_type(&self.code, None);
                if detected.is_etf() {
                    Some(detected)
                } else {
                    Some(InstrumentType::BroadBaseEtf)
                }
            }
            (None, HoldingRole::SatelliteSwing) => None,
        };
        classify_instrument_type(&self.code, fallback_override)
    }

    /// Build a [`TaEngineConfig`] combining the holding's role profile with per-holding overrides.
    #[must_use]
    pub fn effective_ta_config(&self, profiles: &RoleRiskProfiles) -> TaEngineConfig {
        let base = profiles.for_role(self.role);
        TaEngineConfig {
            instrument_type_override: Some(self.resolved_instrument_type()),
            chase_bias_ma5_limit_pct: self
                .chase_bias_ma5_limit_pct
                .unwrap_or(base.chase_bias_ma5_limit_pct),
            box_breakdown_stop_pct: self
                .box_breakdown_stop_pct
                .unwrap_or(base.box_breakdown_stop_pct),
            etf_high_premium_veto_pct: self
                .etf_high_premium_veto_pct
                .unwrap_or(base.etf_high_premium_veto_pct),
            undervalued_pe_percentile_pct: base.undervalued_pe_percentile_pct,
        }
    }
}

/// Top-level TOML portfolio configuration document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortfolioConfig {
    #[serde(default)]
    pub engine: EngineSettings,
    #[serde(default)]
    pub allocation: AllocationConfig,
    #[serde(default)]
    pub risk: RoleRiskProfiles,
    #[serde(default)]
    pub holdings: Vec<HoldingConfig>,
}

impl PortfolioConfig {
    /// Load and validate a `PortfolioConfig` from a TOML file on disk.
    pub fn from_toml_file(path: impl AsRef<Path>) -> Result<Self, HubConfigError> {
        let path_ref = path.as_ref();
        let raw = fs::read_to_string(path_ref).map_err(|source| HubConfigError::Io {
            path: path_ref.to_path_buf(),
            source,
        })?;
        let parsed: Self = toml::from_str(&raw).map_err(|source| HubConfigError::TomlParse {
            path: path_ref.to_path_buf(),
            source,
        })?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Validate structural invariants (80/20 allocation sum == 100%, valid codes & weights).
    pub fn validate(&self) -> Result<(), HubConfigError> {
        let hundred = Decimal::from(100);
        let alloc_sum = self.allocation.core_target_pct + self.allocation.satellite_target_pct;
        if alloc_sum != hundred {
            return Err(HubConfigError::Validation(format!(
                "core_target_pct ({}) + satellite_target_pct ({}) must equal 100",
                self.allocation.core_target_pct, self.allocation.satellite_target_pct
            )));
        }
        if self.engine.incremental_days == 0 || self.engine.full_history_days == 0 {
            return Err(HubConfigError::Validation(
                "engine.incremental_days and engine.full_history_days must be > 0".to_owned(),
            ));
        }
        for h in &self.holdings {
            if h.code.trim().is_empty() {
                return Err(HubConfigError::Validation(
                    "holding code cannot be empty".to_owned(),
                ));
            }
            if h.target_weight_pct.is_sign_negative() || h.target_weight_pct > hundred {
                return Err(HubConfigError::Validation(format!(
                    "holding '{}' target_weight_pct ({}) must be in [0, 100]",
                    h.code, h.target_weight_pct
                )));
            }
            if let Some(cost) = h.avg_cost {
                if cost <= Decimal::ZERO {
                    return Err(HubConfigError::Validation(format!(
                        "holding '{}' avg_cost ({cost}) must be > 0",
                        h.code
                    )));
                }
            }
        }
        Ok(())
    }
}

fn trim_non_empty(raw: Option<String>) -> Option<String> {
    raw.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Runtime service endpoints & optional credentials loaded from environment variables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeEnvConfig {
    /// Base URL of the Python market-data sidecar (`DSA_SIDECAR_URL`).
    pub sidecar_url: String,
    /// OpenAI-compatible LLM API base URL (`LLM_API_BASE`).
    pub llm_api_base: Option<String>,
    /// OpenAI-compatible LLM API key (`LLM_API_KEY`). If unset, falls back to Markdown templates.
    pub llm_api_key: Option<String>,
    /// LLM model identifier (`LLM_MODEL`).
    pub llm_model: Option<String>,
    /// Optional notification webhook URL (`WEBHOOK_URL`).
    pub webhook_url: Option<String>,
}

impl RuntimeEnvConfig {
    /// Read runtime environment variables with safe defaults.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| env::var(key).ok())
    }

    /// Build [`RuntimeEnvConfig`] from an arbitrary key-value lookup function.
    #[must_use]
    pub fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        Self {
            sidecar_url: trim_non_empty(lookup("DSA_SIDECAR_URL"))
                .unwrap_or_else(|| DEFAULT_SIDECAR_URL.to_owned()),
            llm_api_base: trim_non_empty(lookup("LLM_API_BASE")),
            llm_api_key: trim_non_empty(lookup("LLM_API_KEY")),
            llm_model: trim_non_empty(lookup("LLM_MODEL")),
            webhook_url: trim_non_empty(lookup("WEBHOOK_URL")),
        }
    }
}

/// Complete hub configuration combining `portfolio.toml` and environment variables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubConfig {
    pub portfolio: PortfolioConfig,
    pub env: RuntimeEnvConfig,
}

impl HubConfig {
    /// Load portfolio TOML from `path` and pair it with [`RuntimeEnvConfig::from_env`].
    pub fn load(path: impl AsRef<Path>) -> Result<Self, HubConfigError> {
        let portfolio = PortfolioConfig::from_toml_file(path)?;
        let env = RuntimeEnvConfig::from_env();
        Ok(Self { portfolio, env })
    }
}
