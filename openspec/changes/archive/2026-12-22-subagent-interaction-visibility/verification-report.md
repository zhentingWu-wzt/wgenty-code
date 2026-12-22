---
change: subagent-interaction-visibility
phase: verify
---

# subagent-interaction-visibility 验证报告

**验证日期：** 2026-12-22
**分支：** `subagent-interaction-visibility`（worktree `.worktrees/subagent-interaction-visibility`）
**基线提交：** `9a66f632` → HEAD `6d0b6861`

## 自动化测试汇总

| 范围 | 命令 | 结果 |
|------|------|------|
| Rust lib | `cargo test --lib` | **2353 passed / 0 failed / 1 ignored** |
| Rust 集成 | `cargo test --tests` | **223 passed / 0 failed / 3 ignored** |
| Rust lint | `cargo clippy --lib -- -D warnings` | clean |
| Rust 格式 | `cargo fmt --check` | clean（仅本 change 触碰文件） |
| Web 单测 | `cd web && npx vitest run` | **58 files / 452 passed** |
| Web 类型检查 | `cd web && npx tsc --noEmit` | exit 0 |

## Spec 场景逐条核对

### Requirement: subagent tab 下复用主 Composer

| Scenario | 验证方式 | 结论 | 证据 |
|----------|----------|------|------|
| subagent tab 发送消息（进入 inbox、下一轮边界消费、面板出现该用户消息） | 后端单测 + 前端路由单测 + 代码走查 | **PASS（单测层）** | `web/src/state/subagentComposerStore.test.ts` › "routes a live subagent tab to the child inbox"（`resolveComposerTarget` 返回 `{kind:"child", sessionId, cap}`）；`web/src/features/panels/SubagentDetailPanel.test.tsx` › "publishes targetCap to the composer store on mount and clears on unmount"；App.tsx `onSend` 在 `route.kind === "child"` 时调用 `client.sendChildMessage(route.sessionId, route.cap, text)`（`web/src/App.tsx`）；后端消费点为既有 `POST /agents/children/:capability/message`（`client.ts:700`），本轮未改动其消费语义 |
| subagent tab 停止运行（Composer Stop → cancelChild，与面板取消等效） | 前端路由单测 + 代码走查 | **PASS（单测层）** | `resolveComposerTarget` 的 child 路由同时驱动 App.tsx `onStop` → `client.cancelChild(route.sessionId, route.cap)`；面板「取消」按钮保留：`SubagentDetailPanel.test.tsx` › "no in-panel textarea; cancel button stays for a running child" |
| 模型与权限状态跟随主会话 | 代码走查 | **PASS** | `ModelModeChips` 在 `web/src/App.tsx` 中无 `subagentTabMeta` 条件分支，subagent tab 与 chat tab 渲染同一条 `ModelModeChips`（本就绑定主会话 store，只读跟随）；面板内原 textarea 已移除（`SubagentDetailPanel.test.tsx` › "no in-panel textarea..."），不存在第二输入口 |

### Requirement: assistant 正文与 reasoning 流式展示

| Scenario | 验证方式 | 结论 | 证据 |
|----------|----------|------|------|
| 正文流式渲染（markdown 气泡增量追加，无轮询间隔） | 后端单测 + 前端单测 | **PASS（单测层）** | 后端：`trace_sink.rs` › `from_progress_carries_text_delta_on_non_terminal`（既有）、`null_event_sink_whitelist_content_delta_and_stream_error_only`（既有）；前端：`subagentTraceStore.test.ts` › "appends text_delta to liveText..."；面板：`SubagentDetailPanel.test.tsx` › "非终态 liveText 以 markdown 渲染（**bold** → <strong>）"（ReactMarkdown 渲染） |
| reasoning 流式渲染（区别于正文的折叠样式实时展示） | 后端单测 + 前端单测 | **PASS（单测层）** | 后端：`subagent_loop.rs` › `null_event_sink_forwards_reasoning_delta_on_separate_buffer`（reasoning 与正文独立缓冲）、`trace_sink.rs` › `from_progress_carries_reasoning_delta_on_non_terminal`（kind=reasoning_delta）；前端：`subagentTraceStore.test.ts` › "非终态 reasoning_delta 累积到 liveReasoning"；面板：`SubagentDetailPanel.test.tsx` › "reasoning 折叠气泡默认折叠、点击展开" |
| 终态以最终结果为准（流式缓冲被权威结果替换） | 后端单测 + 前端单测 | **PASS（单测层）** | 后端：`trace_sink.rs` › `from_progress_omits_reasoning_delta_on_terminal`（terminal 清空 reasoning_delta）；前端：`subagentTraceStore.test.ts` › "终态事件清空 liveReasoning，且不与 result 拼接"；面板：`SubagentDetailPanel.test.tsx` › "终态后 reasoning 气泡消失，result 权威替换正文" |

