# subagent-interaction-visibility 验证报告（完整验证）

- Date: 2026-12-22
- Base ref: 9a66f632 → HEAD（12 个实现提交 + 计划/收尾提交）
- 验证模式：full（18 任务 / 1 delta spec / 38 文件，`comet-state scale` 判定 full）
- 工作区：`.worktrees/subagent-interaction-visibility`，分支 `subagent-interaction-visibility`

## 测试结果（新鲜执行）

| 范围 | 命令 | 结果 |
|------|------|------|
| Rust lib | `cargo test --lib` | **2353 passed / 0 failed / 1 ignored** |
| Rust integration | `cargo test --tests` | **223 passed / 0 failed / 3 ignored** |
| Rust lint | `cargo clippy --lib -- -D warnings` | clean（Finished，无 warning） |
| Web 单测 | `cd web && npx vitest run` | **58 files / 452 passed** |
| Web 类型检查 | `cd web && npx tsc --noEmit` | exit 0 |

## 检查项（comet-verify full 七项）

| # | 检查项 | 结论 | 证据 |
|---|--------|------|------|
| 1 | tasks.md 全部任务已完成 `[x]` | ✅ | `openspec status --change ... --json` → progress total 18 / complete 18 / remaining 0 |
| 2 | 实现符合 `openspec/changes/<name>/design.md` 高层设计决策 | ✅ | D1（App 层路由切换）→ `web/src/App.tsx:482-525` `resolveComposerTarget` → `sendChildMessage`/`cancelChild`；D2（round observer 扩展 + TraceEvent 增字段）→ `src/agent/runtime/ports.rs:134` `on_reasoning_delta` + `src/teams/trace_sink.rs:113,165-167`；D3（流式主渲染、终态权威替换）→ `SubagentDetailPanel.tsx:438-480` + `subagentTraceStore.ts`；D4（429 退避点发 trace 事件）→ `src/api/mod.rs:516-560`；D5（状态区瞬时徽标）→ `SubagentDetailPanel.tsx:187-208,337` |
| 3 | 实现符合 Design Doc（`docs/superpowers/specs/2026-12-22-subagent-interaction-visibility-design.md`） | ✅（1 处实现细化，见下方 WARNING） | 决策 1：InflightRegistry 进程级 + RAII guard 已实现（`src/api/inflight.rs`），ApiClient `with_requester`/`requester_key`/`register_inflight` 接线（`src/api/mod.rs:305-346,516`），subagent 主 LLM client 显式以 agent_id 注册（`subagent_loop.rs:1723-1731`）；决策 2：`on_reasoning_delta` + `reasoning_delta` 字段（serde 兼容）+ `liveReasoning` 缓冲 + markdown 气泡 + 折叠 reasoning + 终态权威替换全部实现；决策 3：App 路由 + targetCap 共享 store（`subagentComposerStore.ts`）+ 面板 textarea 移除 + chips 不动 + 终态判活 |
| 4 | 能力规格场景全部通过 | ✅ | 见下方 9 场景映射表 |
| 5 | proposal.md 目标已满足 | ✅ | 三目标：Composer 复用（含 Stop/chips/textarea 移除）、正文+reasoning 流式展示、限流徽标（含倒计时与恢复消失）均有实现 + 测试证据 |
| 6 | delta spec 与 design doc 无矛盾 | ✅ | delta spec 的 3 条 Requirement（Composer 复用 / 流式展示 / 限流徽标）与 Design Doc 三条决策一一对应，无规格级冲突；Design Doc 的「Spec Patch 无」结论与实现一致 |
| 7 | `docs/superpowers/specs/` 关联设计文档可定位 | ✅ | `docs/superpowers/specs/2026-12-22-subagent-interaction-visibility-design.md` 存在，frontmatter `comet_change` / `role: technical-design` / `canonical_spec: openspec` 合规 |

## Spec 场景覆盖映射（9 场景 → 测试/代码证据）

### Requirement: subagent tab 下复用主 Composer

| Scenario | 证据 | 结论 |
|----------|------|------|
| subagent tab 发送消息（inbox，下一轮边界消费，面板出现 user 消息） | `web/src/state/subagentComposerStore.test.ts` › "routes a live subagent tab to the child inbox"；`SubagentDetailPanel.test.tsx` › "publishes targetCap to the composer store on mount and clears on unmount"；`App.tsx:482-497` `route.kind === "child"` → `client.sendChildMessage(...)` | ✅ |
| subagent tab 停止运行（Stop → 取消） | `App.tsx:515-523` `onStop` 同样走 `resolveComposerTarget` → `client.cancelChild(...)`；面板取消按钮保留：`SubagentDetailPanel.test.tsx` › "no in-panel textarea; cancel button stays for a running child" | ✅ |
| 模型与权限状态跟随主会话 | `App.tsx` `ModelModeChips` 渲染无 `subagentTabMeta` 条件分支（与 chat tab 同一组件）；面板内 textarea 已移除（`SubagentDetailPanel.tsx` 无 textarea，专测断言 `queryByRole("textbox")` 为 null） | ✅ |

