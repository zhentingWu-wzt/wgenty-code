# Comet Design Handoff

- Change: subagent-interaction-visibility
- Phase: design
- Mode: compact
- Context hash: 4ce6e7de6a97b9ffee6f37c74136f884a2090dd5ba4905fc85193cd78d8ddcd4

Generated-by: comet-handoff.sh

OpenSpec remains the canonical capability spec. This handoff is a deterministic, source-traceable context pack, not an agent-authored summary.

## openspec/changes/subagent-interaction-visibility/proposal.md

- Source: openspec/changes/subagent-interaction-visibility/proposal.md
- Lines: 1-26
- SHA256: c391a57e53490d04bdcd4f75557a2146e7b44cdcbf8f5195f25d44172aebc9b2

```md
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
```

## openspec/changes/subagent-interaction-visibility/design.md

- Source: openspec/changes/subagent-interaction-visibility/design.md
- Lines: 1-52
- SHA256: 46551e408218c0868d7a3a43413e9e5019fb82a6514f5c584b9443edac647946

```md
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
```

## openspec/changes/subagent-interaction-visibility/tasks.md

- Source: openspec/changes/subagent-interaction-visibility/tasks.md
- Lines: 1-32
- SHA256: b341f8cc619c5caf89cefb618c7f5428d63351ae51117196957e6f3b950abee9

```md
## 1. Composer 复用（subagent tab 交互）

- [x] 1.1 App.tsx：activeTab 为 subagent tab 时，Composer 的 onSend 路由到 `sendChildMessage`（rootSessionId + targetCap）、onStop 路由到 `cancelChild`；targetCap 由 SubagentDetailPanel 暴露（回调/共享 store）
- [x] 1.2 SubagentDetailPanel：移除面板内简易 textarea/sendReply/相关状态；「取消」按钮保留（等效路径）
- [x] 1.3 验证模型与权限 chips 在 subagent tab 下跟随主会话展示（现状即跟随，确认无 tab 条件渲染）
- [x] 1.4 前端测试：subagent tab 下 Composer 发送走 child inbox、Stop 调 cancelChild、chips 渲染

## 2. reasoning 流（后端事件）

- [x] 2.1 `src/teams/subagent_loop.rs`：RoundObserver 增 `on_reasoning_delta`；流处理中提取 reasoning_content 并回调
- [x] 2.2 `src/teams/trace_sink.rs`：TraceEvent 增 `reasoning_delta: Option<String>`（skip_serializing_if None，向后兼容）；from_progress 映射
- [x] 2.3 后端单测：reasoning delta 进 TraceEvent、replay JSON 无该字段可反序列化
- [x] 2.4 验证 TUI trace 消费不受影响（新增字段可忽略）

## 3. 流式思考展示（前端渲染）

- [x] 3.1 `web/src/state/subagentTraceStore.ts`：SubagentNode 增 liveReasoning 缓冲（与 liveText 同语义：非终态追加、终态清除）
- [x] 3.2 SubagentDetailPanel：LiveTextCard 升级——assistant 正文以 markdown 气泡实时渲染；reasoning 以区别样式的折叠气泡实时渲染；活跃轮次流式优先于轮询消息列表；终态权威替换保留
- [x] 3.3 前端测试：reasoning_delta 累积、终态清除、markdown 渲染、流式优先于轮询刷新

## 4. 限流徽标

- [x] 4.1 `src/api/mod.rs`：429 退避处（sleep 前后）挂通知回调（携带可用的 requester 标识——优先 agent_id+session_id，侵入大则降级 session_id）
- [x] 4.2 通知→ trace 事件：新增 TraceEventKind（rate_limited / rate_limit_cleared，生命周期对称）经 trace_hub 广播；请求成功或退避结束后发 cleared
- [x] 4.3 SubagentDetailPanel：状态 meta 行加「限流等待中 · 剩余 Ns」徽标（text-warning、倒计时），由限流事件驱动，不进持久 store
- [x] 4.4 后端单测：429 触发 pending/cleared 事件对、Retry-After 传递；前端测试：徽标出现/消失/非限流不显示

## 5. 端到端验证与收尾

- [x] 5.1 手工清单：subagent tab Composer 发消息→轮边界消费；正文+reasoning 流式出现；人为限流（低配额测试或 mock）→徽标出现→恢复消失
- [x] 5.2 运行后端（teams/api 模块）与前端（panel/store/Composer）测试
- [x] 5.3 验证报告：specs 场景逐条核对，写入 verification-report.md
```

