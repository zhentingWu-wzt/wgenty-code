---
comet_change: token-usage-stats
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-15-token-usage-stats
status: final
---

## Context

wgenty-code 的 token 统计目前只存在于内存中的 `TokenCounter`：运行时由各 LLM 调用点累加，并在 `TurnContext` / `RuntimeEvent::UsageUpdate` 中推送给界面。进程退出后数据即丢失，没有跨会话历史，也无法按厂商、模型、session 聚合；同时 `ApiClient` 的调用方分散在主循环、subagent、compaction、memory、RLM、web_fetch、voice、knowledge、MCP sampling 等路径，部分调用（如直连 `ApiClient::chat`）并不经过主循环的 `TokenCounter`。

本设计为 wgenty-code 新增本地的持久化用量账本与统一统计查询层，并让 CLI、daemon API、Web UI、TUI 基于同一账本和聚合语义展示全局与会话级用量。跨 agent（Claude Code / wgenty-code）对比、LiteLLM gateway 接入与预算控制不在本次范围内。

## Goals / Non-Goals

**Goals**

- 记录每次**收到 provider usage** 的 LLM 调用的 token 拆分、估算费用与归因元数据（时间、session、用途/agent、厂商、模型、可选项目路径），provider 未报告 usage 时不生成记录。
- 归因上下文可传播：同一 session 跨模型切换保持同一 session 标识；subagent、compaction、memory、RLM 等调用能按用途区分；无法归因的调用记为明确 sentinel，不丢弃。
- 本地持久化（重启后可查）、并发写入不丢失；支持全局与 session 汇总、按 provider/model/session 分组与时间/维度过滤。
- 定价解析优先级明确：用户 `settings` 中 endpoint 的 `pricing` 覆盖 > 内置 LiteLLM 定价快照（按厂商+模型匹配）> unknown（费用为 `null`，绝不记为 0）。缓存单价未定义时沿用输入单价。
- CLI、daemon 受保护 API、Web UI、TUI 共享同一查询/聚合实现，同一过滤条件下结果一致；既有 per-turn 与缓存展示语义不变。

**Non-Goals**

- 不保存提示词、消息、工具输出、模型响应正文、API key 或认证头。
- 不接入或修改 LiteLLM gateway/fork，不做跨 agent 对比，不做 LiteLLM spend log 导入导出。
- 不做预算拦截/告警，不做云端同步、团队/多用户账本，不做历史数据回溯补录，不做到期自动清理。
- 不改动 `TokenCounter` 的现有统计口径与展示格式。

## Decisions

### 1. 新增加载于进程内的用量模块与本地 SQLite 账本

新增 `src/usage/` 模块，包含：

- `ledger.rs`：账本存储与写入。
- `pricing.rs`：定价快照加载、配置覆盖解析、费用计算。
- `attribution.rs`：`UsageContext`、`UsagePurpose` 与归因传播。
- `query.rs`：过滤条件、分组、汇总的共享实现（CLI/daemon/Web/TUI 唯一聚合入口）。
- `mod.rs`：对外导出的 `UsageLedger`、`UsageRecorder` 句柄与轻量记录接口。

账本位于 wgenty 全局数据目录下的 `usage.db`（与 `settings.json` 同一 home 解析逻辑，遵循 `WGENTY_HOME` 覆盖）。使用已有 `rusqlite` 依赖；连接初始化启用 WAL、`busy_timeout`，并通过 `PRAGMA user_version` 做幂等迁移（与 `src/transcript/store.rs` 现有模式一致）。数据库在首次写入或查询时自动创建，无需用户初始化。

表结构（append-only，记录不可变）：

```sql
CREATE TABLE IF NOT EXISTS usage_events (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    occurred_at_ms   INTEGER NOT NULL,        -- UTC 毫秒
    session_id       TEXT    NOT NULL,        -- 真实 session id 或 UNATTRIBUTED_SESSION
    purpose          TEXT    NOT NULL,        -- main / subagent / compaction / ...
    agent            TEXT,                    -- 可选的 agent 名称/角色
    provider         TEXT    NOT NULL,
    model            TEXT    NOT NULL,
    input_tokens     INTEGER NOT NULL,        -- 总输入（含缓存读/写，按现有 Usage 口径）
    uncached_input_tokens INTEGER NOT NULL,   -- input - cache_read - cache_write（下限 0）
    cache_read_tokens INTEGER NOT NULL,
    cache_write_tokens INTEGER NOT NULL,
    output_tokens    INTEGER NOT NULL,
    total_tokens     INTEGER NOT NULL,
    cost_usd         REAL,                    -- NULL 表示 unknown
    pricing_source   TEXT    NOT NULL,        -- config / builtin / unknown
    project_path     TEXT
);
```

