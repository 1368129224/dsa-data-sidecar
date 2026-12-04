//! Async HTTP client (`SidecarClient`) bridging Python `dsa-data-sidecar`
//! endpoints directly into `dsa-validator` domain validators.
//!
//! Features:
//! - Configurable connect & request timeouts (`reqwest` + `rustls-tls`)
//! - Exponential backoff retries (default up to 2 retries on transient errors / 502-504)
//! - Structured HTTP 502 (`RawUpstreamFailureResponse`) decoding for circuit breaking
//! - Direct validation bridge for all 6 sidecar GET endpoints

use std::time::Duration;

use chrono::NaiveDate;
use dsa_validator::{
    validate_capital_flow, validate_daily_bars, validate_etf_metrics, validate_index_valuation,
    validate_realtime_quote, RawApiResponse, RawCapitalFlowData, RawDailyBarsData,
    RawEtfMetricsData, RawHealthData, RawIndexValuationData, RawRealtimeQuote,
    RawSecurityBundleInput, RawUpstreamFailureResponse, SecurityValidationBundle,
    ValidatedBarsResult, ValidatedCapitalFlow, ValidatedEtfMetricsResult,
    ValidatedIndexValuationResult, ValidatedRealtimeQuoteResult, ValidatorError,
};
use reqwest::{Client, StatusCode, Url};
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::time::sleep;
use tracing::{debug, warn};

/// Default HTTP connect timeout (5 seconds).
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Default HTTP total request timeout (15 seconds).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Default retry budget (at most 2 retries after the initial attempt).
pub const DEFAULT_MAX_RETRIES: u32 = 2;
/// Default initial exponential backoff delay (200 ms -> 400 ms).
pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(200);

/// Errors emitted by [`SidecarClient`].
#[derive(Debug, Error)]
pub enum SidecarClientError {
    #[error("invalid sidecar base URL '{0}'")]
    InvalidBaseUrl(String),

    #[error("failed to build HTTP client: {0}")]
    ClientBuild(#[source] reqwest::Error),

    #[error("HTTP transport error calling '{endpoint}': {source}")]
    HttpTransport {
        endpoint: String,
        #[source]
        source: reqwest::Error,
    },

    /// Structured HTTP 502 Bad Gateway returned when all upstream Python fetchers failed.
    #[error("sidecar upstream failure (HTTP 502) on '{endpoint}': {}", failure.error)]
    UpstreamBadGateway {
        endpoint: String,
        failure: Box<RawUpstreamFailureResponse>,
    },

    #[error("unexpected HTTP {status} from '{endpoint}': {body}")]
    UnexpectedHttpStatus {
        endpoint: String,
        status: u16,
        body: String,
    },

    #[error("failed to decode JSON from '{endpoint}': {message}")]
    JsonDecode { endpoint: String, message: String },

    #[error("sidecar response failed validation: {0}")]
    Validation(#[from] ValidatorError),
}

/// Configuration for [`SidecarClient`].
#[derive(Debug, Clone)]
pub struct SidecarClientConfig {
    pub base_url: String,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_retries: u32,
    pub initial_backoff: Duration,
}

impl SidecarClientConfig {
    /// Create a default client config targeting `base_url`.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_retries: DEFAULT_MAX_RETRIES,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
        }
    }
}

/// Async HTTP client for the 6 standard `dsa-data-sidecar` endpoints.
#[derive(Debug, Clone)]
pub struct SidecarClient {
    base_url: Url,
    http: Client,
    max_retries: u32,
    initial_backoff: Duration,
}

impl SidecarClient {
    /// Construct a new [`SidecarClient`] with `rustls-tls`, timeouts, and retry settings.
    pub fn new(config: SidecarClientConfig) -> Result<Self, SidecarClientError> {
        let normalized = config.base_url.trim().trim_end_matches('/');
        let base_url = Url::parse(&format!("{normalized}/"))
            .map_err(|_| SidecarClientError::InvalidBaseUrl(config.base_url.clone()))?;

        let http = Client::builder()
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .build()
            .map_err(SidecarClientError::ClientBuild)?;

        Ok(Self {
            base_url,
            http,
            max_retries: config.max_retries,
            initial_backoff: config.initial_backoff,
        })
    }

