---
comet_change: subagent-interaction-visibility
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-22-subagent-interaction-visibility
status: final
---

# Design Doc: subagent 面板交互与可观察性

## 用户确认的设计决策（深度设计轮）

### 决策 1：限流信号 = InflightRegistry 注册表精确路由

- **进程级注册表**：`agent_id + session_id ↔ inflight 请求` 映射。调用方（subagent_loop 的每次 LLM 调用；主 loop 同样注册）在 send 前注册、完成/失败后注销。
- **ApiClient 退避点查表发事件**：`api/mod.rs` 429 sleep 前查注册表 → `TraceEvent`（新 kind `rate_limited`，携带 agent_id/session_id/剩余秒数）经 trace_hub 广播；退避结束或请求成功 → `rate_limit_cleared`（生命周期对称，复用 question_pending/resolved 双事件模式）。
- **主 loop 也注册**：事件层覆盖主会话限流（本期不做主 UI 消费，通道就绪）。
- 否决 session 级降级匹配：多 subagent 并发限流时徽标会全亮（保守显示），注册表成本中等但路由精确。
- 风险：注册表生命周期（panic/早退泄漏）→ 注销用 RAII guard（drop 即注销）。

### 决策 2：思考流 = 流式主渲染，轮询结构兜底

- 后端：`RoundObserver` 增 `on_reasoning_delta`；`SubagentProgress` 与 `TraceEvent` 增 `reasoning_delta: Option<String>`（skip_serializing_if None，replay 无字段反序列化兼容）。
- 前端：`subagentTraceStore` 增 liveReasoning 缓冲（与 liveText 同语义：非终态追加、终态清除+result 权威替换）。
- 渲染：`SubagentDetailPanel` 正文升级为 markdown 气泡（ReactMarkdown，与 SubagentMessages assistant 渲染一致）；reasoning 为区别样式的折叠气泡（默认折叠、可展开）。**流式为主渲染源**（活跃轮次），3s 轮询仅作结构数据兜底（children/状态），终态以 result 权威替换（SSE Lagged 丢帧兜底，现状语义保留）。

### 决策 3：Composer 复用 = App 层路由切换

- `App.tsx` 按 activeTab 类型路由：subagent tab 下 Composer `onSend` → `sendChildMessage`（rootSessionId + targetCap）、`onStop` → `cancelChild`；chat tab 走现有主会话回调。
- targetCap 判定由 SubagentDetailPanel 上移暴露（共享 store 或回调）；subagent 终态/targetCap 失效时禁用发送（判活）。
- 面板内简易 textarea/sendReply 移除（单一输入口）。
- Composer 上方模型/权限 chips 不动（本就绑定主会话 store，只读跟随）。

## 测试策略

- **后端单测**：reasoning_delta 进 TraceEvent（+ replay JSON 无字段反序列化）；InflightRegistry insert/remove（RAII 注销）；429 退避触发 rate_limited/rate_limit_cleared 事件对（Retry-After 传递）；TUI trace 消费不受新字段影响。
- **前端测试**：liveReasoning 累积/终态清除；markdown 气泡 + reasoning 折叠渲染；限流徽标出现/消失/倒计时/非限流不显示；Composer 路由分流（subagent tab vs chat tab）；终态禁用发送。
- **端到端手工**：Composer 发消息→轮边界消费；正文+reasoning 流式无 3s 延迟；低配额人为触发 429→徽标→恢复。

## 边界条件

- 多 subagent 并发限流：注册表按 agent_id 精确路由，各自面板独立亮灭。
- SSE 丢帧（Lagged）：best-effort 缓冲 + 终态权威替换（保留现状兜底）。
- 旧 daemon + 新前端：无 reasoning_delta 字段→不渲染 reasoning；无限流事件→无徽标（降级安全）。
- 旧前端 + 新 daemon：忽略新字段/新 kind（serde 向后兼容 + 前端 dispatch 白名单外忽略）。
- subagent 运行中切 tab：SSE 事件继续累积（store 层无 tab 依赖）；回看时由轮询结构兜底。
- Composer 发送时 subagent 已终态：判活禁用（提示已结束，引导用重试）。

## Spec Patch

无——delta spec 场景已覆盖三需求（Composer 复用/流式展示/限流徽标）；决策 1 的「主 loop 事件预留」在 proposal 的 Impact 已含 api/mod.rs，属实现层细化，无规格级新增场景需要回写。