索引：`(occurred_at_ms)`、`(session_id, occurred_at_ms)`、`(provider, model)`，以覆盖时间范围、会话与维度查询。

写入采用专用后台写入线程 + 队列（每条记录独立事务提交），调用方记录操作是 best-effort：入队/写入失败只写 `tracing::warn!`，不改变 LLM 调用返回值；进程优雅退出时 flush 队列。SQLite WAL 与 `busy_timeout` 保证 CLI/daemon 多进程并发读写；测试覆盖并发 subagent 写入不丢记录。若后台通道不可用，退化为同步 `INSERT` 后仍失败才丢弃并记录日志。

### 2. 记录边界与 exactly-once

记录统一经过 `UsageRecorder::record(UsageEvent)`，由**产生最终 Usage 的边界**调用一次：

- **非流式**：`ApiClient::chat`（及 `ApiLlmPort::chat_completion` 所走的同一路径）在响应转换后，若 `Usage` 存在则立即记录。这样覆盖所有直接调用 `chat()` 的入口（voice、RLM planner/classifier/pipeline、web_fetch、knowledge、MCP sampling、teams/subagent 等）以及非流式回退路径。
- **流式**：在 SSE 解析得到最终 `usage` 的消费点记录。主循环统一收口在 `run_agent_loop_inner` 的 `result.usage` 分支（覆盖 daemon run loop、headless、subagent 与本地 TUI）；TUI 本地直连流式适配器与 daemon 兼容直通代理（`handlers/chat.rs`）使用共享的 `record_stream_usage`/SSE usage tee 辅助函数，不修改原始字节流。
- 为避免流式回退到非流式时重复计数，`StreamResult`/`ChatCompletion` 携带 `usage_recorded: bool` 标记：`ApiClient::chat` 记账后置 true，`loop_.rs` 仅对未记账的 `usage` 记录；流式路径记为 false 并由流式消费点记录后置 true。所有路径最多写入一条记录。
- 无 usage 的响应（`usage: None` 或流中未出现 usage chunk）不创建记录，也不写入任何估算值。
- `ApiClient` 在构造时绑定该次调用所属的 `UsageContext`；记录使用请求实际生效的 `ModelEndpoint`（name/provider/model）与设置解析后的 provider，而不是调用方猜测。

### 3. 归因模型与上下文传播

定义：

```rust
pub struct UsageContext {
    pub session_id: Option<String>, // None => 未归属
    pub purpose: UsagePurpose,      // Main / Subagent / Compaction / Memory / RlmPlanner / ...
    pub agent: Option<String>,
    pub project_path: Option<String>,
}
```

- 每个 `ApiClient::new` 调用点通过 builder（`ApiClient::with_usage_context(ctx)`）显式传入上下文，避免依赖隐式全局状态在 async 任务间漂移；`UsageLedger` 本身通过进程级共享句柄（`OnceLock`/`Arc`）注入，未初始化时记录为空操作（例如测试环境），不失败。
- 主循环：session id 来自现有运行/会话上下文（daemon `run_loop`、headless session id、TUI session id），purpose = `main`；模型切换不改变 session id。
- subagent：**始终使用启动它的父 session id 作为记录中的 `session_id`**，即使 subagent 内部生成/持有独立的 child session id，也不得用 child id 替代或记成独立 session；purpose = `subagent`，`agent` 记录子代理名称/角色（可得时），从而在 `s1` 汇总中计入这些调用且可按用途/agent 区分。`teams/subagent.rs`、`subagent_loop.rs` 在构造 `ApiClient`/流式消费上下文时显式传入父 session 上下文（含嵌套 subagent 时沿父链向上传递同一个父 session）。
- compaction/memory/RLM/其他：在各调用点标注真实用途；无法获取 session 的调用写入 `session_id = "__unattributed__"`，仍计入全局汇总；`project_path` 取当前工作目录（取得时）。
- session summary 需要 session 稳定标识；当前 headless 每次运行生成的 UUID、daemon session id 与 TUI session id 直接沿用，不引入新的 session 概念。

