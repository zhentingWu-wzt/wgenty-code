## Why

Subagent 在 web 端是「黑盒」：详情面板只有 3 秒轮询的只读消息列表和一个简易 textarea，主聊天的 Composer（发送/Stop/模型与权限 chips）在 subagent tab 下不可用；assistant 正文流已有 SSE 事件但渲染为纯文本折叠卡且无 reasoning；限流退避（429，最长 30s）完全静默，用户只能看到「卡住了」。三个缺口叠加，用户无法与 subagent 交互、无法看到它在想什么、无法知道它为什么慢。

## What Changes

- subagent tab 下复用主 Composer：发送（走子代理 inbox，轮边界生效）、Stop（取消子代理）、模型与权限模式 chips 跟随主会话展示；面板内简易 textarea 移除。
- subagent 面板流式思考过程：assistant 正文 + reasoning 以 markdown 气泡实时渲染（SSE 流驱动，去除 3s 轮询对输出展示的延迟），后端补 reasoning_delta 事件。
- 限流可见性：LLM 请求 429 退避期间，对应 subagent 面板状态区显示「限流等待中」徽标（含剩余等待时间），恢复后自动消失；后端在退避发生时发 trace 事件。

## Capabilities

### New Capabilities

- `subagent-interaction-visibility`: subagent tab 的 Composer 交互复用、assistant 正文+reasoning 流式展示、限流退避状态徽标——subagent 面板从只读观察台升级为可交互、可观察的工作视图。

### Modified Capabilities

（无既有 capability 的规格级行为变更：Composer 复用是前端组件路由行为，属新 capability 的场景；限流事件为新增信号，不改既有 server-interaction-tools 规格。）

## Impact

- **后端**：`src/teams/subagent_loop.rs`（RoundObserver 扩展 reasoning delta、限流信号上报）、`src/teams/trace_sink.rs`（TraceEvent 增字段）、`src/api/mod.rs`（429 退避处回调）。
- **前端**：`web/src/App.tsx`（subagent tab 下 Composer 路由）、`web/src/features/panels/SubagentDetailPanel.tsx`（移除 textarea、流式渲染、限流徽标）、`web/src/state/subagentTraceStore.ts`、`web/src/features/chat/Composer.tsx`（props 扩展）。
- **测试**：trace 事件单测、panel 渲染测试、Composer 路由测试。
- **不涉及**：限流/并发算法调优、subagent 树结构、主聊天流。