## openspec/changes/subagent-interaction-visibility/specs/subagent-interaction-visibility/spec.md

- Source: openspec/changes/subagent-interaction-visibility/specs/subagent-interaction-visibility/spec.md
- Lines: 1-63
- SHA256: 8fcb14532fdea9391422d9a7943a0f5e20723b10806b9a9ab106a7f8f86b6687

```md
## Purpose

Subagent 面板的交互与可观察性：主 Composer 在 subagent tab 下复用、assistant 正文与 reasoning 的流式展示、限流退避期间的状态徽标，让 subagent 从黑盒变成可交互、可观察的工作视图。

## ADDED Requirements

### Requirement: subagent tab 下复用主 Composer

当用户切换到 subagent 详情 tab 时，页面底部的主 Composer SHALL 保持可用，发送的消息路由到该 subagent 的 inbox（下一轮边界生效）；Stop 按钮取消该 subagent；模型与权限模式 chips 跟随主会话状态展示。面板内的简易消息输入区 SHALL 移除，避免两处输入。

#### Scenario: subagent tab 发送消息

- **WHEN** 用户在 subagent tab 下的 Composer 输入并发送
- **THEN** 消息进入该 subagent 的 inbox，其在下一个轮边界消费该消息
- **AND** 面板消息列表出现该用户消息

#### Scenario: subagent tab 停止运行

- **WHEN** subagent 运行中，用户点击 Composer 的 Stop
- **THEN** 该 subagent 被取消（与面板「取消」按钮等效）

#### Scenario: 模型与权限状态跟随主会话

- **WHEN** subagent tab 激活
- **THEN** Composer 上方的模型与权限模式 chips 显示主会话当前状态（与主聊天 tab 一致）

### Requirement: assistant 正文与 reasoning 流式展示

subagent 运行期间，其面板 SHALL 通过 SSE 流实时渲染 assistant 正文（markdown 气泡）与 reasoning（推理链，可折叠样式），不依赖 3 秒轮询的完整消息刷新。

#### Scenario: 正文流式渲染

- **WHEN** subagent 的 assistant 正文 token 流产生
- **THEN** 面板对应气泡以 markdown 渲染增量追加，延迟不超过网络传输（无轮询间隔）

#### Scenario: reasoning 流式渲染

- **WHEN** 模型返回 reasoning 内容流
- **THEN** 面板以区别于正文的折叠样式实时展示 reasoning 增量

#### Scenario: 终态以最终结果为准

- **WHEN** subagent 到达终态（completed/failed/cancelled）
- **THEN** 流式缓冲被终端事件的权威结果替换，避免丢帧导致的残缺文本

### Requirement: 限流退避状态徽标

LLM 请求被 429 限流并进入退避等待时，对应 subagent 的面板状态区 SHALL 显示「限流等待中」徽标（含剩余等待时长），退避结束或请求成功后自动消失。

#### Scenario: 退避期间显示徽标

- **WHEN** subagent 的 LLM 请求收到 429 并开始退避等待
- **THEN** 其面板状态区显示限流徽标与剩余等待时间

#### Scenario: 恢复后徽标消失

- **WHEN** 退避结束且重试请求发出
- **THEN** 徽标自动移除，无需手动刷新

#### Scenario: 非限流等待不显示

- **WHEN** subagent 因工具执行、思考或普通网络延迟而等待
- **THEN** 不显示限流徽标（该徽标仅指示 429 退避）
```

