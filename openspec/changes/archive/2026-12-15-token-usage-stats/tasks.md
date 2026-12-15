## 1. 用量账本基础设施

- [x] 1.1 创建 `src/usage/` 模块骨架（`ledger`、`pricing`、`attribution`、`query`、`mod`）并在 `src/lib.rs`/入口导出，确认编译通过 <!-- comet-task:0c3812d5-505e-45bd-b065-bd09434b740f -->
- [x] 1.2 实现账本路径解析（遵循 `WGENTY_HOME`/home 数据目录）与 SQLite 初始化/幂等迁移（WAL、`busy_timeout`、`user_version`、`usage_events` 表与索引），添加路径与重复初始化测试 <!-- comet-task:0397134a-0ed6-48e5-83b4-f8fe06190ab5 -->
- [x] 1.3 实现 `UsageLedger` 写入：后台写入线程/队列、逐条事务提交、优雅退出 flush、失败仅告警不影响调用方；添加重启持久化、并发写入不丢失与写入失败降级测试 <!-- comet-task:8b3c2956-4aaf-408b-9dc3-e9756ee70e9e -->
- [x] 1.4 实现 `query.rs` 的过滤、分组、汇总与时间参数解析（RFC3339 / `YYYY-MM-DD`），统一空结果与费用 null/未知语义；添加分组求和等于总计、组合过滤、空结果、非法时间测试 <!-- comet-task:97c9c3ab-b684-41b7-b8e4-c532ef491230 -->

## 2. 定价解析与内置快照

- [x] 2.1 生成并加入压缩的 LiteLLM 定价快照 `src/usage/pricing_snapshot.json` 与 `Pricing.LICENSE`（MIT 归属、来源与生成说明），用 `include_str!` + `OnceLock` 加载并添加加载/字段解析测试 <!-- comet-task:a982b72d-29f4-4a38-aee9-a7a9bde27e2b -->
- [x] 2.2 实现 provider/model 规范化与快照匹配（厂商前缀、大小写、唯一模型回退、排除 sample_spec），添加匹配与歧义测试 <!-- comet-task:45319310-a55d-485b-9ecf-e8e1b5737c1c -->
- [x] 2.3 实现定价优先级解析（endpoint 配置 pricing > 内置快照 > unknown）与四类 token 费用计算（含缓存单价回退输入单价、unknown 保持 `NULL`、pricing_source 固化），添加各分支测试 <!-- comet-task:df043f5a-a0c1-4b2e-ad22-7fcd465653b6 -->

## 3. 归因上下文与调用记录

- [x] 3.1 定义 `UsageContext`/`UsagePurpose`/`UNATTRIBUTED_SESSION`，为 `ApiClient` 增加 `with_usage_context` 与 usage recorder 注入点；未初始化账本时保持 no-op <!-- comet-task:f49423ea-5c76-4504-8aec-f80584da4867 -->
- [x] 3.2 在 `ApiClient::chat` 非流式路径记录一次用法（仅 usage 存在时），为 `ChatCompletion`/`StreamResult` 增加 `usage_recorded` 标记；添加有 usage、无 usage、记账失败仍返回成功测试 <!-- comet-task:12ad3383-d342-4df1-9aeb-56e1dd9b9626 -->
- [x] 3.3 在 `run_agent_loop_inner` 流式结果处理处记录一次 usage，结合 `usage_recorded` 标记确保流式与非流式回退不重复计数；添加流式、非流式回退及无 usage 测试 <!-- comet-task:72a36fba-7bfd-42d5-aed9-aee071e25702 -->
- [x] 3.4 为 TUI 本地流式适配器与 daemon 直通流式代理接入共享 `record_stream_usage`/SSE usage tee（不修改响应字节），添加消费流式 usage 恰好一次测试 <!-- comet-task:6c966fd6-ee06-44ee-ab51-013c1e18bff0 -->
- [x] 3.5 盘点并接入各 `ApiClient` 构造点与调用用途：主循环/daemon/headless/TUI 使用稳定 session id，subagent 始终归入父 session（即使有内部 child session id）并标注 subagent/agent，compaction/memory/RLM/web_fetch/voice/knowledge/MCP sampling 标注实际 purpose，缺失上下文落入未归属；添加子代理归父 session 的归因与隐私（不含提示词/响应/密钥）测试 <!-- comet-task:9e0bca8d-92b2-47ae-8de8-8d347617ef30 -->

## 4. CLI 查询命令

- [x] 4.1 在 `src/cli` 增加 `usage` 子命令及参数校验（`--session`、`--group-by`、`--provider`、`--model`、`--since`、`--until`、`--json`），非法参数非零退出并输出错误 <!-- comet-task:b7905668-9575-41c1-95c7-2e6bfe5bb43c -->
- [x] 4.2 实现文本与 JSON 输出（totals/groups、费用 unknown 显示 `—`、空账本零值不报错），添加默认全局、分组、session、JSON、未知费用与非法参数测试 <!-- comet-task:c7501946-cb43-4d89-ace3-8b8f6e3b008d -->

## 5. Daemon API 与会话汇总

- [x] 5.1 在受保护路由新增 `GET /api/v1/usage/summary`，复用共享账本与 `query.rs`，支持全部过滤/分组参数、非法参数 400、空数据 200 零值，并沿用现有鉴权；添加鉴权、参数校验与空账本测试 <!-- comet-task:20855fc2-2d6a-4436-bedc-ce3685a68a9b -->
- [x] 5.2 daemon 在每轮结束后将当前 session 的账本汇总加入 TurnContext/会话事件 payload（无记录时零值、费用未知为空），添加回合后更新与多 session 隔离测试 <!-- comet-task:c9da3442-553f-4a5a-8337-ee0d20427ef9 -->

## 6. Web UI

- [x] 6.1 新增全局用量统计页与路由/入口：总计、provider/model/session 维度切换、时间筛选、空状态、费用 unknown 显示 `—` 且区别于 `$0`；添加组件/交互测试 <!-- comet-task:5f6d39aa-221f-4f4a-a53a-6e9e7c629a69 -->
- [x] 6.2 在会话视图展示当前会话用量汇总并在收到新的 usage 事件后刷新，处理未知费用与无数据状态；添加测试确认既有 per-turn/cache 展示未改变 <!-- comet-task:68364c8b-952d-44da-9dfe-b86b5a5a4355 -->

## 7. TUI 会话累计展示

- [x] 7.1 在 TUI 增加当前会话累计 token 与（可知时）费用展示，基于 daemon TurnContext 会话汇总或本地账本随每轮更新，无需重启；费用 unknown 不显示 `$0`；添加渲染与更新测试并确认既有 per-turn/缓存展示不变 <!-- comet-task:c311bab2-1357-4deb-b3a8-1eac55e84f30 -->

## 8. 跨面一致性与验证

- [x] 8.1 添加跨面一致性测试：CLI 与 daemon API 在相同过滤条件下调用次数/token 合计一致，session 汇总与全局 session 分组一致 <!-- comet-task:32b84a07-895d-461f-9a90-b979d75842eb -->
- [x] 8.2 运行 Rust 格式化、clippy、测试以及 Web 测试/构建，修复发现的问题并记录实际验证结果 <!-- comet-task:480a21dc-3cf1-45e1-b3ed-e4ea2a8fecb7 -->
