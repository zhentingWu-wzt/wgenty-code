# 设计：subagent 面板交互与可观察性

comet_change: subagent-interaction-visibility

## Context

- `SubagentDetailPanel`（web/src/features/panels/）当前：3s 轮询 `getAgentSelf`/`navigateAgentView` 拉取消息列表；SSE `text_delta` 仅渲染纯文本尾部折叠卡（LiveTextCard）；底部简易 textarea 调 `sendChildMessage`（inbox 注入）；「取消」按钮调 `cancelChild`（需 targetCap）。
- 主 Composer（web/src/features/chat/Composer.tsx）的 onSend/onStop/onCommand/onSteer 绑定主会话；SessionTabBar:36 注释明确 subagent tab 只切活动 tab 不动 Composer。
- 后端 trace 链路：`subagent_loop.rs` RoundObserver（on_text_delta 等）→ SubagentProgress → `trace_sink.rs` TraceEvent → trace SSE。TraceEvent 无 reasoning 字段、无限流字段。
- 429 退避在 `api/mod.rs`（RATE_LIMIT_BACKOFF 2s~30s）静默 sleep+重试，持有 inflight permit。
- 模型/权限 chips 是 Composer 上方的独立组件，读主会话 store。

## Goals / Non-Goals

**Goals:** 三需求最小闭环——Composer 复用路由、正文+reasoning 流式渲染、限流徽标。

**Non-Goals:** 限流算法调优；subagent 树结构；主聊天流展示 subagent 过程；subagent 独立模型/权限切换（chips 只读跟随主会话）。

## Decisions

### D1: Composer 复用 = App 层路由切换，不改 Composer 内部

App.tsx 根据 activeTab 类型（chat vs subagent:nodeId）给 Composer 传不同的 onSend（sendChildMessage）/onStop（cancelChild）回调；chips 组件不动（本来读主会话 store，跟随展示即需求语义）。面板内 textarea 与 sendReply 移除，targetCap 判定逻辑上移 App 或由 panel 向 App 暴露。备选：Composer props 加 target 上下文对象——更「干净」但 props 面扩大且 chips 语义要重定义，否决。

### D2: reasoning 流 = RoundObserver 扩展 + TraceEvent 增字段，复用 text_delta 通道模式

`on_reasoning_delta` 加入 RoundObserver（subagent_loop 内从流处理提取 reasoning_content）；TraceEvent 增 `reasoning_delta: Option<String>`（与 text_delta 并列，向后兼容——旧前端忽略）。前端 subagentTraceStore 增 liveReasoning 缓冲（与 liveText 同语义，终态清除）；SubagentDetailPanel 渲染为区别样式的折叠气泡。备选：新事件 kind——否决，progress 事件已按 node_id upsert，加字段最小且回放兼容（replay 的 JSON 无该字段按 None 反序列化）。

### D3: 流式展示去轮询依赖 = liveText/liveReasoning 为主渲染源，轮询仅兜底

现状 LiveTextCard 在非终态显示、终态被 result 替换。改为：流式气泡与轮询消息列表并存但流式优先（活跃轮次的 assistant 输出用流，历史轮次用轮询消息）；轮询间隔不变（结构数据仍需），但输出不再等轮询。终态权威替换保留（丢帧兜底）。

### D4: 限流徽标 = ApiClient 退避处回调 → 进程级广播 → trace 事件 → 面板徽标

api/mod.rs 429 退避点（现有 sleep 处）挂回调通知（携带 session_id/agent_id 需从请求上下文传入——当前 ApiClient 不知道调用者；方案：请求发送前由 subagent_loop 注册「当前 inflight 与 agent 关联」，或退避通知进全局通道由前端按 session 匹配）。TraceEvent 复用 question 的 kind 扩展（新 kind: rate_limited / rate_limit_cleared）或 progress 事件加布尔字段——设计阶段倾向新 kind（生命周期对称，前端 dispatch 清晰）。

风险：429 退避点在 ApiClient 层，拿不到 agent_id 上下文。需在 send 请求的扩展参数中携带 requester 标识（subagent_loop 传入 agent_id + session_id）。若改动侵入性大，降级为只携带 session_id（主 loop 与单 subagent 场景下足够区分；多 subagent 并发限流时显示为该 session 的 subagent 面板通用徽标）。

### D5: 面板徽标渲染 = 状态区瞬时态

SubagentDetailPanel 状态 meta 行（⏱/tokens/round/🔧 旁）加限流徽标（text-warning 样式，显示剩余秒数倒计时），由 trace 事件驱动 set/unset，不进 store 持久态（UI 瞬时状态放组件内）。

## Risks / Trade-offs

- [D4 的 requester 上下文传递可能侵入 ApiClient 接口] → 若侵入大，降级 session 级匹配（见 D4），tasks 中留检查点
- [多 subagent 并发 + SSE 事件按 node_id upsert] → 限流事件带 agent_id 时路由精确；降级模式下全 subagent 面板都亮徽标（可接受的保守显示）
- [text_delta/reasoning_delta 丢帧（SSE Lagged）] → 现状已有 best-effort 语义 + 终态权威替换，D3 保留该兜底
- [Composer 复用后主会话发送语义混淆] → tab 切换即路由切换（SessionTabBar 现有语义），发错目标的风险与现状 tab 语义一致

## Migration Plan

纯增量（新事件字段、新 kind、前端组件路由），无协议破坏。旧 daemon + 新前端：无 reasoning 字段→不渲染 reasoning；无限流事件→无徽标。回滚 = revert。
