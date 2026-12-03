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
