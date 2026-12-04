# Design: subagent-streaming-visibility

## Context

见 `proposal.md - Why`。现状关键事实：

- 子代理通过 `StreamStyle::subagent()`（`src/agent/runtime/loop_.rs:68-76`）强制非流式整轮请求（`prefer_non_stream: true`），装配点在 `src/teams/subagent_loop.rs:1354`。
- 子代理循环的事件出口（`subagent_loop.rs:389-392`）对 `RuntimeEvent` 只放行 `StreamError` 写日志，其余全丢弃；子代理对外的唯一通道是 `RoundObserver → SubagentProgress`。
- `SubagentObserver` 已在 `on_round_start` 捕获每轮助手全文到 `text_snapshot` + Thought 事件（`subagent_loop.rs:888-918`），终态投递语义成熟。
- 实时推送基础设施完备：`trace_hub()` 全局广播、SSE 端点 `GET /api/v1/subagents/trace/stream`、WebSocket push 通道均已在产，PermissionBridge 审批卡片已验证"子代理事件实时推 UI"链路可行。
- 进程级并发闸 `LLM_INFLIGHT_SEMAPHORE`（`max_concurrent_llm_requests`，默认 8）覆盖主循环 + 子代理全部 LLM 请求。

## Goals / Non-Goals

**Goals:**
- 子代理默认流式请求，文字/推理增量实时到达 TUI/Web。
- 增量事件复用既有 trace 推送通道（SSE/WS），脱敏、慢订阅者丢弃语义一致。
- 非流式回退路径行为不劣化（轮次边界快照）。
- 全链路可配置关闭，便于排查。

**Non-Goals:**
- 不改变子代理结果投递协议（终态 `text_snapshot`/mailbox 合成语义不动）。
- 不改变子代理工具执行顺序（仍 sequential）、权限审批链路。
- 不做子代理文字流的 token 级持久化（SQLite 只存轮次边界 Thought + 终态，增量仅实时展示；全量重建由既有轮次快照保证）。
- 不为 RLM pipeline / run_script / fallback 路径做流式（仅主派发路径）。

## Decisions

### D1: 流式切换 = `StreamStyle::subagent()` 翻转 `prefer_non_stream`，加配置开关

子代理统一改 `prefer_non_stream: false`，装配点不散改。新增配置 `agent.subagent.streaming`（默认 `true`），关闭时恢复旧值——开关在构造 `StreamStyle` 处读取，单一决策点。

备选（否决）：给 `LlmPort` 加子代理专用流式方法——改动面大，且非流式回退已由 loop 的 stream retry/`chat_completion` 机制覆盖（`stream_with_retry` 失败重试耗尽后的既有降级路径）。

### D2: 增量通道 = 复用 `EventSink` + `RoundObserver` 双口，新增 `on_text_delta` 观察者方法

`RoundObserver`（`src/agent/runtime/ports.rs:120-127`）加默认空实现 `on_text_delta(&self, delta: &str)` 与 `on_reasoning_delta`（默认空实现保证其他实现者零改动）。子代理循环把 `EventSink` 的 `ContentDelta`/`ReasoningDelta` 桥接到 observer 的 delta 方法（而非走现在只放行 `StreamError` 的 `emit`），`SubagentObserver` 实现：节流聚合后发出带 delta 的非终态 `SubagentProgress`。

备选（否决）：直接放行 `RuntimeEvent` 走 `emit`——会把 `StreamDone`/`UsageUpdate` 等主 agent 语义事件漏进子代理通道，消费端要区分语义，容易踩 `DaemonEventSink` 的 `TurnDone` 类误触发；observer 路径语义单一。

### D3: 增量事件形状 = `SubagentProgress` 新增可选 `text_delta` 字段（终态语义不变）

`SubagentProgress`（`src/progress.rs`）加 `#[serde(default)] pub text_delta: Option<String>`（reasoning delta 合并进同一字段，UI 不需要区分两种来源——主 agent 的 UI 也是同样处理）。非终态事件 `text_snapshot` 保持既有行为（轮次边界更新），delta 事件 `text_snapshot` 为 None。序列化向后兼容：旧消费者忽略未知字段。

节流：每 ~250ms 或累积 ≥ 200 字符聚合一次再发，避免高频小 delta 打爆 trace hub 广播（bounded channel 满则丢——已有语义）。

### D4: 非流式回退 = 既有 stream retry 失败降级，无需新代码路径

`stream_with_retry`（`src/agent/runtime/stream.rs`）耗尽重试后 loop 既有行为回退非流式 `chat_completion`（`prefer_non_stream` 翻转后此路径保留）。provider 不支持流式时（连接即失败）走同一路径。规格中的 fallback 场景由既有测试模式覆盖（参考 `loop_tests.rs` 既有 `StreamStyle::subagent()` 用例）。

### D5: trace 推送 = delta 事件映射为既有 `TraceEvent` 的新载荷形态

`TraceSink`（`src/teams/trace_sink.rs:144` `from_progress`）对新 `text_delta` 字段映射为非终态 trace 事件（`result` 载荷为 None，新增 delta 载荷），SSE/WS 下游透传。脱敏复用同一管线。SQLite transcript store 不消费 delta（存轮次快照即可，见 Non-Goals）。

### D6: 容量与并发闸不动

`max_concurrent_llm_requests` 语义不变：流式长连接同样占一个 permit。默认 8 = 主 agent 1 + 子代理 5 + 余量 2，429 兜底由既有 `rate_limit_retry_wait` 处理。文档更新 README 配置表说明容量关系。

## Risks / Trade-offs

- [高频 delta 打满 bounded broadcast，TUI 渲染抖动] → D3 节流聚合（250ms/200 字符）；UI 侧增量 append 即可。
- [provider 流式兼容性参差（部分 OpenAI-compatible 端点流式有怪癖）] → D1 配置开关一键关回非流式；D4 回退路径行为不劣化。
- [并发满载时主 agent 流被 5 个子代理流挤压排队，感知变慢] → 闸默认 8 有余量；极端配置下用户可调闸或关子代理流式。README 写明容量公式。
- [`RoundObserver` trait 扩展的兼容性] → 默认空实现，所有第三方实现者不破坏。
- [reasoning 增量泄露敏感推理（部分 provider 推理内容含工具敏感参数）] → 走既有脱敏管线；且 reasoning delta 与 text delta 合并前经同一 `redact` 处理。

## Migration Plan

1. 落地顺序：配置开关（默认关）→ 流式翻转 + observer delta → progress/trace 载荷 → UI 渲染 → 开关默认翻 true。
2. 每步独立可验证（见 tasks.md），全程 `cargo test` 守护。
3. 回滚：配置开关置 false 即回到现行为；代码回滚无数据迁移问题（新字段 serde 向后兼容）。

## Open Questions

- Web 聚焦视图的 delta 渲染是否要折叠长文字（展开/收起交互）——UI 细节，实现时定。
