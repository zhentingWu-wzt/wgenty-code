---
comet_change: subagent-streaming-visibility
role: technical-design
canonical_spec: openspec
status: final
archived-with: 2026-12-04-subagent-streaming-visibility
status: final
---

# Design: subagent-streaming-visibility — 子代理流式实时文字可见性

## Context

见 OpenSpec change `subagent-streaming-visibility` 的 proposal/design（canonical）。本 Design Doc 是 brainstorming 收敛后的**实现级**技术设计。上游关键事实：

- 子代理经 `StreamStyle::subagent()`（`src/agent/runtime/loop_.rs:68`）强制非流式（`prefer_non_stream: true`），装配点 `src/teams/subagent_loop.rs:1354`。
- 子代理 `LoopHooks::emit`（`src/teams/subagent_loop.rs:389`）只放行 `StreamError`，其余 `RuntimeEvent` 全丢弃。
- `SubagentObserver` 在轮次边界捕获全文快照（`on_round_start` → Thought 事件 + `text_snapshot`），终态投递语义成熟。
- trace hub 广播 → SSE/WS 推送链路在产（审批卡片已验证）。
- 进程并发闸 `LLM_INFLIGHT_SEMAPHORE`（`max_concurrent_llm_requests` 默认 8）覆盖主 + 子代理。

## Goals / Non-Goals

**Goals:** 子代理默认流式；正文增量实时到 TUI/Web；非流式回退不劣化；全链路可配置关闭。

**Non-Goals:** 结果投递协议不变；工具顺序/审批链路不变；SQLite 不存 token 级 delta；RLM/run_script/fallback 路径不做流式；reasoning 增量不转发（用户确认仅正文）。

## Decisions

### D1: 桥接 = LoopHooks::emit 内联处理（方案 A，用户确认）

`SubagentHooks::emit` 拦截 `ContentDelta` → 节流聚合 → `RoundObserver::on_text_delta`。

白名单语义（硬约束）：

| RuntimeEvent | 行为 |
|---|---|
| `ContentDelta` | 节流聚合 → `on_text_delta` |
| `StreamError` | 既有日志（不变） |
| `StreamDone` / `UsageUpdate` / `ReasoningDelta` / 其余 | 丢弃 |

`StreamDone` 绝不能透传——`DaemonEventSink` 会误触发 `TurnDone` 结束宿主轮次。测试锁定白名单。

备选（否决）：独立 `SubagentStreamForwarder` 组件——为节流器引入新组件与生命周期管理，改动面不成比例。

### D2: 节流器 = 纯函数 + Instant 字段

```rust
struct DeltaThrottle { buffer: String, last_flush: Instant }
const DELTA_FLUSH_INTERVAL_MS: u64 = 250;
const DELTA_FLUSH_CHARS: usize = 200;
// push(&mut self, delta) -> Option<String>  双阈值满则返回并清空
// flush(&mut self) -> Option<String>        轮次边界/终态强制取走残余
```

无 mock 时钟：测试直接构造 `Instant`。hooks 持 `Mutex<DeltaThrottle>`；`observer: Weak<dyn RoundObserver>` 防循环持有。

### D3: trait 扩展 = 仅 `on_text_delta`

`RoundObserver`（`src/agent/runtime/ports.rs:120`）加默认空实现 `fn on_text_delta(&self, _text: &str) {}`。不加 reasoning 方法（不转发，YAGNI）。既有实现者零改动。

`SubagentObserver::on_text_delta`：构造非终态 `SubagentProgress { text_delta: Some(t), text_snapshot: None, .. }`，复用既有 `emit` 链。`emit` 签名加 `text_delta: Option<String>`（终态调用方传 `None`，既有语义不变）。轮次边界 `on_round_start` / `on_tool_start` 先 `flush()` 残余。

### D4: 载荷 = `SubagentProgress.text_delta` 可选字段

`src/progress.rs`：`#[serde(default)] pub text_delta: Option<String>`。旧 JSON → `None`；新 JSON → 旧消费者忽略。所有现有构造点补 `None`。终态 `text_snapshot` 投递协议不动。

### D5: trace/UI = delta 即普通 trace 事件

`TraceSink::from_progress`：`text_delta: Some` → 非终态事件（`result=None`，新 `text_delta` 载荷），过既有脱敏管线。SQLite transcript store 不消费 delta。SSE/WS 零改动透传。

UI（用户确认）：
- TUI 状态栏：当前工具旁显示末尾 ~80 字符摘要（`…` 前缀，滚动更新）；聚焦视图全量实时流，终态收口。
- Web：`types.ts` 加 `text_delta?: string`；store 实时 append；默认显示末尾若干行 + 点击展开完整流；终态以 `text_snapshot` 替换 buffer；折叠状态纯 UI。

### D6: 配置 = 装配点覆写，不改常量

`SubagentLimits` 加 `streaming: bool`（serde default `true`）。装配点：`StreamStyle::subagent()` 后按配置覆写 `prefer_non_stream: !streaming`。

**非流式回退 = 两级语义（final-review 修正）**：本文初版声称"非流式回退复用既有 `stream_with_retry` 降级，无新代码路径"——该声称有误：既有共享 loop 对流式 Err 只有 payload-too-large 特殊处理，否则整轮直接失败，**不存在任何动态降级路径**，本次新增。按失败阶段区分：

- **连接级失败**（`open_chat_stream` 直接 Err，即本轮未产出任何 delta）：回退 `complete_non_stream` 完成当前轮——provider 不支持流式时子代理不再整轮失败，避免重复文本（此前无增量）。
- **mid-stream 失败**（已产出增量后重试耗尽）：维持该轮失败，不回退非流式（避免增量/快照重复）；错误信息（事件与返回 Err）追加提示 `set agent.subagent.streaming=false to fall back`。

实现：`LoopTurnState.stream_deltas_emitted`（每轮流式调用前置 false）+ `StreamRetryOpts.deltas_emitted: &mut bool` 输出参数（`stream_response` 在派发首个 content/reasoning delta 时置 true）区分两类 Err；主 agent（tui_daemon/default StreamStyle）路径行为零变化。

### D7: 并发闸语义不变

流式长连接占同一 permit。默认 8 = 主 1 + 子 5 + 余量 2。README 写容量公式；429 由既有 `rate_limit_retry_wait` 兜底。

## Risks / Trade-offs

- [高频 delta 打满 bounded broadcast] → 250ms/200 字符节流；满则丢既有语义兜底。
- [hooks 误放行语义事件 → UI TurnDone 误触发] → 白名单硬约束 + 单测锁定。
- [5 并发流式挤占主 agent 闸] → 容量公式文档化；极端场景可关子代理流式。
- [trait 扩展兼容性] → 默认空实现。

## Migration Plan

配置开关默认关落 → 流式+observer → 载荷/trace → UI → 默认翻 true。每步独立可验证。回滚：开关置 false。

## Testing Strategy

1. 节流纯函数：双阈值、flush 残余、空 buffer。
2. hooks 白名单：ContentDelta 转发、StreamDone/UsageUpdate/ReasoningDelta 不漏。
3. observer：progress 形状（delta 有值/snapshot None）、终态投递不变。
4. 配置：默认 true/false 反序列化、StreamStyle 产物断言。
5. 集成：`daemon_ws_push.rs` delta 场景、SSE/WS 等价 + 脱敏。
6. 既有守卫：`subagent_runtime_inherits_stream_resilience_settings`、终态 snapshot 测试。
