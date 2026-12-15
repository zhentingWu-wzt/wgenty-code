# Verification Report: token-usage-stats

**Date**: 2026-12-15
**Result**: PASS

## Scope

完整流程（full / autonomous / standard review）下验收 `token-usage-stats`：本地 SQLite 用量账本与内置 LiteLLM 定价快照、各 LLM 调用路径归因与 exactly-once 记录、CLI/Daemon API/Web UI/TUI 四个展示面、跨面共享查询语义与隐私约束。

## Requirements / Spec Verification

- `token-usage-ledger`：覆盖每次有 usage 的调用记录、provider 未报告 usage 不记、记账失败不影响请求、token 四类拆分、subagent 始终归父 session（含嵌套）、compaction/memory/RLM/voice/web_fetch/knowledge/MCP sampling 等用途归因、未归属 sentinel、SQLite 持久化/重启/并发写入、过滤/分组/时间解析/空结果、定价优先级 config > builtin > unknown（unknown 为 NULL 非 0）、缓存价回退输入价、隐私最小化。
- `token-usage-reporting`：覆盖 CLI `usage` 子命令默认/分组/session/JSON/未知费用/非法参数、daemon 受保护 `GET /api/v1/usage/summary` 鉴权与 400/空账本 200、Web 全局统计页与会话累计用量、TUI 会话累计与未知费用不显示 `$0`、既有 per-turn/cache 展示保持不变、CLI/API 跨面一致性与 session 分组一致。
- OpenSpec 状态检查通过：必需产物 proposal/specs/design/tasks 全部存在，`artifactRequirements.problems` 为空；tasks.md 21/21 已勾选。
- 实现与 design.md 一致：`src/usage/` 模块、后台写入线程 + 幂等迁移、`UsageContext`/`for_subagent` 父 session 语义、共享 `query.rs` 聚合语义、四个展示面接入与共享 SSE usage tracker。

## Checks

- `cargo fmt --all -- --check`：通过（exit 0）。日志：`/Users/ElioWu/.claude/jobs/d884103b/tmp/fmt-final.log`。
- `cargo clippy --all-targets -- -D warnings`：通过，0 warnings（exit 0）。日志：`/Users/ElioWu/.claude/jobs/d884103b/tmp/clippy-final.log`。
- `cargo test`：通过（exit 0）；lib 2196 passed / 0 failed / 1 ignored；docs 0；integration 222 passed / 0 failed / 3 ignored。日志：`/Users/ElioWu/.claude/jobs/d884103b/tmp/rust-test-final.log`。
- 定向 TUI 测试 `cargo test --lib loading_selected_session_restarts_session_scoped_readers`：通过，验证切换会话后立即拉取新会话账本累计（calls=2），不复用旧会话累计（calls=9）。
- `npm test`（web/）：通过；52 test files / 377 tests（含新增 `setTurnContext` 单调 guard 测试）。日志：`/Users/ElioWu/.claude/jobs/d884103b/tmp/web-test-build.log`。
- `npm run build`（web/）：通过（exit 0）；仅既有 chunk-size 警告。日志：`/Users/ElioWu/.claude/jobs/d884103b/tmp/web-build-final.log`。
- OpenSpec `comet classic openspec -- validate token-usage-stats --strict`：通过（`Change 'token-usage-stats' is valid`，exit 0）。
- 隔离 CLI 冒烟（`WGENTY_HOME=<temp> cargo run --quiet -- usage ...`）：空账本返回零总计且 `cost_usd: 0.0`、`groups: []`，exit 0；非法 `--group-by project` 输出错误说明并以 exit 1 结束。未触碰真实用户配置。日志：`/Users/ElioWu/.claude/jobs/d884103b/tmp/cli-smoke-final.log`。

## Independent Review

- Build 阶段的 standard review 提出的 5 项问题均已修复并定向复核通过：
  1. subagent 流式 fallback 记录时使用实际 fallback 模型/定价；
  2. TUI 手动 `/compact` 归属当前 session 且 purpose=compaction；
  3. daemon 直通流式代理在结束前 flush 账本，避免 TUI 本地回合查询竞态；
  4. teams agent 调用不再记为 unattributed/Other，改为 session + subagent purpose + agent 名称；
  5. 唯一模型跨厂商同价回退按价格去重，避免误判歧义。
- 首轮 Verify 集成审查发现并已修复：
  1. 失败/不可用查询曾被当作零值发布，已改为 `session_usage_totals -> Option`，失败时不发送/输出 null；
  2. TUI 事件缺少 session 身份且可能被旧会话事件覆盖，已增加 `session_id` 过滤；
  3. 非流式 subagent 用量曾使用调用方上下文、RLM agent 标签为空，已为 `ApiLlmPort` 注入 subagent 上下文并保留默认 `"subagent"` 标签；
  4. Web 陈旧刷新可能覆盖较新累计，已为 `setSessionUsage` 增加单调 calls guard；
  5. 补充 Web 恢复/打开既有会话时并行加载账本累计，以及 TUI 本地模式 continuation/compaction/usage 事件后的刷新。
- 第二轮复核发现并已修复：
  1. `web/src/state/sessionStore.ts` `setTurnContext` 绕过单调 calls guard；已改为在同一函数式 set 中按 calls 守卫合并 `session_usage`，并新增测试；
  2. `src/usage/mod.rs` `session_usage_totals` 在账本未初始化且 DB 文件缺失时仍返回零值；已让 `try_session_usage_summary` 返回不可用错误，调用方记日志并跳过更新；
  3. TUI 切换会话清空旧累计后未拉取新会话累计；已新增 `DaemonClient::get_session_usage`（经 `http_tools()` 携带 bearer 认证访问受保护 `GET /api/v1/usage/summary?session_id=`），在 `SessionSwitched` 加载会话时并行拉取并发送 `SessionUsageUpdated`，测试验证新会话累计生效且旧会话累计不泄漏。
- 针对最终修复的窄范围复核：逐行核对 `sessionStore.ts`/`sessionStore.test.ts`、`usage/mod.rs`、`tui/client.rs`、`tui/app/event.rs`、`tui/app/event_key.rs` 与 daemon `GET /api/v1/usage/summary` 响应形状，确认：单调 guard 同时覆盖 `usage_update` 与 `turn_context`；不可用账本不再伪造零值；TUI 切换会话经带 bearer 的 `http_tools()` 拉取新会话累计并过滤陈旧 session_id；相关定向测试与全量检查均通过。未发现新增缺陷。

## Known Limitations / Deviations

- 无行为偏差。
- fallback subagent 流式路径的 `agent` 字段使用通用 `"subagent"` 而非原始具体 agent 类型（窄复核标注的 minor 项，不违反父 session 归因要求）。
- daemon 直通代理在上游读取循环中会转发上游 `[DONE]`，随后 flush 并发送代理 `[DONE]`；TUI 读取到 EOF，不受影响。
- `DaemonEventSink` 事件发送路径中的会话汇总查询可能同步执行；未在本次改动中重构为异步，属于性能权衡。
- 未执行项：无；Archive/交付方式尚未由用户选择，归档阶段另行确认。