### Requirement: 限流退避状态徽标

| Scenario | 验证方式 | 结论 | 证据 |
|----------|----------|------|------|
| 退避期间显示徽标（含剩余等待时间） | 后端单测 + 前端单测 | **PASS（单测层）** | 后端：`api/mod.rs` › `rate_limit_events_emitted_around_backoff`（429 → `rate_limited`，携带 `retry_after_secs`）；`trace_sink.rs` › `rate_limit_event_serializes_snake_case_kind`；前端：`rateLimitStore.test.ts` › "lights on rate_limited..."；面板：`SubagentDetailPanel.test.tsx` › "rate_limited shows the badge and it disappears on cleared"（渲染「限流等待中 · 剩余 Ns」） |
| 恢复后徽标消失（退避结束且重试请求发出） | 后端单测 + 前端单测 | **PASS（单测层）** | 后端：`rate_limit_events_for_backoff` 在 `already_sent=true` 时先发 `rate_limit_cleared` 再发新的 `rate_limited`（连续 429 重置倒计时），`send_with_retry_impl` 在成功返回 / 最终失败路径调 `emit_rate_limit_cleared`；前端：`rateLimitStore.test.ts` › "lights on rate_limited, clears on rate_limit_cleared"；面板 cleared 后徽标消失（同一用例） |
| 非限流等待不显示（工具执行/思考/普通网络延迟） | 前端单测 | **PASS（单测层）** | `rateLimitStore.test.ts` › "progress and other kinds do not affect rate-limit state"；面板：`SubagentDetailPanel.test.tsx` › "no badge without a rate-limit event"；其他 node 的限流事件不影响本面板（"another node's rate-limit event does not light this panel"） |

### 边界条件（设计文档 §边界条件）

| 边界 | 结论 | 证据 |
|------|------|------|
| 多 subagent 并发限流：按 agent_id 精确路由，各自面板独立亮灭 | **PASS** | `api/inflight.rs` › `find_for_waiter_prefers_agent_entry_over_main_loop`；`rateLimitStore` 以 `ev.node_id` 为 key、面板按自身 `nodeId` 读取（`SubagentDetailPanel.test.tsx` › "another node's rate-limit event does not light this panel"） |
| SSE 丢帧（Lagged）：best-effort 缓冲 + 终态权威替换 | **PASS** | `subagentTraceStore.test.ts` › "tolerates missing delta frames (replay / slow-subscriber drops)"；终态清除用例；`rateLimitStore.sweep()` 60s 宽限清扫（`rateLimitStore.test.ts` › "sweep removes entries past retryAfterSecs + 60s grace..."） |
| 旧 daemon + 新前端：无 reasoning_delta → 不渲染 reasoning；无限流事件 → 无徽标 | **PASS** | `subagentTraceStore.test.ts` › "缺 reasoning_delta 字段的事件不炸（旧 daemon 降级）"；`SubagentDetailPanel.test.tsx` › "no badge without a rate-limit event" |
| 旧前端 + 新 daemon：忽略新字段/新 kind（serde 向后兼容 + 前端 dispatch 白名单外忽略） | **PASS** | 后端：`trace_sink.rs` › `replay_json_without_reasoning_delta_deserializes`、`replay_json_without_rate_limit_deserializes`（`#[serde(default)]`）；TUI 对 `RateLimited | RateLimitCleared` 走显式忽略分支（`src/tui/app/server_side.rs`）；前端：`usePermissionTrace.ts` 仅 progress/缺省 kind 进 trace store，rate-limit kind 进 `rateLimitStore`，其余 kind 不误入 |
| subagent 运行中切 tab：SSE 事件继续累积；回看时轮询结构兜底 | **PASS** | `useSubagentTraceStore` 为模块级 zustand store（无 tab 依赖），事件在 store 层累积；面板切回时以 `useSubagentTraceStore((s) => s.nodes.get(nodeId))` 读取累积结果；3s 轮询兜底仍保留（`SubagentDetailPanel.tsx` REFRESH_MS） |
| Composer 发送时 subagent 已终态：判活禁用，提示已结束 | **PASS（单测层）** | `resolveComposerTarget` 在 `terminal=true` 或 `targetCap=null` 时回退 `{kind:"main"}` 且 App.tsx `onSend` 对 subagent tab 的 terminal/无 cap 情况 toast 提示并 return（`subagentComposerStore.test.ts` › "falls back to main for a chat tab, terminal child, or missing cap"）；`SubagentDetailPanel.test.tsx` › "publishes targetCap to the composer store on mount and clears on unmount"（terminal 状态随轮询更新） |

