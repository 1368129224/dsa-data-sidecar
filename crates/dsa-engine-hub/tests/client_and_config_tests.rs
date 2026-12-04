use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use chrono::NaiveDate;
use dsa_engine_hub::{
    HoldingRole, PortfolioConfig, RuntimeEnvConfig, SidecarClient, SidecarClientConfig,
    SidecarClientError, DEFAULT_SIDECAR_URL,
};
use dsa_ta_engine::InstrumentType;
use dsa_validator::{CompletenessLevel, Shares, ValidatorError};
use pretty_assertions::assert_eq;
use rust_decimal::Decimal;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal literal")
}

#[test]
fn loads_portfolio_example_toml_and_resolves_role_risk_profiles() {
    let example_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("config")
        .join("portfolio.example.toml");

    let cfg = PortfolioConfig::from_toml_file(&example_path).expect("valid example TOML");
    assert_eq!(cfg.allocation.core_target_pct, dec("80"));
    assert_eq!(cfg.allocation.satellite_target_pct, dec("20"));
    assert_eq!(cfg.holdings.len(), 4);

    // Core ETF 563360 inherits core_etf risk profile (box stop 8%)
    let h_563360 = &cfg.holdings[0];
    assert_eq!(h_563360.code, "563360");
    assert_eq!(h_563360.role, HoldingRole::CoreEtf);
    let ta_563360 = h_563360.effective_ta_config(&cfg.risk);
    assert_eq!(ta_563360.box_breakdown_stop_pct, dec("8.0"));
    assert_eq!(
        ta_563360.instrument_type_override,
        Some(InstrumentType::BroadBaseEtf)
    );

    // Satellite swing 600519 applies per-holding chase_bias override (4.5%) and satellite stop (5.0%)
    let h_600519 = &cfg.holdings[3];
    assert_eq!(h_600519.code, "600519");
    assert_eq!(h_600519.role, HoldingRole::SatelliteSwing);
    let ta_600519 = h_600519.effective_ta_config(&cfg.risk);
    assert_eq!(ta_600519.chase_bias_ma5_limit_pct, dec("4.5"));
    assert_eq!(ta_600519.box_breakdown_stop_pct, dec("5.0"));
    assert_eq!(
        ta_600519.instrument_type_override,
        Some(InstrumentType::Stock)
    );

    // Invalid allocation sum (!= 100) must fail validation
    let mut bad = cfg;
    bad.allocation.core_target_pct = dec("70");
    assert!(bad.validate().is_err());
}

#[test]
fn runtime_env_config_parses_all_env_vars_and_applies_defaults() {
    let defaults = RuntimeEnvConfig::from_lookup(|_| None);
    assert_eq!(defaults.sidecar_url, DEFAULT_SIDECAR_URL);
    assert_eq!(defaults.llm_api_base, None);
    assert_eq!(defaults.llm_api_key, None);
    assert_eq!(defaults.llm_model, None);
    assert_eq!(defaults.webhook_url, None);

    let populated = RuntimeEnvConfig::from_lookup(|key| match key {
        "DSA_SIDECAR_URL" => Some(" http://127.0.0.1:28080 ".to_owned()),
        "LLM_API_BASE" => Some("https://api.example.com/v1".to_owned()),
        "LLM_API_KEY" => Some("sk-test-key".to_owned()),
        "LLM_MODEL" => Some("gpt-4o-mini".to_owned()),
        "WEBHOOK_URL" => Some("   ".to_owned()),
        _ => None,
    });
    assert_eq!(populated.sidecar_url, "http://127.0.0.1:28080");
    assert_eq!(
        populated.llm_api_base.as_deref(),
        Some("https://api.example.com/v1")
    );
    assert_eq!(populated.llm_api_key.as_deref(), Some("sk-test-key"));
    assert_eq!(populated.llm_model.as_deref(), Some("gpt-4o-mini"));
    assert_eq!(populated.webhook_url, None);
}

