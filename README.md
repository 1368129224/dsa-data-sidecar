# dsa-data-sidecar

一个纯市场行情 HTTP 侧车服务（Sidecar），从 [`ZhuLinsen/daily_stock_analysis`](https://github.com/ZhuLinsen/daily_stock_analysis) 的 `data_provider/` 独立解耦抽取而来，专为下游量化/分析服务（如 Rust 交易/研究引擎）提供稳定、多源容灾、严格空值语义且可自动跟踪上游反爬修复的统一行情接口。

---

## 核心架构与设计原则

```mermaid
flowchart LR
    Rust["下游服务 (Rust reqwest + rust_decimal)"]
    Sidecar["dsa-sidecar (FastAPI 同步线程池 :8000 -> 127.0.0.1:18080)"]
    Manager["DataFetcherManager + Baostock RLock"]
    EtfExt["sidecar_api/etf_ext.py (AkShare ETF IOPV / 估值 / 两融)"]
    Daemon["dsa-sync-daemon (APScheduler 03:30 Asia/Shanghai)"]
    Upstream["GitHub: ZhuLinsen/daily_stock_analysis (data_provider/)"]

    Rust -->|HTTP JSON| Sidecar
    Sidecar --> Manager
    Sidecar --> EtfExt
    Daemon -->|稀疏拉取 + AST 解耦 + 三道门禁| Upstream
    Daemon -->|原子替换 + POST /internal/reload| Sidecar
```

项目严格遵循 [AGENTS.md](AGENTS.md) 六大架构约束：

1. **纯粹职责边界**：仅保留行情数据源层与 HTTP 接口，绝不引入原仓库 `src/`、LLM 客户端（`litellm` / `openai`）、推送机器人或技术指标计算逻辑。
2. **严格空值保留（Strict Null Preservation）**：所有 `np.nan`、`pd.NA`、`NaT`、`inf` / `-inf` 及占位符（如 `"--"`）均严格序列化为 JSON `null`，并上报至 `missing_fields`，严禁 `.fillna(0)` 污染金融数值。
3. **成交量单位显式统一**：历史日线与实时行情的股票/ETF `volume` 统一标准化为 **`shares`（股）**（结合 `amount / price` 交叉校验自动完成东财等“手 -> 股”换算），每个响应信封固定声明 `"volume_unit": "shares"` 与 `"source"`。
4. **并发与线程安全**：全部 HTTP 路由采用同步 `def`（由 FastAPI 线程池调度），`baostock` 全局 socket 会话及模块热重载均由全局 `threading.RLock` 保护。
5. **前向兼容配置解耦**：`SidecarConfig`（基于 `pydantic-settings`）实现了 `__getattr__` 容错兜底——未来上游新增未知配置项时返回 `None` 并记录 `WARNING` 日志，绝不抛 `AttributeError`。
6. **三道门禁自动同步**：`scripts/sync_upstream.py` 在隔离临时沙盒中完成稀疏克隆、AST 导入重写，并依次通过 `py_compile`、`import data_provider` 冒烟测试、`pytest tests/test_sidecar_contracts.py` 契约回归三道门禁后，才会备份并原子替换 `./data_provider/`。

---

## 快速启动（Docker Compose 一键部署）

### 1. 准备环境变量

```bash
cp .env.example .env
# 按需填写 TUSHARE_TOKEN / TICKPLUS_API_KEY / SIDECAR_INTERNAL_TOKEN / SYNC_ALERT_WEBHOOK 等
```

> 建议务必将 `SIDECAR_INTERNAL_TOKEN` 修改为高强度随机密钥；`docker-compose.yml` 通过 `env_file: .env` 注入配置（不将 `.env` 作为单文件卷挂载）。

### 2. 一键构建并启动双服务

```bash
docker compose up -d --build
```

启动后将协同运行两个容器（共享同一镜像与 `./data_provider`、`./.upstream_commit`、`./.backup`、`./logs` 持久化卷）：

- **`dsa-sidecar`**：运行 `uvicorn sidecar_api.main:app --host 0.0.0.0 --port 8000 --workers 1`，端口仅绑定宿主机回环地址 `127.0.0.1:18080:8000`，并内置基于 `/health` 的 `healthcheck`。
- **`dsa-sync-daemon`**：等待 `dsa-sidecar` 健康后启动，按 `Asia/Shanghai` 每日 `03:30`（可通过 `SYNC_CRON_HOUR` / `SYNC_CRON_MINUTE` 调整）自动同步上游 `data_provider/` 并经内网 `http://dsa-sidecar:8000/internal/reload` 触发热重载。

### 3. 本地验证健康状态

```bash
curl -s http://127.0.0.1:18080/health | python3 -m json.tool
```

### 4. 本地虚拟环境开发（可选）

```bash
python3 -m venv .venv
.venv/bin/pip install -r requirements.txt
.venv/bin/uvicorn sidecar_api.main:app --host 127.0.0.1 --port 18080 --workers 1
```

---

## 手动同步与热重载命令

```bash
# 1. 预演模式：稀疏拉取 + AST 解耦 + 跑完三道门禁，不修改本地 ./data_provider
python3 scripts/sync_upstream.py --dry-run

# 2. 即使 .upstream_commit 无变化也强制验证一次三道门禁
python3 scripts/sync_upstream.py --dry-run --force

# 3. 执行同步并在门禁通过后触发侧车热重载（需加载 .env 中的 SIDECAR_INTERNAL_TOKEN）
python3 scripts/sync_upstream.py --reload-url http://127.0.0.1:18080/internal/reload

# 4. 在 Docker Compose 环境中手动执行一次同步
docker compose exec dsa-sync-daemon python scripts/sync_upstream.py --reload-url http://dsa-sidecar:8000/internal/reload

# 5. 单独触发侧车模块热重载（回环地址或携带 X-Internal-Token）
curl -X POST http://127.0.0.1:18080/internal/reload \
  -H "X-Internal-Token: ${SIDECAR_INTERNAL_TOKEN}"
```

同步失败时绝不会修改 `./data_provider` 与 `.upstream_commit`，并在配置了 `SYNC_ALERT_WEBHOOK` 时自动推送 JSON 告警；成功替换时旧代码自动备份至 `.backup/<old_sha>`（默认保留最近 5 份）。此外，仓库内置 [.github/workflows/sync-upstream.yml](.github/workflows/sync-upstream.yml)，每日北京时间 `03:30`（UTC `19:30`）或手动 `workflow_dispatch` 自动检测上游更新并创建 Pull Request。

---

## HTTP API 一览

所有成功响应统一包裹在 `ApiResponse<T>` 信封中；当某路由所有上游数据源均失败时，统一返回 **HTTP 502** 与 `provider_errors` 明细供下游熔断判断。

| 方法 | 路径 | 说明 | 关键参数 |
| :--- | :--- | :--- | :--- |
| `GET` | `/health` | 健康检查、已加载 Fetcher 列表及 `.upstream_commit` | 无 |
| `GET` | `/v1/quote/realtime` | 实时行情快照（`volume` 标准化为 `shares`） | `code`（如 `600519`, `510300`, `HK00700`, `AAPL`） |
| `GET` | `/v1/bars/daily` | 历史日 K 线 OHLCV（严格空值保留） | `code`, `start_date`, `end_date`, `days` (默认 `30`) |
| `GET` | `/v1/capital-flow` | 个股资金流向与板块排名 | `code`, `budget_seconds` |
| `GET` | `/v1/etf/metrics` | 场内 ETF 实时 IOPV、折溢价率及近期场内份额变化 | `code`（如 `563360`, `159915`）, `days` (默认 `5`) |
| `GET` | `/v1/index/valuation` | 宽基指数 PE/PB、历史百分位及两市最新融资余额 | `code`（如 `000300`, `000905`, `399006`） |
| `POST` | `/internal/reload` | 鉴权后 `importlib.reload` 并原子重建 `DataFetcherManager` | Header `X-Internal-Token` 或回环地址 |

---

## 下游 Rust 对接示例（`reqwest` + `rust_decimal`）

### 1. JSON 响应示例

**成功响应（`GET /v1/bars/daily?code=600519&days=2`，缺失值严格为 `null`）：**

```json
{
  "ok": true,
  "source": "EfinanceFetcher",
  "volume_unit": "shares",
  "fetched_at": "2026-12-03T12:00:00Z",
  "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
  "missing_fields": ["amount"],
  "data": {
    "code": "600519",
    "count": 2,
    "bars": [
      {
        "date": "2026-12-02",
        "open": 1510.0,
        "high": 1528.5,
        "low": 1502.0,
        "close": 1522.0,
        "volume": 2480000,
        "amount": 3774560000.0,
        "pct_chg": 0.79
      },
      {
        "date": "2026-12-03",
        "open": 1523.0,
        "high": 1535.0,
        "low": 1518.0,
        "close": 1530.5,
        "volume": 2615000,
        "amount": null,
        "pct_chg": 0.56
      }
    ]
  }
}
```

**全源失败熔断响应（`HTTP 502 Bad Gateway`）：**

```json
{
  "ok": false,
  "error": "All daily bar providers failed for 600519",
  "source": null,
  "volume_unit": "shares",
  "fetched_at": "2026-12-03T12:00:05Z",
  "upstream_commit": "603c6efd8cca3cac45d2a52d2522779000ec1b10",
  "missing_fields": [],
  "provider_errors": [
    { "provider": "EfinanceFetcher", "error": "timeout" },
    { "provider": "BaostockFetcher", "error": "socket closed" }
  ]
}
```

### 2. Rust `Cargo.toml` 依赖

```toml
[dependencies]
reqwest = { version = "0.12", features = ["json"] }
rust_decimal = { version = "1.36", features = ["serde-with-float"] }
serde = { version = "1.0", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
```

### 3. Rust 结构体与调用客户端

```rust
use reqwest::StatusCode;
use rust_decimal::Decimal;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct ApiResponse<T> {
    pub ok: bool,
    pub source: Option<String>,
    pub volume_unit: String, // 恒为 "shares"
    pub fetched_at: String,
    pub upstream_commit: Option<String>,
    pub missing_fields: Vec<String>,
    pub data: Option<T>,
}

#[derive(Debug, Deserialize)]
pub struct ProviderErrorDetail {
    pub provider: String,
    pub error: String,
}

#[derive(Debug, Deserialize)]
pub struct UpstreamFailureResponse {
    pub ok: bool,
    pub error: String,
    pub provider_errors: Vec<ProviderErrorDetail>,
}

#[derive(Debug, Deserialize)]
pub struct RealtimeQuoteData {
    pub code: String,
    pub name: Option<String>,
    pub price: Option<Decimal>,
    pub change_pct: Option<Decimal>,
    pub volume: Option<i64>, // 单位：shares (股)
    pub amount: Option<Decimal>,
    pub turnover_rate: Option<Decimal>,
    pub pe_ratio: Option<Decimal>,
    pub pb_ratio: Option<Decimal>,
}

#[derive(Debug, Deserialize)]
pub struct DailyBarItem {
    pub date: String,
    pub open: Option<Decimal>,
    pub high: Option<Decimal>,
    pub low: Option<Decimal>,
    pub close: Option<Decimal>,
    pub volume: Option<i64>, // 单位：shares (股)
    pub amount: Option<Decimal>,
    pub pct_chg: Option<Decimal>,
}

#[derive(Debug, Deserialize)]
pub struct DailyBarsData {
    pub code: String,
    pub count: usize,
    pub bars: Vec<DailyBarItem>,
}

#[derive(Debug, Deserialize)]
pub struct EtfShareChangeItem {
    pub date: Option<String>,
    pub shares: Option<Decimal>,
    pub share_change: Option<Decimal>,
    pub share_change_pct: Option<Decimal>,
}

#[derive(Debug, Deserialize)]
pub struct EtfMetricsData {
    pub code: String,
    pub name: Option<String>,
    pub price: Option<Decimal>,
    pub iopv: Option<Decimal>,
    pub premium_discount_rate: Option<Decimal>,
    pub latest_shares: Option<Decimal>,
    pub volume: Option<i64>,
    pub recent_share_changes: Vec<EtfShareChangeItem>,
}

pub async fn fetch_daily_bars(
    client: &reqwest::Client,
    code: &str,
    days: u32,
) -> Result<ApiResponse<DailyBarsData>, String> {
    let url = format!(
        "http://127.0.0.1:18080/v1/bars/daily?code={code}&days={days}"
    );
    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;

    if resp.status() == StatusCode::BAD_GATEWAY {
        let failure: UpstreamFailureResponse = resp.json().await.map_err(|e| e.to_string())?;
        return Err(format!(
            "Upstream circuit-break (502): {} | details={:?}",
            failure.error, failure.provider_errors
        ));
    }

    let envelope: ApiResponse<DailyBarsData> = resp
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    assert_eq!(envelope.volume_unit, "shares");
    Ok(envelope)
}
```

---

## 版权与开源协议

本项目中的 `data_provider/` 数据获取策略层衍生自开源项目 [`ZhuLinsen/daily_stock_analysis`](https://github.com/ZhuLinsen/daily_stock_analysis)，遵循原仓库 **MIT License**（Copyright (c) 2026 ZhuLinsen），完整许可文本见 [LICENSE](LICENSE)。