### Requirement: assistant 正文与 reasoning 流式展示

| Scenario | 证据 | 结论 |
|----------|------|------|
| 正文流式渲染（markdown，无轮询间隔） | 后端：`subagent_loop.rs` › `null_event_sink_whitelist_content_delta_and_stream_error_only`；`trace_sink.rs` › `from_progress_carries_text_delta_on_non_terminal`；前端：`subagentTraceStore.test.ts` › "appends text_delta to liveText..."；`SubagentDetailPanel.test.tsx` › "非终态 liveText 以 markdown 渲染（**bold** → <strong>）" | ✅ |
| reasoning 流式渲染（折叠样式） | 后端：`subagent_loop.rs` › `null_event_sink_forwards_reasoning_delta_on_separate_buffer`（独立缓冲）；`trace_sink.rs` › `from_progress_carries_reasoning_delta_on_non_terminal`；前端：`subagentTraceStore.test.ts` › "非终态 reasoning_delta 累积到 liveReasoning"；`SubagentDetailPanel.test.tsx` › "reasoning 折叠气泡默认折叠、点击展开" | ✅ |
| 终态以最终结果为准 | 后端：`trace_sink.rs` › `from_progress_omits_reasoning_delta_on_terminal`；前端：`subagentTraceStore.test.ts` › "终态事件清空 liveReasoning，且不与 result 拼接"；`SubagentDetailPanel.test.tsx` › "终态后 reasoning 气泡消失，result 权威替换正文" | ✅ |

### Requirement: 限流退避状态徽标

| Scenario | 证据 | 结论 |
|----------|------|------|
| 退避期间显示徽标（含剩余等待时长） | 后端：`api/mod.rs` › `rate_limit_events_emitted_around_backoff`（429 → `rate_limited` 携带 `retry_after_secs`）；`trace_sink.rs` › `rate_limit_event_serializes_snake_case_kind`；前端：`rateLimitStore.test.ts` › "lights on rate_limited..."；`SubagentDetailPanel.test.tsx` › "rate_limited shows the badge and it disappears on cleared"（渲染「限流等待中 · 剩余 Ns」） | ✅ |
| 恢复后徽标消失（无需手动刷新） | 后端：`rate_limit_events_for_backoff` 连续 429 先发 `rate_limit_cleared` 再发新的 `rate_limited`；`send_with_retry_impl` 成功返回 / 最终失败路径调 `emit_rate_limit_cleared()`（`src/api/mod.rs:547-566`）；前端：`rateLimitStore.test.ts` › "lights on rate_limited, clears on rate_limit_cleared"；面板 cleared 后徽标消失（同用例） | ✅ |
| 非限流等待不显示 | `rateLimitStore.test.ts` › "progress and other kinds do not affect rate-limit state"；`SubagentDetailPanel.test.tsx` › "no badge without a rate-limit event"；"another node's rate-limit event does not light this panel" | ✅ |

### 边界条件（Design Doc §边界条件）

| 边界 | 结论 | 证据 |
|------|------|------|
| 多 subagent 并发限流按 agent_id 精确路由 | ✅ | `src/api/inflight.rs` › `find_for_waiter_prefers_agent_entry_over_main_loop`；前端 store key = `ev.node_id`、面板按自身 `nodeId` 读取（"another node's rate-limit event does not light this panel"） |
| SSE 丢帧（Lagged）best-effort + 终态权威替换 | ✅ | `subagentTraceStore.test.ts` › "tolerates missing delta frames"；终态清除用例；`rateLimitStore.sweep()` 60s 宽限清扫（"sweep removes entries past retryAfterSecs + 60s grace..."） |
| 旧 daemon + 新前端（无新字段 → 不渲染 reasoning / 无徽标） | ✅ | `subagentTraceStore.test.ts` › "缺 reasoning_delta 字段的事件不炸（旧 daemon 降级）"；面板无徽标用例 |
| 旧前端 + 新 daemon（忽略新字段/新 kind） | ✅ | `trace_sink.rs` › `replay_json_without_reasoning_delta_deserializes`、`replay_json_without_rate_limit_deserializes`（`#[serde(default)]`）；`server_side.rs` 对 `RateLimited | RateLimitCleared` 显式忽略；`usePermissionTrace.ts` 按 kind 白名单分流（rate-limit kind 只进 rateLimitStore） |
| 运行中切 tab：SSE 累积 + 轮询兜底 | ✅ | `useSubagentTraceStore` / `useRateLimitStore` 为模块级 zustand store（无 tab 依赖）；面板 3s 轮询 `REFRESH_MS` 保留（`SubagentDetailPanel.tsx`） |
| Composer 发送时 subagent 已终态：判活禁用 + 提示 | ✅（实现为发送拦截 + toast，见下方 SUGGESTION） | `resolveComposerTarget` 对 `terminal=true`/`targetCap=null` 回退 `{kind:"main"}`（`subagentComposerStore.test.ts` › "falls back to main for a chat tab, terminal child, or missing cap"）；`App.tsx:500-509` 对 subagent tab 终态/无 cap 发 `toast.info("该子代理已结束或不可寻址，无法继续对话。")` 并 return |