#[tokio::test]
async fn sidecar_client_calls_all_six_endpoints_and_bridges_validator() {
    let server = MockServer::start().await;

    // 1. /health
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "source": "sidecar",
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:30:00Z",
            "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
            "missing_fields": [],
            "data": {
                "status": "ok",
                "loaded_fetchers": ["EfinanceFetcher", "AkshareFetcher", "BaostockFetcher"],
                "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
                "reloaded_at": "2026-12-04T01:00:00Z"
            }
        })))
        .mount(&server)
        .await;

    // 2. /v1/quote/realtime
    Mock::given(method("GET"))
        .and(path("/v1/quote/realtime"))
        .and(query_param("code", "563360"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "source": "akshare_em",
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:30:00Z",
            "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
            "missing_fields": [],
            "data": {
                "code": "563360",
                "name": "中证A500ETF",
                "price": 1.05,
                "volume": 50000000,
                "amount": 52500000.0,
                "volume_ratio": 1.15,
                "turnover_rate": 2.5,
                "pe_ratio": 13.8,
                "pb_ratio": 1.45
            }
        })))
        .mount(&server)
        .await;

    // 3. /v1/bars/daily
    Mock::given(method("GET"))
        .and(path("/v1/bars/daily"))
        .and(query_param("code", "563360"))
        .and(query_param("days", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "source": "EfinanceFetcher",
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:30:00Z",
            "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
            "missing_fields": [],
            "data": {
                "code": "563360",
                "count": 1,
                "bars": [{
                    "date": "2026-12-03",
                    "open": 1.04,
                    "high": 1.06,
                    "low": 1.03,
                    "close": 1.05,
                    "volume": 50000000,
                    "amount": 52500000.0,
                    "pct_chg": 0.96
                }]
            }
        })))
        .mount(&server)
        .await;

    // 4. /v1/capital-flow
    Mock::given(method("GET"))
        .and(path("/v1/capital-flow"))
        .and(query_param("code", "600519"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "source": "akshare",
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:30:00Z",
            "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
            "missing_fields": [],
            "data": {
                "code": "600519",
                "status": "ok",
                "stock_flow": {},
                "daily_flows": [
                    {"date": "2026-12-03", "main_net_inflow": 123456.78}
                ],
                "sector_rankings": {},
                "source_chain": [],
                "errors": []
            }
        })))
        .mount(&server)
        .await;

    // 5. /v1/etf/metrics
    Mock::given(method("GET"))
        .and(path("/v1/etf/metrics"))
        .and(query_param("code", "563360"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "source": "akshare.fund_etf_spot_em",
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:30:00Z",
            "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
            "missing_fields": [],
            "data": {
                "code": "563360",
                "name": "中证A500ETF",
                "price": 1.05,
                "iopv": 1.048,
                "premium_discount_rate": 0.19,
                "latest_shares": 14000000000.0,
                "volume": 50000000,
                "amount": 52500000.0,
                "recent_share_changes": [],
                "errors": []
            }
        })))
        .mount(&server)
        .await;

    // 6. /v1/index/valuation
    Mock::given(method("GET"))
        .and(path("/v1/index/valuation"))
        .and(query_param("code", "000300"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "source": "akshare.stock_index_pe_lg",
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:30:00Z",
            "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
            "missing_fields": [],
            "data": {
                "code": "000300",
                "name": "沪深300",
                "trade_date": "2026-12-03",
                "pe_ttm": 12.1,
                "pe_percentile": 28.5,
                "pb": 1.32,
                "pb_percentile": 24.0,
                "sample_count": 2500,
                "margin_balance": {
                    "trade_date": "2026-12-02",
                    "sse_margin_balance": 900000000000.0,
                    "szse_margin_balance": 850000000000.0,
                    "total_margin_balance": 1750000000000.0
                },
                "errors": []
            }
        })))
        .mount(&server)
        .await;

    let mut cfg = SidecarClientConfig::new(server.uri());
    cfg.initial_backoff = Duration::from_millis(10);
    let client = SidecarClient::new(cfg).expect("valid client");

    let health = client.health().await.expect("health ok");
    assert!(health.ok);
    assert_eq!(health.data.unwrap().loaded_fetchers.len(), 3);

    let quote = client
        .fetch_realtime_quote("563360")
        .await
        .expect("quote ok");
    assert_eq!(quote.quote.price, dec("1.05"));
    assert_eq!(quote.quote.volume, Some(Shares::new(50_000_000)));
    assert_eq!(quote.report.completeness, CompletenessLevel::Complete);

    let bars = client
        .fetch_daily_bars("563360", None, None, 5)
        .await
        .expect("bars ok");
    assert_eq!(bars.bars.len(), 1);
    assert_eq!(bars.bars[0].close, Some(dec("1.05")));

    let cf = client
        .fetch_capital_flow(
            "600519",
            &[NaiveDate::from_ymd_opt(2026, 12, 3).unwrap()],
            None,
        )
        .await
        .expect("capital flow ok");
    assert_eq!(cf.daily_flows.len(), 1);

    let etf = client
        .fetch_etf_metrics("563360", Some(5))
        .await
        .expect("etf metrics ok");
    assert_eq!(etf.metrics.iopv, Some(dec("1.048")));

    let val = client
        .fetch_index_valuation("000300")
        .await
        .expect("index valuation ok");
    assert_eq!(val.valuation.pe_ttm, Some(dec("12.1")));
    assert_eq!(val.report.completeness, CompletenessLevel::Complete);
}