    /// Return the normalized base URL of the sidecar server.
    #[must_use]
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    fn build_url(&self, path: &str, query: &[(&str, String)]) -> Result<Url, SidecarClientError> {
        let trimmed = path.trim_start_matches('/');
        let mut url = self
            .base_url
            .join(trimmed)
            .map_err(|_| SidecarClientError::InvalidBaseUrl(path.to_owned()))?;
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }
        Ok(url)
    }

    /// Execute a GET request with exponential backoff retries (up to `max_retries`)
    /// and structured HTTP 502 error parsing.
    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, SidecarClientError> {
        let url = self.build_url(path, query)?;
        let endpoint = path.to_owned();
        let total_attempts = self.max_retries.saturating_add(1);

        for attempt in 0..total_attempts {
            debug!(
                endpoint = %endpoint,
                attempt = attempt + 1,
                total_attempts,
                "calling sidecar endpoint"
            );

            let response = match self.http.get(url.clone()).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    let retryable = err.is_timeout() || err.is_connect() || err.is_request();
                    if retryable && attempt + 1 < total_attempts {
                        let backoff = self.backoff_for_attempt(attempt);
                        warn!(
                            endpoint = %endpoint,
                            attempt = attempt + 1,
                            backoff_ms = backoff.as_millis(),
                            error = %err,
                            "transient HTTP transport error; retrying"
                        );
                        sleep(backoff).await;
                        continue;
                    }
                    return Err(SidecarClientError::HttpTransport {
                        endpoint,
                        source: err,
                    });
                }
            };

            let status = response.status();
            let body =
                response
                    .text()
                    .await
                    .map_err(|source| SidecarClientError::HttpTransport {
                        endpoint: endpoint.clone(),
                        source,
                    })?;

            if status.is_success() {
                return serde_json::from_str::<T>(&body).map_err(|err| {
                    SidecarClientError::JsonDecode {
                        endpoint,
                        message: err.to_string(),
                    }
                });
            }

            let is_retryable_status = matches!(
                status,
                StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            );

            if is_retryable_status && attempt + 1 < total_attempts {
                let backoff = self.backoff_for_attempt(attempt);
                warn!(
                    endpoint = %endpoint,
                    status = status.as_u16(),
                    attempt = attempt + 1,
                    backoff_ms = backoff.as_millis(),
                    "retryable sidecar HTTP error; backing off"
                );
                sleep(backoff).await;
                continue;
            }

            if status == StatusCode::BAD_GATEWAY {
                if let Ok(failure) = serde_json::from_str::<RawUpstreamFailureResponse>(&body) {
                    return Err(SidecarClientError::UpstreamBadGateway {
                        endpoint,
                        failure: Box::new(failure),
                    });
                }
            }

            return Err(SidecarClientError::UnexpectedHttpStatus {
                endpoint,
                status: status.as_u16(),
                body,
            });
        }

        unreachable!("retry loop always returns on the final attempt")
    }

    fn backoff_for_attempt(&self, attempt: u32) -> Duration {
        let multiplier = 1_u32.checked_shl(attempt.min(10)).unwrap_or(1024);
        self.initial_backoff.saturating_mul(multiplier)
    }

    // ------------------------------------------------------------------
    // 1. GET /health
    // ------------------------------------------------------------------

    /// Call `GET /health` to verify sidecar availability and inspect loaded fetchers.
    pub async fn health(&self) -> Result<RawApiResponse<RawHealthData>, SidecarClientError> {
        self.get_json("/health", &[]).await
    }

    // ------------------------------------------------------------------
    // 2. GET /v1/quote/realtime
    // ------------------------------------------------------------------

    /// Fetch raw `GET /v1/quote/realtime?code=...` response envelope.
    pub async fn get_raw_realtime_quote(
        &self,
        code: &str,
    ) -> Result<RawApiResponse<RawRealtimeQuote>, SidecarClientError> {
        self.get_json("/v1/quote/realtime", &[("code", code.to_owned())])
            .await
    }

    /// Fetch and validate a realtime quote through `dsa_validator::validate_realtime_quote`.
    pub async fn fetch_realtime_quote(
        &self,
        code: &str,
    ) -> Result<ValidatedRealtimeQuoteResult, SidecarClientError> {
        let raw = self.get_raw_realtime_quote(code).await?;
        Ok(validate_realtime_quote(&raw)?)
    }

    // ------------------------------------------------------------------
    // 3. GET /v1/bars/daily
    // ------------------------------------------------------------------

    /// Fetch raw `GET /v1/bars/daily` response envelope.
    pub async fn get_raw_daily_bars(
        &self,
        code: &str,
        start_date: Option<&str>,
        end_date: Option<&str>,
        days: u32,
    ) -> Result<RawApiResponse<RawDailyBarsData>, SidecarClientError> {
        let mut query = vec![("code", code.to_owned()), ("days", days.to_string())];
        if let Some(start) = start_date {
            query.push(("start_date", start.to_owned()));
        }
        if let Some(end) = end_date {
            query.push(("end_date", end.to_owned()));
        }
        self.get_json("/v1/bars/daily", &query).await
    }

    /// Fetch and validate daily OHLCV bars through `dsa_validator::validate_daily_bars`.
    pub async fn fetch_daily_bars(
        &self,
        code: &str,
        start_date: Option<&str>,
        end_date: Option<&str>,
        days: u32,
    ) -> Result<ValidatedBarsResult, SidecarClientError> {
        let raw = self
            .get_raw_daily_bars(code, start_date, end_date, days)
            .await?;
        Ok(validate_daily_bars(&raw)?)
    }

    // ------------------------------------------------------------------
    // 4. GET /v1/capital-flow
    // ------------------------------------------------------------------

    /// Fetch raw `GET /v1/capital-flow` response envelope.
    pub async fn get_raw_capital_flow(
        &self,
        code: &str,
        budget_seconds: Option<u32>,
    ) -> Result<RawApiResponse<RawCapitalFlowData>, SidecarClientError> {
        let mut query = vec![("code", code.to_owned())];
        if let Some(budget) = budget_seconds {
            query.push(("budget_seconds", budget.to_string()));
        }
        self.get_json("/v1/capital-flow", &query).await
    }

    /// Fetch and validate capital flow against `active_bar_dates` via `dsa_validator::validate_capital_flow`.
    pub async fn fetch_capital_flow(
        &self,
        code: &str,
        active_bar_dates: &[NaiveDate],
        budget_seconds: Option<u32>,
    ) -> Result<ValidatedCapitalFlow, SidecarClientError> {
        let raw = self.get_raw_capital_flow(code, budget_seconds).await?;
        Ok(validate_capital_flow(&raw, active_bar_dates)?)
    }

    // ------------------------------------------------------------------
    // 5. GET /v1/etf/metrics
    // ------------------------------------------------------------------

    /// Fetch raw `GET /v1/etf/metrics` response envelope.
    pub async fn get_raw_etf_metrics(
        &self,
        code: &str,
        days: Option<u32>,
    ) -> Result<RawApiResponse<RawEtfMetricsData>, SidecarClientError> {
        let mut query = vec![("code", code.to_owned())];
        if let Some(d) = days {
            query.push(("days", d.to_string()));
        }
        self.get_json("/v1/etf/metrics", &query).await
    }

    /// Fetch and validate ETF IOPV/share metrics through `dsa_validator::validate_etf_metrics`.
    pub async fn fetch_etf_metrics(
        &self,
        code: &str,
        days: Option<u32>,
    ) -> Result<ValidatedEtfMetricsResult, SidecarClientError> {
        let raw = self.get_raw_etf_metrics(code, days).await?;
        Ok(validate_etf_metrics(&raw)?)
    }

    // ------------------------------------------------------------------
    // 6. GET /v1/index/valuation
    // ------------------------------------------------------------------

    /// Fetch raw `GET /v1/index/valuation` response envelope.
    pub async fn get_raw_index_valuation(
        &self,
        code: &str,
    ) -> Result<RawApiResponse<RawIndexValuationData>, SidecarClientError> {
        self.get_json("/v1/index/valuation", &[("code", code.to_owned())])
            .await
    }

    /// Fetch and validate index PE/PB valuation & two-market margin balance via `dsa_validator::validate_index_valuation`.
    pub async fn fetch_index_valuation(
        &self,
        code: &str,
    ) -> Result<ValidatedIndexValuationResult, SidecarClientError> {
        let raw = self.get_raw_index_valuation(code).await?;
        Ok(validate_index_valuation(&raw)?)
    }

    // ------------------------------------------------------------------
    // Aggregate Bundle Bridge
    // ------------------------------------------------------------------

    /// Fetch daily bars + optional auxiliary endpoints and validate into one [`SecurityValidationBundle`].
    ///
    /// Optional sub-endpoints degrade gracefully on upstream 502/transport errors
    /// (logged as warnings) so a single missing auxiliary feed does not block
    /// core K-line analysis.
    pub async fn fetch_security_bundle(
        &self,
        code: &str,
        days: u32,
        include_etf_metrics: bool,
        benchmark_index: Option<&str>,
    ) -> Result<SecurityValidationBundle, SidecarClientError> {
        let raw_bars = self.get_raw_daily_bars(code, None, None, days).await?;

        let raw_quote = match self.get_raw_realtime_quote(code).await {
            Ok(q) => Some(q),
            Err(err) => {
                warn!(code = %code, error = %err, "realtime quote fetch degraded; continuing without quote");
                None
            }
        };

        let raw_flow = if include_etf_metrics {
            None
        } else {
            match self.get_raw_capital_flow(code, None).await {
                Ok(cf) => Some(cf),
                Err(err) => {
                    warn!(code = %code, error = %err, "capital flow fetch degraded; continuing without flow");
                    None
                }
            }
        };

        let raw_etf = if include_etf_metrics {
            match self.get_raw_etf_metrics(code, Some(5)).await {
                Ok(m) => Some(m),
                Err(err) => {
                    warn!(code = %code, error = %err, "ETF metrics fetch degraded; continuing without ETF metrics");
                    None
                }
            }
        } else {
            None
        };

        let raw_val = match benchmark_index {
            Some(idx_code) => match self.get_raw_index_valuation(idx_code).await {
                Ok(v) => Some(v),
                Err(err) => {
                    warn!(code = %code, index = %idx_code, error = %err, "index valuation fetch degraded");
                    None
                }
            },
            None => None,
        };

        let bundle = SecurityValidationBundle::validate(RawSecurityBundleInput {
            daily_bars: &raw_bars,
            realtime_quote: raw_quote.as_ref(),
            capital_flow: raw_flow.as_ref(),
            etf_metrics: raw_etf.as_ref(),
            index_valuation: raw_val.as_ref(),
        })?;

        Ok(bundle)
    }
}
