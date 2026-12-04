//! `dsa-engine-hub`: Full-stack Rust orchestration hub connecting the Python
//! market-data sidecar, `dsa-validator`, and `dsa-ta-engine`.

pub mod client;
pub mod config;

pub use client::{
    SidecarClient, SidecarClientConfig, SidecarClientError, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_INITIAL_BACKOFF, DEFAULT_MAX_RETRIES, DEFAULT_REQUEST_TIMEOUT,
};
pub use config::{
    AllocationConfig, EngineSettings, HoldingConfig, HoldingRole, HubConfig, HubConfigError,
    PortfolioConfig, RoleRiskConfig, RoleRiskProfiles, RuntimeEnvConfig, DEFAULT_SIDECAR_URL,
};