#[tokio::test]
async fn sidecar_client_retries_transient_502_and_parses_persistent_502_and_unit_mismatch() {
    let server = MockServer::start().await;

    // Transient 502 once, then 200 OK -> retry succeeds
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(502).set_body_json(serde_json::json!({
            "ok": false,
            "error": "transient failure",
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:30:00Z",
            "provider_errors": [{"provider": "efinance", "error": "timeout"}]
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "source": "sidecar",
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:30:01Z",
            "data": {"status": "ok", "loaded_fetchers": ["AkshareFetcher"]}
        })))
        .mount(&server)
        .await;

    // Persistent 502 on /v1/bars/daily -> structured UpstreamBadGateway after 2 retries (3 total calls)
    Mock::given(method("GET"))
        .and(path("/v1/bars/daily"))
        .and(query_param("code", "FAIL01"))
        .respond_with(ResponseTemplate::new(502).set_body_json(serde_json::json!({
            "ok": false,
            "error": "All daily bar providers failed for FAIL01",
            "source": null,
            "volume_unit": "shares",
            "fetched_at": "2026-12-04T01:30:02Z",
            "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
            "missing_fields": [],
            "provider_errors": [
                {"provider": "EfinanceFetcher", "error": "timeout"},
                {"provider": "BaostockFetcher", "error": "socket closed"}
            ]
        })))
        .expect(3) // initial attempt + 2 retries
        .mount(&server)
        .await;

    // Unit mismatch ("lots") bridged to ValidatorError::UnitMismatch
    Mock::given(method("GET"))
        .and(path("/v1/quote/realtime"))
        .and(query_param("code", "LOTS01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "source": "efinance",
            "volume_unit": "lots",
            "fetched_at": "2026-12-04T01:30:02Z",
            "data": {"code": "LOTS01", "price": 10.0, "volume": 100}
        })))
        .mount(&server)
        .await;

    let mut cfg = SidecarClientConfig::new(server.uri());
    cfg.initial_backoff = Duration::from_millis(5);
    cfg.max_retries = 2;
    let client = SidecarClient::new(cfg).expect("valid client");

    // 1. Transient 502 recovered via retry
    let h = client.health().await.expect("recovered after 1 retry");
    assert!(h.ok);

    // 2. Persistent 502 parsed structurally with provider_errors
    let err = client
        .fetch_daily_bars("FAIL01", None, None, 30)
        .await
        .expect_err("persistent 502 must error");
    match err {
        SidecarClientError::UpstreamBadGateway { failure, .. } => {
            assert!(!failure.ok);
            assert_eq!(failure.provider_errors.len(), 2);
            assert_eq!(failure.provider_errors[0].provider, "EfinanceFetcher");
        }
        other => panic!("expected UpstreamBadGateway, got {other:?}"),
    }

    // 3. Unit mismatch propagated cleanly from dsa-validator
    let unit_err = client
        .fetch_realtime_quote("LOTS01")
        .await
        .expect_err("lots unit must fail validation");
    assert!(matches!(
        unit_err,
        SidecarClientError::Validation(ValidatorError::UnitMismatch { .. })
    ));
}