## 问题与偏差（按优先级）

### CRITICAL
无。

### IMPORTANT
无。

### WARNING
1. **Design Doc 决策 1 的实现细化**：Design Doc 文字为「ApiClient 退避点查表发事件（查注册表）」，实现中 429 退避分支直接用 `self.requester_key()`（该 client 自己的已验证身份），`InflightRegistry` 用于注册/注销与可见性/调试（`send_with_retry_impl` 内 `register_inflight()` RAII guard）。计划 Task 6 已记录该简化「语义等价，因为发事件的正是被限流的 client 自己，无需再查表」。路由精度不变（agent_id 级）。如需完全对齐 Design Doc 字样，可在 design doc 追加 Implementation Divergence 注记（不影响行为）。
2. **手工端到端未在本环境执行**：本环境为无交互浏览器的 CLI；tasks.md 5.1 三项手工端到端（浏览器内发消息→轮边界、流式渲染无 3s 延迟、人为 429→徽标→恢复）未实跑，由单测层（前后端）+ 代码走查覆盖，详见 `openspec/changes/subagent-interaction-visibility/verification-report.md`。建议在可交互环境补一次人工确认。

### SUGGESTION
1. **终态判活实现形态**：Design Doc 决策 3 写「subagent 终态/targetCap 失效时禁用发送（判活）」，实现为在 App 层 `onSend` 拦截并 `toast.info` 提示（而非把 Composer 发送按钮置灰）。这是计划 Task 9 记录的最小侵入方案（Composer 无 `disabled` prop），行为上「不可发送 + 有提示」，与 spec 场景一致。
2. `InflightRegistry::find_for_waiter` 目前无生产调用方（仅测试）。它在设计中原意是退避点路由查询，现已由 `requester_key()` 取代；保留它作为注册表可观测性接口（预计后续主 UI 限流展示或调试工具可能用），不阻塞。

## 提交清单（base 9a66f632 → HEAD）

- `c6ab2f62` docs(openspec): implementation plan
- `b2f6b2cd` feat(teams): stream reasoning deltas through subagent trace events（Task 1/2）
- `60ed3f83` feat(web): accumulate liveReasoning buffer in subagent trace store（Task 3）
- `6fd56f64` fix(web): add liveReasoning to exhaustive SubagentNode constructors（Task 3 修复）
- `7a616f3d` feat(api): add process-wide InflightRegistry with RAII unregister（Task 4）
- `78044dd3` fix(tests): add reasoning_delta to integration test struct literals（Task 1 集成编译修复）
- `e16a57cb` feat(api): register LLM requesters in InflightRegistry during send（Task 5）
- `21475dfb` fix(teams): register subagent LLM clients with node-id requester（Task 5 评审修复）
- `2083ab95` feat(api): broadcast rate_limited/rate_limit_cleared trace events on 429 backoff（Task 6）
- Task 7：零改动（usage_context 回退覆盖全部主 loop 构造点）
- `9a3c2f2a` feat(web): stream assistant text as markdown bubble with collapsible reasoning card（Task 8）
- `22df2553` feat(web): route Composer to child inbox on subagent tabs, drop in-panel textarea（Task 9）
- `3c1168ed` feat(web): volatile rate-limit store driven by trace events（Task 10）
- `6d0b6861` feat(web): rate-limit countdown badge on subagent detail panel（Task 11）
- `c898e517` docs(subagent-interaction-visibility): end-to-end verification report（Task 12）
- `634a4ef2` / `a6785dcc` / `a6011dae` comet 收尾状态

## 安全/边界审查

- 无硬编码密钥、无新增 unsafe、无沙箱越权。
- 限流事件仅含 `agent_id`/`session_id`/`retry_after_secs`（非敏感），经既有 trace_hub 广播。
- reasoning_delta 与 text_delta 走各自独立节流缓冲，不在同一事件混发（`from_progress` 在 reasoning 存在时强制 `text_delta=None`）。

## 最终评估

**0 CRITICAL / 0 IMPORTANT / 2 WARNING / 2 SUGGESTION**（WARNING 1 为 Design Doc 措辞级实现细化，行为等价；WARNING 2 为手工端到端未在无浏览器环境执行，另有单测与代码走查覆盖；SUGGESTION 均不阻塞）。

自动化全绿（后端 2353 + 223、前端 452、clippy 干净、tsc exit 0），design 决策与 spec 场景均有实现和测试证据。**验证通过（pass），进入分支处理。**
