---
change: token-usage-stats
design-doc: openspec/changes/token-usage-stats/design.md
base-ref: 79a9e6fba4cb331975d789f87a0bc20398d504a0
archived-with: 2026-12-15-token-usage-stats
---
# token-usage-stats 实施计划

<!-- comet-task-authority: openspec/changes/token-usage-stats/tasks.md -->

**目标：** 为 wgenty-code 增加本地持久化 LLM 用量账本，并在 CLI、daemon API、Web UI、TUI 暴露全局与会话级 token/费用统计；定价复用 LiteLLM 快照并允许配置覆盖，subagent 调用始终归入父 session。

**架构：** 新增 `src/usage/`（SQLite `usage.db` + 后台写入线程 + 定价快照/解析 + 共享查询聚合），`ApiClient` 经 `UsageContext` 绑定归因并在非流式 / 流式最终消费点以 exactly-once 方式记录；所有展示面复用 `query.rs`。

**技术栈：** Rust（rusqlite、serde、现有 tokio/tracing）、React/TypeScript Web UI、TUI 现有状态栏/Inspector 组件。

## 全局约束

- 不修改与本次 change 无关的已有未提交文件；工作区 `current` 串行执行，每完成一个任务后只提交/勾选本 change 产生的改动。
- 不记录提示词、消息、工具输出、响应正文、API key、认证头；只存 token 计数、费用与归因元数据。
- 记账失败（DB 不可写/锁超时/队列故障）只写日志告警，不得让 LLM 请求、工具或 subagent 失败；provider 未报告 usage 时不生成记录。
- 费用未知必须保持 `null`，UI/CLI 显示 `—`，不得写 0；空账本结果为零值（`cost_usd` 可为 0，但无调用记录）。
- 组内包含任一 `cost_usd = null` 的调用时，该组聚合费用返回 `null` 且 `unknown_cost_calls > 0`。
- subagent 记录始终使用父 session id（含嵌套 subagent 向上追溯父链），即使内部有 child session id 也不得替代；用 `purpose`/`agent` 与主循环区分。
- 既有 per-turn token 与缓存展示格式/语义保持不变；新增展示独立追加。
- 使用 TDD：核心账本、定价、聚合、归因、CLI/API 解析先写失败测试并确认 RED，再实现至 GREEN；每个任务以相关测试通过为完成条件。

---

## 1. 用量账本基础设施

**范围与验收：** 建立 `src/usage/` 模块，完成 `usage.db` 路径解析（遵循 `WGENTY_HOME`/home 数据目录）、幂等 schema 迁移（WAL、`busy_timeout`、`user_version`、索引）、后台写入线程与重启/并发/失败降级测试、共享查询聚合与时间解析测试。
**依赖：** 无（所有后续任务前置）。
**约束：** 只使用已有 `rusqlite`；写入只追加，不保存对话内容；查询空结果返回零值不报错。

- **任务 1.1**：创建模块骨架并导出，编译通过。<!-- comet-task-ref:0c3812d5-505e-45bd-b065-bd09434b740f -->
- **任务 1.2**：路径解析 + SQLite 初始化/迁移与重复初始化测试。<!-- comet-task-ref:0397134a-0ed6-48e5-83b4-f8fe06190ab5 -->
- **任务 1.3**：后台写入线程/队列、事务提交、flush、失败降级；重启持久化、并发写入、失败不致命测试。<!-- comet-task-ref:8b3c2956-4aaf-408b-9dc3-e9756ee70e9e -->
- **任务 1.4**：过滤/分组/汇总/时间解析与空结果语义；分组和=总计、组合过滤、空结果、非法时间测试。<!-- comet-task-ref:97c9c3ab-b684-41b7-b8e4-c532ef491230 -->

## 2. 定价解析与内置快照

**范围与验收：** 引入 LiteLLM `model_prices_and_context_window.json` 压缩快照与 MIT 许可归属；实现 provider/model 规范化匹配与配置覆盖优先级，四类 token 费用计算，未知费用保持 `NULL`，记录时固化 `cost_usd`/`pricing_source`。
**依赖：** 任务 1.x（账本类型与模块）。
**约束：** 不引入构建时网络或 Python 依赖；快照以 `include_str!` 内嵌；缓存单价缺失回退 input；排除 `sample_spec` 等非真实模型条目。

- **任务 2.1**：生成快照 + `Pricing.LICENSE`，`OnceLock` 加载与解析测试。<!-- comet-task-ref:a982b72d-29f4-4a38-aee9-a7a9bde27e2b -->
- **任务 2.2**：provider/model 规范化与匹配、歧义处理测试。<!-- comet-task-ref:45319310-a55d-485b-9ecf-e8e1b5737c1c -->
- **任务 2.3**：定价优先级、缓存回退、unknown 保持 NULL、source 固化测试。<!-- comet-task-ref:df043f5a-a0c1-4b2e-ad22-7fcd465653b6 -->

## 3. 归因上下文与调用记录

**范围与验收：** 定义 `UsageContext`/`UsagePurpose`/`UNATTRIBUTED_SESSION` 与 `ApiClient::with_usage_context`；非流式与流式消费点记录 usage，使用 `usage_recorded` 防重复；覆盖所有调用方归因，subagent 归父 session，无上下文归 `__unattributed__`；隐私断言测试。
**依赖：** 任务 1.x、2.x。
**约束：** 记账不可改变请求返回值；无 usage 不记；TUI 本地流式与 daemon 直通代理不得修改 SSE 字节；所有 `ApiClient` 构造点盘点并测试。
**高风险与失败处理：** `chat_stream` 返回原始 `reqwest::Response`，若消费点遗漏会漏记/重复；每个流式路径写消费测试，`usage_recorded` 标记用于流式回退非流式去重，失败则退化为仅非流式记录并记录日志。构造点归因遗漏落入 sentinel，不丢用量。回退：可移除记录钩子而不影响请求主流程。

