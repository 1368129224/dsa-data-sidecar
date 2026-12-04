# Project: dsa-data-sidecar Architectural Rules

## Core Constraints
1. **Scope Boundary**: This repository is a pure market-data HTTP sidecar extracted from `daily_stock_analysis/data_provider`. NEVER import or recreate `src/`, LLM clients (`litellm`, `openai`), notification bots, or technical indicator calculators.
2. **Strict Null Preservation**: When converting `pandas.DataFrame` or dict records to JSON/Pydantic models, ALWAYS convert `np.nan`, `pd.NA`, `NaT`, and `inf/-inf` to `None` (`null` in JSON). NEVER call `.fillna(0)` or substitute default magic numbers.
3. **Unit Explicitness**: Normalize stock/ETF `volume` consistently to `shares` (股) across historical bars and realtime quotes, and explicitly include `"volume_unit": "shares"` and `"source": "<fetcher_name>"` in every API response envelope.
4. **Thread Safety**: Legacy fetchers like `baostock` (global socket login session) and `pytdx` are NOT async/coroutine-safe. Wrap `DataFetcherManager` calls in synchronous FastAPI endpoints (threadpool) and guard `baostock` invocations with a `threading.RLock`.
5. **Forward-Compatible Config Decoupling**: All configuration needed by `data_provider/*` must come from `sidecar_api/config.py`. Implement `__getattr__` fallback on `SidecarConfig` returning `None` (with a warning log) for unknown attributes so future upstream fetcher patches never crash with `AttributeError`.
6. **Gated Upstream Sync**: Any automated upstream sync script under `scripts/` MUST rewrite `src.` imports in an isolated staging directory and pass `py_compile`, import smoke tests, and `pytest` before touching `./data_provider/`.

## Verification Commands
- Syntax check: `python3 -m py_compile data_provider/*.py sidecar_api/*.py`
- Contract & sync tests: `pytest -q`
## Rust Core Engine Rules (Cargo Workspace)
7. **Zero Float Money/Price**: Inside `crates/*`, NEVER use `f32`/`f64` to store prices, NAV/IOPV, percentages, or capital flows. ALWAYS use `rust_decimal::Decimal` (with `serde-with-float` for JSON boundary parsing).
8. **No Silent Defaulting in Rust**: NEVER use `#[serde(default)]` on numeric market fields to turn JSON `null` into `0`. Map nullable upstream fields to `Option<Decimal>` / `Option<u64>` and transition incomplete windows into `WindowMetric::Incomplete` or `WindowMetric::Unavailable`.
9. **Unit Type Safety**: Represent stock/ETF volume exclusively via `Shares(pub u64)` newtype after verifying `volume_unit == "shares"`.
10. **Rust Quality Gate**: Every Rust change MUST pass `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace`.

## Rust Technical Analysis Engine Rules (crates/dsa-ta-engine)
11. **Active Bars Only**: Always filter `ValidatedBar` slices to `BarStatus::Active` before computing MA, EMA, MACD, RSI, Bollinger Bands, ATR, or Donchian Channels so suspended zero-volume days never distort rolling windows.
12. **Formula Parity with A-Share Software & Pandas**:
    - EMA MUST use `alpha = 2 / (N + 1)` initialized at `EMA_0 = Close_0` (matching `pandas.Series.ewm(span=N, adjust=False).mean()`).
    - MACD histogram MUST be `(DIF - DEA) * 2`.
    - RSI MUST use Wilder smoothing `alpha = 1 / N` (matching A-share `SMA(X, N, 1)`).
    - Bollinger Bands std dev MUST use sample standard deviation (`ddof = 1`, dividing by `N - 1`).
13. **Deterministic Risk Vetoes**: Never emit `Buy` or `StrongBuy` when `bias_ma5 > 5.0%` (`ChaseRiskVeto`), and never fabricate scores for `WindowMetric::Incomplete` dimensions.

## Full-Stack Hub & Orchestration Rules (`dsa-engine-hub`)
15. **Incremental Cache & Self-Healing**: Store only `ValidatedBar` records in SQLite (WAL mode). On routine runs, fetch `incremental_days` (default 5) with overlap; if `dsa-validator` emits `CorporateActionFlag::SuspectedExDividend` OR cached previous close diverges from newly fetched QFQ close by `> 0.01%`, automatically purge that symbol's bar cache and refetch `full_history_days` (250 days).
16. **LLM Read-Only Narration**: When invoking OpenAI-compatible LLM APIs, pass the serialized `ActionableContextPack` JSON as the single source of truth. If `LLM_API_KEY` is unset or the LLM API times out, gracefully fall back to deterministic Markdown template rendering so daily reports NEVER fail.
17. **MCP Protocol Purity**: In `dsa-hub mcp` mode, stdout MUST carry ONLY valid newline-delimited JSON-RPC 2.0 messages; route ALL `tracing` logs strictly to `stderr` or log files.