## 手工端到端清单（tasks.md 5.1）状态

本验证在无交互式浏览器的 CLI 环境中完成，未实际启动 daemon + web dev server 做人工点击验证。逐项如下：

1. **Composer 路由**（subagent tab 发送 → inbox；Stop → cancelChild）— 未手工执行；由前端路由纯函数单测（`resolveComposerTarget`）、面板 store 同步单测、App.tsx 代码走查覆盖。建议在有浏览器的环境补一次人工确认。
2. **流式思考显示**（正文 markdown 实时增长、reasoning 折叠气泡、终态权威替换）— 未手工执行；由后端 `on_reasoning_delta` 转发单测 + 前端 store/面板单测覆盖。
3. **限流徽标**（人为 429 → 徽标 + 倒计时 → 恢复消失）— 未手工执行；由后端 `rate_limit_events_for_backoff` / `TraceEvent::rate_limit` 单测 + 前端 `rateLimitStore` / 面板徽标单测覆盖（后端 429 退避路径用现有 `response_with_retry_after` 风格纯函数测试，未打真实网络）。
4. **降级**（旧 daemon + 新前端）— 由「缺字段不炸」单测（前端）与 replay JSON 反序列化兼容测试（后端）佐证，未搭建旧 daemon 二进制实跑。

> 说明：以上手工项均为「测试层 PASS + 手工未执行」，拟在可交互环境补窗口验证；无已知阻塞缺陷。

## 未覆盖 / 已知限制

- 手工浏览器端到端未在本环境执行（见上）。
- `SubagentDetailPanel` 的 reasoning 气泡默认折叠且点击展开；流式正文采用滚动容器 `max-h-64` 整体 markdown 渲染，不再做按行尾部截断（避免切坏 markdown 结构）。
- 限流事件为易失消费（不持久化到前端 store）：丢失 `rate_limit_cleared` 时由 60s 宽限 `sweep()` 兜底清理。

## 提交清单

`c6ab2f62` 计划 → `b2f6b2cd` Task1/2（reasoning 后端）→ `60ed3f83`+`6fd56f64` Task3（前端 liveReasoning）→ `7a616f3d` Task4（InflightRegistry）→ `e16a57cb`+`21475dfb` Task5（ApiClient 接线 + 节点 id 修正）→ `2083ab95` Task6（429 事件）→ Task7（零改动）→ `9a3c2f2a` Task8（面板 markdown/reasoning）→ `22df2553` Task9（Composer 路由）→ `3c1168ed` Task10（rateLimitStore）→ `6d0b6861` Task11（限流徽标）→ 本报告 Task12。