- **任务 3.1**：归因类型、recorder 注入点、未初始化 no-op。<!-- comet-task-ref:f49423ea-5c76-4504-8aec-f80584da4867 -->
- **任务 3.2**：`ApiClient::chat` 记录 + `usage_recorded` 标记与成功/无 usage/失败测试。<!-- comet-task-ref:12ad3383-d342-4df1-9aeb-56e1dd9b9626 -->
- **任务 3.3**：`run_agent_loop_inner` 流式记录与去重测试。<!-- comet-task-ref:72a36fba-7bfd-42d5-aed9-aee071e25702 -->
- **任务 3.4**：TUI 本地流适配器与 daemon 直通代理 tee、恰好一次测试。<!-- comet-task-ref:6c966fd6-ee06-44ee-ab51-013c1e18bff0 -->
- **任务 3.5**：全构造点 session/purpose/agent 归因（subagent 父 session）与隐私测试。<!-- comet-task-ref:9e0bca8d-92b2-47ae-8de8-8d347617ef30 -->

## 4. CLI 查询命令

**范围与验收：** `wgenty-code usage` 子命令与参数校验（`--session`、`--group-by`、`--provider`、`--model`、`--since`、`--until`、`--json`），文本/JSON 输出、unknown `—`、空账本零值、非法参数非零退出。
**依赖：** 任务 1.4（查询层）、1.x。
**约束：** 直接读本地账本，不要求 daemon 运行；非法参数退出码非零并输出错误。

- **任务 4.1**：clap 子命令与参数校验。<!-- comet-task-ref:b7905668-9575-41c1-95c7-2e6bfe5bb43c -->
- **任务 4.2**：文本/JSON 渲染与各场景测试。<!-- comet-task-ref:c7501946-cb43-4d89-ace3-8b8f6e3b008d -->

## 5. Daemon API 与会话汇总

**范围与验收：** 受保护路由 `GET /api/v1/usage/summary`（全部过滤/分组参数、400 校验、200 空数据、既有鉴权）；每轮结束后将当前 session 账本汇总注入 TurnContext/会话事件 payload。
**依赖：** 任务 1.4、3.x（运行期记录）。
**约束：** 复用共享 `query.rs` 与账本句柄；无数据返回零值 JSON；鉴权行为与现有受保护路由一致。
**高风险与失败处理：** 会话汇总查询失败时不得中断回合事件；记录告警并回退为不含新字段/零值，现有 payload 字段保持兼容。

- **任务 5.1**：summary 路由、鉴权/参数/空数据测试。<!-- comet-task-ref:20855fc2-2d6a-4436-bedc-ce3685a68a9b -->
- **任务 5.2**：TurnContext session usage 汇总与更新/隔离测试。<!-- comet-task-ref:c9da3442-553f-4a5a-8337-ee0d20427ef9 -->

## 6. Web UI

**范围与验收：** 新增全局统计页（totals、provider/model/session 切换、时间筛选、空状态、unknown `—` 区分 `$0`）；会话视图展示当前会话汇总并随 usage 事件刷新；既有 per-turn/cache 组件行为测试不变。
**依赖：** 任务 5.1、5.2。
**约束：** 遵循现有 Web 状态管理与组件风格；不在空状态提前条件调用 hooks（React hooks 顺序固定）。

- **任务 6.1**：统计页与交互/未知费用/空状态测试。<!-- comet-task-ref:5f6d39aa-221f-4f4a-a53a-6e9e7c629a69 -->
- **任务 6.2**：会话视图汇总与刷新测试、既有展示回归测试。<!-- comet-task-ref:68364c8b-952d-44da-9dfe-b86b5a5a4355 -->

## 7. TUI 会话累计展示

**范围与验收：** TUI 展示当前会话累计 token 与可知费用，随每轮 TurnContext/本地账本更新无需重启；unknown 不显示 `$0`；保留既有 per-turn/cache 展示。
**依赖：** 任务 5.2（daemon payload）或本地账本查询。
**约束：** 不改变现有状态栏 per-turn 格式与缓存徽标语义；会话累计独立展示。

- **任务 7.1**：会话累计展示、更新/unknown/既有展示回归测试。<!-- comet-task-ref:c311bab2-1357-4deb-b3a8-1eac55e84f30 -->

## 8. 跨面一致性与验证

**范围与验收：** CLI 与 daemon API 相同过滤条件调用次数/token 合计一致；session 汇总与全局 session 分组一致；运行 Rust fmt、clippy、测试及 Web 测试/构建并记录实际结果。
**依赖：** 任务 4.x、5.x、6.x、7.x。
**约束：** 实际运行命令并保留真实输出结论；失败修复后复跑；未执行项明确标注。

- **任务 8.1**：跨面一致性测试。<!-- comet-task-ref:32b84a07-895d-461f-9a90-b979d75842eb -->
- **任务 8.2**：fmt/clippy/test + Web test/build 验证与记录。<!-- comet-task-ref:480a21dc-3cf1-45e1-b3ed-e4ea2a8fecb7 -->