### 4. 定价解析策略

- **配置覆盖**：`settings.models` 中实际生效 endpoint 的 `pricing: Option<ModelPricing>` 优先，复用现有 `ModelPricing::call_cost(uncached_input, cache_read, cache_write, output)` 计算（单位 USD/1M tokens）；pricing_source = `config`。
- **内置快照**：从 LiteLLM `model_prices_and_context_window.json`（MIT）提取并压缩为 `src/usage/pricing_snapshot.json`，仅保留所需字段：模型 key → `provider`、`input_cost_per_token`、`output_cost_per_token`、`cache_read_input_token_cost`、`cache_creation_input_token_cost`（统一换算为 USD/1M tokens）；随附 `src/usage/Pricing.LICENSE`（LiteLLM MIT 许可与来源/版本/生成日期说明）。快照通过 `include_str!` 编译进二进制，首次使用时用 `OnceLock` 解析为 map，不引入构建时网络依赖。
- 匹配顺序：规范化 provider + model（大小写/厂商前缀如 `anthropic/` 归一化；endpoint 未声明 provider 时若 model 在快照中唯一匹配则采用，不唯一则视为 unknown）先做精确匹配；快照的 `sample_spec` 等非真实模型条目不参与匹配。命中则 pricing_source = `builtin`。
- 未能匹配任何价格 → `cost_usd = NULL`，`pricing_source = "unknown"`；token 计数仍完整记录。不得回退为 0。
- 计算四类 token：`uncached_input = max(input_tokens - cache_read_tokens - cache_write_tokens, 0)`，费用 = `uncached_input * input_price + cache_read * cache_read_price + cache_write * cache_write_price + output * output_price`；缓存单价缺失时回退到 input_price，与现有配置语义一致。
- 定价解析在记录时完成并固化到该行（`cost_usd`、`pricing_source`），之后查询不再重算，保证历史结果稳定。

### 5. 聚合查询语义

`query.rs` 定义共享类型：

- `UsageFilter { since: Option<i64>, until: Option<i64>, session_id: Option<String>, provider: Option<String>, model: Option<String> }`；过滤条件以 AND 组合。
- `GroupBy { None, Provider, Model, Session }`（未知值在 CLI/API 入口校验并报错）。
- `UsageAggregate { calls, input_tokens, uncached_input_tokens, cache_read_tokens, cache_write_tokens, output_tokens, total_tokens, cost_usd: Option<f64>, unknown_cost_calls }`。
- `UsageSummary { totals: UsageAggregate, groups: Vec<UsageGroup { key, aggregate }> }`。

聚合规则：所有分组与总计统一由同一 SQL 条件/聚合函数计算；分组按 `total_tokens DESC, key ASC` 稳定排序。费用聚合仅在组内**全部**调用都有已知费用时为数值总和；只要包含任一 `cost_usd = NULL` 的调用，该组 `cost_usd = null` 且 `unknown_cost_calls > 0`（避免把不完整费用显示成确定值）。无匹配记录时返回调用次数/token 全 0、`cost_usd = Some(0.0)`、`unknown_cost_calls = 0`，即空账本显示 `$0.00` 而不是 unknown；仅当匹配到未知定价调用时费用为 null。分组为空时返回空数组，不报错。
- 时间参数在入口解析：接受 RFC3339 或 `YYYY-MM-DD`（按 UTC 解析），非法格式返回错误/400；API 与 CLI 共用同一解析函数，范围采用闭区间 `occurred_at_ms >= since` 且 `<= until`，日期形式的 `until` 取当天 23:59:59.999 UTC，RFC3339 按精确时刻。

### 6. 各展示面接入

- **CLI**：在 `src/cli/mod.rs` 新增 `usage` 子命令（clap），参数 `--session`、`--group-by provider|model|session`、`--provider`、`--model`、`--since`、`--until`、`--json`。直接打开本地账本调用 `query.rs`（不要求 daemon 运行）。文本输出表格含 calls/input/cache/read/write/output/cost；费用 null 显示 `—`（unknown）。非法参数非零退出并输出错误；空账本输出零值结果退出码 0。`--json` 输出 `{totals, groups}`，保持字段稳定。
- **daemon API**：在受保护路由（`src/daemon/routes.rs` 的 `/api/v1` 路由，沿用现有鉴权中间件）新增 `GET /api/v1/usage/summary`，解析 `group_by`、`session_id`、`provider`、`model`、`since`、`until`；非法参数返回 400 及错误信息；无数据返回 200 零值 JSON。handler 复用 `AppState` 中的共享 `UsageLedger` 与 `query.rs`；未指定 `group_by` 时返回 totals 且 `groups: []`。
- **Web UI**：新增用量统计页，通过 `/api/v1/usage/summary` 拉取数据，提供总计卡片与 provider/model/session 切换标签、时间范围筛选、空状态；费用为 null 显示 `—`，与 `$0.00` 区分。会话视图新增当前会话用量汇总（以 `session_id` 调同一 API），在收到新的 TurnContext usage 事件后失效并刷新；不修改既有 per-turn/cache 展示组件语义。
- **TUI**：保留现有 per-turn 输入/输出与缓存徽标；新增会话累计 token 与（已知时）估算费用展示。daemon 在每轮结束时用账本对当前 session 做一次汇总，将其纳入 TurnContext/会话事件 payload（或由 TUI 调 `/api/v1/usage/summary?session_id=...`）；TUI 收到更新即刷新，无需重启。本地 TUI 模式直接查询本地账本。费用 unknown 时仅显示 token 或 `—`，不显示 `$0`。
- 跨面一致性由共用 `query.rs` 与同一 `usage.db` 保证；测试覆盖 CLI 与 API、session 视图与全局 session 分组数值一致。

## Risks / Trade-offs

- **流式/非流式重复计数或漏记**：通过 `usage_recorded` 标记和统一 `record_stream_usage` 辅助函数控制 exactly-once；需要为每条 LLM 调用路径编写测试（主循环流式、非流式回退、直接 `chat()`、TUI 本地流、daemon 代理）。
- **归因上下文遗漏**：`ApiClient::new` 站点多，遗漏会落入 `__unattributed__`；该降级不丢数据且可查询，但会降低 session 精度。实施时一次性盘点所有构造点并用测试/搜索确认。
- **并发 SQLite 写入**：多进程（daemon 与 CLI 同时运行）依赖 WAL + busy_timeout；高并发下可能出现短暂 busy，记录线程重试/退化为日志告警，不让请求失败。极端情况下写失败会丢失该条记录，符合“记账失败不影响请求”的取舍，并需监控日志。
- **定价快照时效与匹配准确性**：快照是静态数据，新模型或 provider 别名可能匹配不到而显示 unknown；通过配置 pricing 覆盖和明确的 unknown 展示缓解。快照更新需人工/脚本刷新并保留 MIT 声明。
- **费用聚合 null 语义**：只要组内存在 unknown 调用就整体返回 null，可能让少量未知模型导致整组费用不显示；换来不会误导为完整成本，UI 同时显示 `unknown_cost_calls` 供判断。若未来需要部分费用，可保留已知小计字段扩展。
- **数据库增长与隐私**：元数据可能包含项目路径；仅本机存储、不记录对话内容。自动清理不在本次范围，长期使用需注意 DB 体积（预留 future retention 策略）。
- **Web/TUI 实时性**：会话视图刷新依赖 TurnContext 事件或显式请求；事件丢失时下一次打开/刷新仍从账本读到正确值。

## Migration Plan

- 无旧账本或旧格式数据需要迁移。`usage.db` 首次访问时按 `PRAGMA user_version` 创建 schema 并执行幂等迁移；未来 schema 变更通过递增 `user_version` 追加。
- 不回溯补录历史会话；启用后仅统计新的 LLM 调用。旧版本数据文件留在原有会话/transcript 存储中，不受影响。
- 部署/回滚：功能为增量模块；回滚只需移除记录钩子与路由/界面入口，`usage.db` 可保留或删除，不影响现有会话、设置与 transcript。`settings` 无需新增必填字段，现有配置完全兼容。
- 验证：单元测试覆盖定价解析（config/builtin/unknown/缓存回退）、token 拆分（含 cache_creation）、聚合与过滤/分组、空结果、并发写入与流式/非流式去重；集成测试覆盖 CLI 输出/JSON/非法参数、daemon 鉴权与 400/空数据、TurnContext 会话汇总；界面测试覆盖未知费用显示与空状态。

## Open Questions

（无。范围、数据模型、定价来源、记录边界与展示面已在 Open 阶段确认；跨 agent 对比留待后续独立变更/实验。）
