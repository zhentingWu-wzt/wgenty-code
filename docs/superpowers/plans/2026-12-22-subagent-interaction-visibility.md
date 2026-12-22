---
change: subagent-interaction-visibility
design-doc: docs/superpowers/specs/2026-12-22-subagent-interaction-visibility-design.md
base-ref: 9a66f632bb590b5afb5649ac5de5ab71c750f6f6
---

# subagent-interaction-visibility Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** subagent 面板从只读观察台升级为可交互、可观察的工作视图——subagent tab 下复用主 Composer（发送/Stop）、assistant 正文 + reasoning 经 SSE 流式渲染为 markdown 气泡、LLM 429 退避期间显示限流徽标。

**Architecture:** 后端三处扩展——`RoundObserver` 增 `on_reasoning_delta`（`NullEventSink` 白名单放行 `ReasoningDelta` 并走独立节流缓冲）；`TraceEvent`/`SubagentProgress` 增 `reasoning_delta: Option<String>`（serde 向后兼容）；429 退避点读取 `ApiClient.usage_context`（已带 session_id + agent_id）经 trace_hub 发 `rate_limited`/`rate_limit_cleared` 事件对。前端三处升级——`subagentTraceStore` 增 `liveReasoning` 缓冲与限流状态（`reasoning_delta` kind 事件、`rate_limited/cleared` kind 事件）；`SubagentDetailPanel` 移除面板内 textarea、LiveTextCard 升级为 markdown 气泡 + 可折叠 reasoning 气泡 + 限流徽标；`App.tsx` 按 activeTab 类型路由 Composer 的 `onSend`/`onStop` 到 `sendChildMessage`/`cancelChild`，targetCap/终态经共享 store 传递。

**Tech Stack:** Rust（tokio、serde、broadcast trace hub）；React + TypeScript（zustand、ReactMarkdown、vitest + @testing-library/react）。

## Global Constraints

- `TraceEvent` 新字段必须 `#[serde(default, skip_serializing_if = "Option::is_none")]`（旧 replay JSON 可反序列化，旧前端忽略新字段）
- `TraceEventKind` 新 variant 走 `snake_case` 序列化（`rate_limited` / `rate_limit_cleared` / `reasoning_delta`）
- reasoning 转发沿用 `text_delta` 的节流模式（`DeltaThrottle`），但 reasoning 与正文用**两个独立缓冲**，互不混合
- 终态语义不变：terminal 事件 `result` 权威替换，`liveText`/`liveReasoning` 均清空
- 限流事件**不落盘过滤、不进持久 store**：front-end 仅内存态；`TraceEvent::rate_limited` 持久化到 JSONL replay 无妨但 `reasoning_delta` 这类高频事件**跳过 JSONL 持久化**（只发 hub），与 `text_delta` 现状保持一致——实现时以 `text_delta` 现有持久化路径为准（`trace_hub_publish` 调用点），新事件走同一路径
- 判活禁用：subagent 终态或 targetCap 失效时 Composer 发送禁用（panel 写共享 store，App 读）
- 每任务 TDD：先失败测试后实现；`cargo fmt` + `cargo clippy -- -D warnings` 零容忍；前端 `npm run test`（vitest）
- 提交规范：Conventional Commits，英文

---

### Task 1: 后端 reasoning_delta 事件管线（trait + sink + TraceEvent + 单测）

**Files:**
- Modify: `src/agent/runtime/ports.rs:122-132`（`RoundObserver` trait 增默认方法）
- Modify: `src/teams/subagent_loop.rs:533-662`（`NullEventSink` 白名单 + `SubagentObserver::on_reasoning_delta`，SubagentObserver emit 在 `:1299` 附近）
- Modify: `src/progress.rs:110-149`（`SubagentProgress` 增字段）
- Modify: `src/teams/trace_sink.rs:80-200`（`TraceEvent` 增字段、`TraceEventKind` 增 variant、`from_progress` 映射）
- Test: `src/teams/subagent_loop.rs`（内联 `mod tests`，`:2090` 附近已有 whitelist 测试）、`src/teams/trace_sink.rs`（内联 `mod tests`，`:608` 起已有 `from_progress` 测试）

**Interfaces:**
- Consumes: `RuntimeEvent::ReasoningDelta(String)`（`src/agent/runtime/events.rs:37`，daemon 侧已由 `src/daemon/run_loop.rs:273` 消费过主会话）；`DeltaThrottle`（`src/teams/subagent_loop.rs` 既有）；`TraceEvent::from_progress(&SubagentProgress, &str)`
- Produces:
  - `fn on_reasoning_delta(&self, _text: &str) {}`（`RoundObserver` 默认 no-op，向后兼容所有既有 impl）
  - `SubagentProgress.reasoning_delta: Option<String>`（`#[serde(default)]`）
  - `TraceEvent.reasoning_delta: Option<String>` + `TraceEventKind::ReasoningDelta`
  - Task 5 前端依赖的 wire 形状：`{ kind: "reasoning_delta", node_id, session_id, reasoning_delta: "…" }`（非终态事件）

- [ ] **Step 1: 写失败测试**

在 `src/teams/subagent_loop.rs` 的 `mod tests` 追加（沿用 `:2101` 既有 whitelist 测试的 collector 模式；`TestObserver` shim 在 `:641`）：

```rust
#[test]
fn null_event_sink_forwards_reasoning_delta_on_separate_buffer() {
    // ReasoningDelta is now whitelisted (design decision 2): it must reach
    // on_reasoning_delta, NOT on_text_delta, and must not mix into the
    // text buffer.
    let texts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let reasonings = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = NullEventSink::for_test_split(texts.clone(), reasonings.clone());
    sink.emit(RuntimeEvent::ReasoningDelta("think-1 ".into()));
    std::thread::sleep(std::time::Duration::from_millis(260));
    sink.emit(RuntimeEvent::ReasoningDelta("think-2".into()));
    sink.emit(RuntimeEvent::ContentDelta("body".into()));
    std::thread::sleep(std::time::Duration::from_millis(260));
    sink.emit(RuntimeEvent::ContentDelta(" more".into()));
    assert_eq!(
        reasonings.lock().expect("poisoned").join(""),
        "think-1 think-2"
    );
    assert_eq!(texts.lock().expect("poisoned").join(""), "body more");
}
```

`for_test_split` 是测试辅助：与 `:603` 的 `for_test` 同模式，但 shim 实现 `on_reasoning_delta` 收集到第二个 Vec。同步把 `:2101` 既有测试里「ReasoningDelta must NOT be forwarded」的断言更新为新语义（白名单从 ContentDelta+StreamError 扩为 ContentDelta+ReasoningDelta+StreamError）。

在 `src/teams/trace_sink.rs` 的 `mod tests` 追加：

```rust
#[test]
fn from_progress_carries_reasoning_delta_on_non_terminal() {
    let p = SubagentProgress {
        status: SubagentStatus::Running,
        reasoning_delta: Some("chain".into()),
        ..progress_fixture()
    };
    let ev = TraceEvent::from_progress(&p, "sess-1");
    assert_eq!(ev.reasoning_delta.as_deref(), Some("chain"));
    assert_eq!(ev.kind, TraceEventKind::ReasoningDelta);
}

#[test]
fn from_progress_omits_reasoning_delta_on_terminal() {
    let p = SubagentProgress {
        status: SubagentStatus::Completed,
        reasoning_delta: Some("chain".into()),
        ..progress_fixture()
    };
    let ev = TraceEvent::from_progress(&p, "sess-1");
    assert_eq!(ev.reasoning_delta, None);
}

#[test]
fn replay_json_without_reasoning_delta_deserializes() {
    // Old replay lines (no reasoning_delta field, no new kind) stay valid.
    let json = r#"{"ts":1,"session_id":"s","node_id":"n","parent_id":null,"label":"l","status":"Running","round":null,"current_tool":null,"current_params":null,"elapsed_ms":0,"progress_delta":null,"token_budget_k":null,"cumulative_tokens":0,"error":null,"kind":"progress"}"#;
    let ev: TraceEvent = serde_json::from_str(json).expect("replay compat");
    assert_eq!(ev.reasoning_delta, None);
    assert_eq!(ev.kind, TraceEventKind::Progress);
}
```

`progress_fixture()` 若 tests 模块已有等价构造（`:608` 附近的测试用了什么构造方式就复用什么）；没有则在本模块新增一个返回默认 Running fixture 的辅助函数。

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test --lib teams:: -- --nocapture`
Expected: 编译失败（`on_reasoning_delta` / `reasoning_delta` / `ReasoningDelta` variant 不存在）

- [ ] **Step 3: 实现**

1. `src/agent/runtime/ports.rs` — 在 `on_text_delta`（`:131`）后加：

```rust
/// Live reasoning delta, forwarded only by streaming subagent
/// observers. Default no-op: existing implementers are unaffected.
fn on_reasoning_delta(&self, _text: &str) {}
```

2. `src/teams/subagent_loop.rs` — `NullEventSink`（`:533`）增第二个 `DeltaThrottle`（`reasoning_throttle: Mutex<DeltaThrottle>`）与 `forward_reasoning`（upgrade weak observer → `obs.on_reasoning_delta(text)`）；`EventSink::emit` 的 match 增：

```rust
RuntimeEvent::ReasoningDelta(delta) => {
    if let Some(text) = self
        .reasoning_throttle
        .lock()
        .expect("lock poisoned: reasoning throttle")
        .push(&delta)
    {
        self.forward_reasoning(&text);
    }
}
```

同步更新 `:577` 注释的白名单说明。`TestObserver`（`:648`）与 `for_test` shim 增 `on_reasoning_delta` no-op/收集实现；新增 `for_test_split`。

3. `SubagentObserver`（`:1299` `on_text_delta` 旁）实现 `on_reasoning_delta`：与 `on_text_delta` 同形，调 `self.emit(SubagentStatus::Running, Some(round), None, None, None)` 的扩展签名——`emit` 的 `text_delta` 参数后增 `reasoning_delta: Option<String>`（或在 emit 内部从字段读；选改动面最小的：把 emit 的最后一个参数从 `text_delta` 扩为 `(text_delta, reasoning_delta)` 或单独参数，保持既有调用点 `None`）。`SubagentProgress`（`src/progress.rs:128` 附近）在 `text_delta` 后增：

```rust
/// Live reasoning delta chunk (throttled). `Some` only on non-terminal
/// streaming progress events.
#[serde(default)]
pub reasoning_delta: Option<String>,
```

注意 `src/tui/app/server_side.rs:452` 的 `trace_event_to_progress` 构造 `SubagentProgress` 是穷举字段初始化，必须补 `reasoning_delta: ev.reasoning_delta.clone()`（否则编译错——这同时就是设计文档「TUI trace 消费不受新字段影响」的验证点）。

4. `src/teams/trace_sink.rs` — `TraceEvent`（`:80`）在 `text_delta` 后增：

```rust
/// Non-terminal live reasoning delta (throttled). `None` on terminal events.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub reasoning_delta: Option<String>,
```

`TraceEventKind`（`:131`）增 `ReasoningDelta` variant。`from_progress` 映射：

```rust
reasoning_delta: if p.status.is_terminal() {
    None
} else {
    p.reasoning_delta.clone()
},
kind: if p.reasoning_delta.is_some() && !p.status.is_terminal() {
    TraceEventKind::ReasoningDelta
} else {
    TraceEventKind::Progress
},
```

注意：`kind` 判别逻辑要处理同一 progress 同时携带 text_delta 与 reasoning_delta 的情况——简单起见：**reasoning_delta 存在时 kind=ReasoningDelta 且 text_delta 置 None**（emit 点本就分开发，observer 的 `on_text_delta`/`on_reasoning_delta` 各自只填自己那个字段），这样前端 dispatch 按 kind 单路消费，无需合并。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test --lib teams:: -- --nocapture`
Expected: PASS（含既有 whitelist / from_progress / replay 测试）

Run: `cargo test --lib tui:: -- --nocapture`（确认 `trace_event_to_progress` 编译与 TUI 消费不受影响）
Expected: PASS

- [ ] **Step 5: fmt + clippy + 提交**

```bash
cargo fmt
cargo clippy --lib -- -D warnings
git add src/agent/runtime/ports.rs src/teams/subagent_loop.rs src/progress.rs src/teams/trace_sink.rs src/tui/app/server_side.rs
git commit -m "feat(teams): stream reasoning deltas through subagent trace events"
```

---

### Task 2: 后端限流事件（429 退避点 → trace_hub）

**Files:**
- Modify: `src/api/mod.rs:449-530`（`send_with_retry_impl` 的 429 分支）
- Modify: `src/teams/trace_sink.rs:131-145`（`TraceEventKind` 增 `RateLimited`/`RateLimitCleared`；`TraceEvent` 增 `rate_limit_remaining_secs`；新增构造函数）
- Test: `src/api/mod.rs`（内联 `mod tests`，`:970` 起已有 `rate_limit_retry_wait` 测试）

**Interfaces:**
- Consumes: `self.usage_context: Option<UsageContext>`（`src/api/mod.rs:217`；`UsageContext { session_id: Option<String>, agent: Option<String>, .. }`，`src/usage/attribution.rs:68`——subagent 的 ApiClient 已在 `src/teams/subagent_loop.rs:1630` 通过 `for_subagent(Some(child_id), ...)` 带上 agent_id，**无需新注册表**，设计文档决策 1 的注册表被现有 usage_context 取代）；`trace_hub_publish(&TraceEvent)`（`src/teams/trace_sink.rs:71`，crate 内可见）；`rate_limit_retry_wait(status, &resp) -> Option<Duration>`（既有）
- Produces:
  - `TraceEventKind::RateLimited` / `TraceEventKind::RateLimitCleared`
  - `TraceEvent::rate_limit(session_id: &str, agent_id: Option<&str>, kind, remaining_secs: Option<u64>) -> TraceEvent`（Task 6 前端依赖的 wire 形状：`{ kind: "rate_limited", session_id, node_id: <agent_id>, rate_limit_remaining_secs: N }`）
  - `ApiClient` 内部辅助 `fn emit_rate_limit(&self, kind, remaining: Option<Duration>)`——usage_context 无 session_id 时静默跳过（降级安全）

- [ ] **Step 1: 写失败测试**

在 `src/api/mod.rs` 的 `mod tests` 追加（测试用 subscriber 模式：订阅 `trace_hub_subscribe()`，触发退避路径，断言收到事件对）。429 退避在 `send_with_retry_impl` 内，测试需要一个返回 429 的 mock server——看 `:970` 附近既有测试怎么构造 `reqwest::Response`（`response_with_retry_after` 是构造裸 Response；退避路径的端到端测试需要 `httpmock` 或本地 `TcpListener`，若项目已有 mock server 测试基建就复用，没有则把测试放在「通知辅助函数」层）：

```rust
#[tokio::test]
async fn rate_limit_events_emitted_with_session_and_agent() {
    let mut rx = crate::teams::trace_sink::trace_hub_subscribe();
    let client = ApiClient::new(test_settings()).with_usage_context(
        crate::usage::UsageContext::main("sess-429").for_subagent(Some("agent-7"), Some("subagent")),
    );
    client.emit_rate_limit(TraceEventKind::RateLimited, Some(Duration::from_secs(7)));
    client.emit_rate_limit(TraceEventKind::RateLimitCleared, None);
    let ev1 = rx.recv().await.expect("pending event");
    assert_eq!(ev1.kind, TraceEventKind::RateLimited);
    assert_eq!(ev1.session_id, "sess-429");
    assert_eq!(ev1.node_id, "agent-7");
    assert_eq!(ev1.rate_limit_remaining_secs, Some(7));
    let ev2 = rx.recv().await.expect("cleared event");
    assert_eq!(ev2.kind, TraceEventKind::RateLimitCleared);
    assert_eq!(ev2.rate_limit_remaining_secs, None);
}

#[tokio::test]
async fn rate_limit_event_skipped_without_session_context() {
    let mut rx = crate::teams::trace_sink::trace_hub_subscribe();
    let client = ApiClient::new(test_settings()); // no usage_context
    client.emit_rate_limit(TraceEventKind::RateLimited, Some(Duration::from_secs(3)));
    // No event: recv times out.
    assert!(tokio::time::timeout(Duration::from_millis(100), rx.recv()).await.is_err());
}
```

`test_settings()` 复用本文件既有测试的 settings 构造（`:970` 附近测试用什么就用什么）。再补一个退避路径集成测试（若 mock 基建允许）：请求收到 429 + `Retry-After: 1` → 断言先收到 `rate_limited`(remaining≈1) 后收到 `rate_limit_cleared`。

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test --lib api:: -- --nocapture`
Expected: 编译失败（`emit_rate_limit` / `RateLimited` 不存在）

- [ ] **Step 3: 实现**

1. `src/teams/trace_sink.rs` — `TraceEventKind` 增：

```rust
/// An LLM request was rate-limited (429) and is backing off.
RateLimited,
/// A previous rate-limit backoff has ended (retry sent / request succeeded).
RateLimitCleared,
```

`TraceEvent` 增：

```rust
/// Remaining backoff seconds for `rate_limited` events.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub rate_limit_remaining_secs: Option<u64>,
```

新增构造函数（仿 `permission` 事件的构造模式，`:200` 附近）：

```rust
/// Build a rate-limit lifecycle event (limited or cleared). Rides the same
/// trace hub + SSE stream as progress events; clients dispatch on `kind`.
/// `node_id` carries the agent id so panels route the badge per subagent;
/// main-loop events (no agent id) use the session id as node_id.
pub fn rate_limit(
    session_id: &str,
    agent_id: Option<&str>,
    kind: TraceEventKind,
    remaining_secs: Option<u64>,
) -> Self { /* ts: now, status: "Running", 其余字段 None/默认 */ }
```

注意 `from_progress` 里要补 `rate_limit_remaining_secs: None`。

2. `src/api/mod.rs` — `ApiClient` 增：

```rust
/// Best-effort rate-limit notification over the trace hub. Silent when this
/// client carries no session attribution (e.g. planner/RLM paths without a
/// session) — degrades to the existing warn log only.
fn emit_rate_limit(&self, kind: crate::teams::trace_sink::TraceEventKind, remaining: Option<Duration>) {
    let Some(ctx) = &self.usage_context else { return };
    let Some(session_id) = ctx.session_id.as_deref() else { return };
    let ev = crate::teams::trace_sink::TraceEvent::rate_limit(
        session_id,
        ctx.agent.as_deref(),
        kind,
        remaining.map(|d| d.as_secs()),
    );
    crate::teams::trace_sink::trace_hub_publish(&ev);
}
```

`trace_hub_publish` 当前是 `trace_sink.rs` 内私有 fn——提升为 `pub(crate)`。

3. `send_with_retry_impl` 的 429 分支（`:473-490`）在 `sleep` 前发 `RateLimited`（携带 `wait`）、`sleep` 后（`continue` 前）发 `RateLimitCleared`；循环外请求成功路径（`return Ok(resp)` 前）如果之前发过 limited（用一个 `bool` 跟踪）也补发 cleared。退避总时长即 `wait`（一次 sleep），剩余秒数 = `wait.as_secs()`。前端倒计时由事件 ts + remaining_secs 推算，无需后端重复发。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test --lib api:: -- --nocapture`
Expected: PASS（含既有 `rate_limit_retry_wait` 系列）

Run: `cargo test --lib teams:: -- --nocapture`
Expected: PASS（from_progress 补字段后）

- [ ] **Step 5: fmt + clippy + 提交**

```bash
cargo fmt
cargo clippy --lib -- -D warnings
git add src/api/mod.rs src/teams/trace_sink.rs
git commit -m "feat(api): emit rate-limit lifecycle trace events on 429 backoff"
```

---

### Task 3: 前端 store —— liveReasoning 缓冲 + 限流状态

**Files:**
- Modify: `web/src/api/types.ts:256-285`（`TraceEvent` 接口增字段与 kind union）
- Modify: `web/src/state/subagentTraceStore.ts:14-31`（`SubagentNode` 增字段）、`:60-120`（`upsertFromEvent` 分发逻辑）
- Test: `web/src/state/subagentTraceStore.test.ts`（新建）

**Interfaces:**
- Consumes: Task 1/2 的 wire 形状（`kind: "reasoning_delta" | "rate_limited" | "rate_limit_cleared"`，`reasoning_delta?: string | null`，`rate_limit_remaining_secs?: number | null`）
- Produces（Task 4 面板消费）:
  - `SubagentNode.liveReasoning: string`——与 `liveText` 同语义（非终态追加、终态清空）
  - `SubagentNode.rateLimitedUntilMs: number | null`——`rate_limited` 事件时置 `Date.now() + remaining_secs * 1000`，`rate_limit_cleared` 或终态时置 `null`
  - `upsertFromEvent(ev)` 对三种新 kind 的处理

- [ ] **Step 1: 写失败测试**

新建 `web/src/state/subagentTraceStore.test.ts`（若已存在则追加；用 `useSubagentTraceStore.getState().upsertFromEvent(...)` 直接驱动 store，参照既有 store 测试风格）：

```ts
import { describe, expect, it, beforeEach } from "vitest";
import { useSubagentTraceStore } from "./subagentTraceStore";
import type { TraceEvent } from "../api/types";

const base: TraceEvent = {
  ts: 1, session_id: "sess-1", node_id: "n1", parent_id: "root",
  label: "child", status: "Running", round: 1, current_tool: null,
  current_params: null, elapsed_ms: 10, progress_delta: null,
  token_budget_k: null, cumulative_tokens: 0, error: null,
  kind: "progress",
};

beforeEach(() => useSubagentTraceStore.getState().clear());

describe("liveReasoning", () => {
  it("accumulates reasoning_delta events and keeps liveText untouched", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent({ ...base, text_delta: "body " });
    s.upsertFromEvent({ ...base, kind: "reasoning_delta", reasoning_delta: "think " });
    s.upsertFromEvent({ ...base, kind: "reasoning_delta", reasoning_delta: "more" });
    s.upsertFromEvent({ ...base, text_delta: "text" });
    const n = useSubagentTraceStore.getState().nodes.get("n1")!;
    expect(n.liveText).toBe("body text");
    expect(n.liveReasoning).toBe("think more");
  });

  it("clears liveReasoning and liveText on terminal event", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent({ ...base, kind: "reasoning_delta", reasoning_delta: "think" });
    s.upsertFromEvent({ ...base, status: "Completed", result: "done" });
    const n = useSubagentTraceStore.getState().nodes.get("n1")!;
    expect(n.liveReasoning).toBe("");
    expect(n.liveText).toBe("");
    expect(n.resultText).toBe("done");
  });
});

describe("rate limit badge state", () => {
  it("sets rateLimitedUntilMs on rate_limited and clears on rate_limit_cleared", () => {
    const s = useSubagentTraceStore.getState();
    const before = Date.now();
    s.upsertFromEvent({ ...base, kind: "rate_limited", rate_limit_remaining_secs: 5 });
    const n1 = useSubagentTraceStore.getState().nodes.get("n1")!;
    expect(n1.rateLimitedUntilMs).toBeGreaterThanOrEqual(before + 5000);
    s.upsertFromEvent({ ...base, kind: "rate_limit_cleared" });
    expect(useSubagentTraceStore.getState().nodes.get("n1")!.rateLimitedUntilMs).toBeNull();
  });

  it("clears rate limit state on terminal event", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent({ ...base, kind: "rate_limited", rate_limit_remaining_secs: 30 });
    s.upsertFromEvent({ ...base, status: "Failed" });
    expect(useSubagentTraceStore.getState().nodes.get("n1")!.rateLimitedUntilMs).toBeNull();
  });
});
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cd web && npm run test -- subagentTraceStore`
Expected: 编译/断言失败（`liveReasoning`、`rateLimitedUntilMs`、`reasoning_delta` kind 不存在）

- [ ] **Step 3: 实现**

1. `web/src/api/types.ts` — `TraceEvent` 的 kind union 增 `"reasoning_delta" | "rate_limited" | "rate_limit_cleared"`；接口增：

```ts
/** Non-terminal live reasoning delta (throttled streaming chunk). */
reasoning_delta?: string | null;
/** Remaining backoff seconds for rate_limited events. */
rate_limit_remaining_secs?: number | null;
```

2. `web/src/state/subagentTraceStore.ts` — `SubagentNode` 增：

```ts
/** Accumulated live reasoning deltas (non-terminal streaming). Cleared on
 *  terminal events, same lifecycle as liveText. */
liveReasoning: string;
/** Wall-clock ms when the current 429 backoff ends; null = not limited.
 *  In-memory only (never persisted); cleared on rate_limit_cleared or
 *  terminal events. */
rateLimitedUntilMs: number | null;
```

`upsertFromEvent` 在构造 node 前处理 kind 分发：

- `kind === "rate_limited"`：merge 进现有节点（`existing` 可能 undefined——限流事件先于 progress 到达时用事件字段建一个最小节点），仅更新 `rateLimitedUntilMs = Date.now() + (ev.rate_limit_remaining_secs ?? 0) * 1000`，其余字段沿用 existing；`liveText`/`liveReasoning` 不动。
- `kind === "rate_limit_cleared"`：`rateLimitedUntilMs: null`，其余沿用。
- `kind === "reasoning_delta"`：`liveReasoning = (existing?.liveReasoning ?? "") + (ev.reasoning_delta ?? "")`，`liveText` 沿用 existing。
- terminal（status 判定沿用既有 `isTerminalStatus`）：`liveText: ""`、`liveReasoning: ""`、`rateLimitedUntilMs: null`（终态优先级最高，覆盖以上）。

- [ ] **Step 4: 跑测试确认通过**

Run: `cd web && npm run test -- subagentTraceStore`
Expected: PASS（6 个断言组全绿；同时跑 `npm run test` 确认既有 store 消费方不破）

- [ ] **Step 5: 提交**

```bash
git add web/src/api/types.ts web/src/state/subagentTraceStore.ts web/src/state/subagentTraceStore.test.ts
git commit -m "feat(web): buffer liveReasoning and rate-limit state in subagent trace store"
```

---

### Task 4: 前端面板 —— markdown 气泡 + reasoning 折叠气泡 + 限流徽标 + 移除 textarea

**Files:**
- Modify: `web/src/features/panels/SubagentDetailPanel.tsx`（`LiveTextCard` `:453` 升级；meta 行 `:319` 附近增徽标；删除「给子代理发消息」卡 `:378-410` 与 `sendReply`/`replyText`/`sendingReply`/`replyNotice` 状态 `:216-234,73-75`）
- Test: `web/src/features/panels/SubagentDetailPanel.test.tsx`（追加）

**Interfaces:**
- Consumes: `SubagentNode.liveReasoning` / `rateLimitedUntilMs`（Task 3）；既有 `liveNode`、`isTerminal`、`targetCap`
- Produces:
  - `<LiveTextCard text streaming>` 改为 markdown 渲染（ReactMarkdown + remarkGfm，与 `SubagentMessages` 的 assistant 分支 `:646` 一致）
  - `<ReasoningCard text streaming>`：可折叠气泡（默认折叠，`<details>` 或 useState 切换），样式区别于正文（muted 背景 + italic 或左侧 border）
  - meta 行徽标：`rateLimitedUntilMs && rateLimitedUntilMs > now` 时显示「限流等待中 · 剩余 Ns」（`text-warning`，每秒倒计时节流重渲染）
  - `targetCap`/`terminal` 经共享 store 暴露给 App（新增 `web/src/state/subagentPanelStore.ts`：`activeSubagentTarget: { rootSessionId, targetCap, terminal } | null`，panel mount/更新时写入，unmount 清空——Task 5 App 消费）

- [ ] **Step 1: 写失败测试**

在 `SubagentDetailPanel.test.tsx` 追加（沿用既有 stubFetch/directoryTree 基建）：

```tsx
it("renders live text as markdown and reasoning collapsed", async () => {
  renderPanel("Running");
  const store = useSubagentTraceStore.getState();
  act(() => {
    store.upsertFromEvent(makeEvent({ text_delta: "**bold** body" }));
    store.upsertFromEvent(makeEvent({ kind: "reasoning_delta", reasoning_delta: "chain of thought" }));
  });
  expect(await screen.findByText("bold", { selector: "strong" })).toBeInTheDocument();
  // reasoning 折叠：内容在 DOM 但默认折叠（details 无 open 属性或折叠按钮存在）
  const reasoning = screen.getByText(/推理过程|reasoning/i);
  expect(reasoning.closest("details")).not.toHaveAttribute("open");
});

it("shows rate-limit badge with remaining seconds, hides otherwise", async () => {
  renderPanel("Running");
  act(() => {
    useSubagentTraceStore.getState().upsertFromEvent(
      makeEvent({ kind: "rate_limited", rate_limit_remaining_secs: 7 }),
    );
  });
  expect(await screen.findByText(/限流等待中/)).toBeInTheDocument();
  act(() => {
    useSubagentTraceStore.getState().upsertFromEvent(makeEvent({ kind: "rate_limit_cleared" }));
  });
  await waitFor(() => expect(screen.queryByText(/限流等待中/)).not.toBeInTheDocument());
});

it("has no inline reply textarea (Composer is the single input)", async () => {
  renderPanel("Running");
  await screen.findByText(/task: analyze/);
  expect(screen.queryByLabelText("给子代理发消息")).not.toBeInTheDocument();
});

it("publishes targetCap and terminal state to subagentPanelStore", async () => {
  renderPanel("Running");
  await waitFor(() =>
    expect(useSubagentPanelStore.getState().activeSubagentTarget).toMatchObject({
      rootSessionId: SESSION_ID,
      targetCap: "nav-1",
      terminal: false,
    }),
  );
});
```

`makeEvent` / `renderPanel` 辅助沿用既有测试的 stub 模式封装。倒计时测试用 `vi.useFakeTimers()` 或只断言初始剩余秒数出现。

- [ ] **Step 2: 跑测试确认失败**

Run: `cd web && npm run test -- SubagentDetailPanel`
Expected: FAIL（markdown strong 不存在/textarea 还在/store 不存在）

- [ ] **Step 3: 实现**

1. 新建 `web/src/state/subagentPanelStore.ts`：

```ts
import { create } from "zustand";

/** Bridge: SubagentDetailPanel publishes the routing info App's Composer
 *  needs (target capability + liveness) for the active subagent tab.
 *  Written on panel mount/state change, cleared on unmount. */
interface SubagentPanelState {
  activeSubagentTarget: {
    nodeId: string;
    rootSessionId: string;
    targetCap: string | null;
    terminal: boolean;
  } | null;
  setActiveSubagentTarget: (t: SubagentPanelState["activeSubagentTarget"]) => void;
}

export const useSubagentPanelStore = create<SubagentPanelState>((set) => ({
  activeSubagentTarget: null,
  setActiveSubagentTarget: (activeSubagentTarget) => set({ activeSubagentTarget }),
}));
```

2. `SubagentDetailPanel.tsx`：
   - `LiveTextCard` 的 `<pre>` 改为 `<div className="prose …">` + `<ReactMarkdown remarkPlugins={[remarkGfm]}>{shown}</ReactMarkdown>`（保持折叠 tail 逻辑不变）。
   - 新增 `ReasoningCard`：`<details>` 元素（默认无 `open`），`<summary>` 显示「推理过程」，内部 ReactMarkdown 渲染 `liveReasoning`；非终态且有 liveReasoning 时渲染在 LiveTextCard 之前。
   - meta 行（`:319` 附近 `{liveNode?.currentTool && …}` 后）增：

```tsx
{rateLimitRemainingSecs != null && (
  <span className="text-warning">⏳ 限流等待中 · 剩余 {rateLimitRemainingSecs}s</span>
)}
```

`rateLimitRemainingSecs` 由 `liveNode?.rateLimitedUntilMs` 派生：`Math.max(0, Math.ceil((until - now)/1000))`，`until <= now` 时视为 null；用 1s interval 的 `useEffect`+`useState` 驱动倒计时（组件卸载清理）。
   - 删除「给子代理发消息」整块 JSX、`sendReply`、`replyText`/`sendingReply`/`replyNotice` state 及不再使用的 import。
   - `useEffect` 同步 panel store：`setActiveSubagentTarget({ nodeId, rootSessionId, targetCap, terminal })`，依赖 `[nodeId, rootSessionId, targetCap, terminal]`；unmount cleanup `setActiveSubagentTarget(null)`。

- [ ] **Step 4: 跑测试确认通过**

Run: `cd web && npm run test -- SubagentDetailPanel`
Expected: PASS（新旧测试全绿）

- [ ] **Step 5: 提交**

```bash
git add web/src/features/panels/SubagentDetailPanel.tsx web/src/features/panels/SubagentDetailPanel.test.tsx web/src/state/subagentPanelStore.ts
git commit -m "feat(web): markdown live stream, reasoning card, rate-limit badge in subagent panel"
```

---

### Task 5: 前端 Composer 路由（App.tsx）

**Files:**
- Modify: `web/src/App.tsx:478-505`（Composer `onSend`/`onStop` 按 `subagentTabMeta` 分流；`:465` 的 TodoPill 排除条件与 Composer 渲染条件确认）
- Test: `web/src/App.test.tsx`（追加 subagent tab 路由用例）

**Interfaces:**
- Consumes: `subagentTabMeta`（既有，`:88`）；`useSubagentPanelStore.activeSubagentTarget`（Task 4）；`client.sendChildMessage(sessionId, capability, content)` / `client.cancelChild(sessionId, capability)`（`web/src/api/client.ts:700,684`）
- Produces: subagent tab 激活时 Composer `onSend` → `sendChildMessage(activeSubagentTarget.rootSessionId, targetCap, text)`；`onStop` → `cancelChild(...)`；`targetCap == null || terminal` 时发送禁用（按钮置灰逻辑在 App 的 onSend 内守卫：no-op + 轻提示，或传入 disabled prop——选 onSend 守卫，不动 Composer props）

- [ ] **Step 1: 写失败测试**

在 `App.test.tsx` 追加（沿用既有 App 测试的 daemon stub 模式）：

```tsx
it("routes Composer send to child inbox when a subagent tab is active", async () => {
  const postCalls: string[] = [];
  stubDaemon({ postCalls });
  render(<App />);
  openSubagentTabViaStore({ nodeId: "n1", rootSessionId: "sess-1", label: "child" });
  act(() => {
    useSubagentPanelStore.getState().setActiveSubagentTarget({
      nodeId: "n1", rootSessionId: "sess-1", targetCap: "cap-1", terminal: false,
    });
  });
  await userEvent.type(screen.getByRole("textbox"), "hello child{Enter}");
  await waitFor(() =>
    expect(postCalls.some((u) => u.includes("/agents/children/cap-1/message"))).toBe(true),
  );
});

it("routes Composer Stop to cancelChild when a subagent tab is active", async () => {
  /* 同上，点击 Stop 按钮，断言 /agents/children/cap-1/cancel 被调用 */
});

it("blocks send when the subagent is terminal", async () => {
  /* activeSubagentTarget.terminal = true；输入发送；断言无 /message 调用 */
});
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cd web && npm run test -- App.test`
Expected: FAIL（消息仍走主会话 `runSessionTurn`）

- [ ] **Step 3: 实现**

`App.tsx` Composer 区块改为：

```tsx
const subagentTarget = useSubagentPanelStore((s) => s.activeSubagentTarget);
// …
<Composer
  onSend={(text) => {
    if (subagentTabMeta) {
      const t = subagentTarget;
      if (!t || !t.targetCap || t.terminal) return; // 终态/未就绪：判活禁用
      void client.sendChildMessage(t.rootSessionId, t.targetCap, text);
      return;
    }
    // …既有主会话逻辑原样保留
  }}
  onStop={() => {
    if (subagentTabMeta) {
      const t = subagentTarget;
      if (t?.targetCap && !t.terminal) {
        void client.cancelChild(t.rootSessionId, t.targetCap);
      }
      return;
    }
    if (activeId) void stopSessionTurn(client, activeId);
  }}
  onSteer={/* 既有 */}
  onCommand={handleCommand}
/>
```

`subagentTarget` 必须校验 `nodeId === subagentTabMeta.nodeId`（防跨 tab 串扰：store 是单例，切 tab 时旧 panel unmount 清空、新 panel mount 写入，中间帧 nodeId 不匹配时守卫 return）。

确认 ModelModeChips（`:479`）本就无 tab 条件渲染——设计文档决策 3 的「chips 跟随主会话」是现状，测试里加一条断言即可。

- [ ] **Step 4: 跑测试确认通过**

Run: `cd web && npm run test -- App.test`
Expected: PASS

Run: `cd web && npm run test`
Expected: 全套绿

- [ ] **Step 5: 提交**

```bash
git add web/src/App.tsx web/src/App.test.tsx
git commit -m "feat(web): route Composer send/stop to active subagent tab"
```

---

### Task 6: 端到端验证与收尾

**Files:**
- Create: `openspec/changes/subagent-interaction-visibility/verification-report.md`

**Interfaces:**
- Consumes: Tasks 1-5 全部产物
- Produces: 验证报告（spec 场景逐条核对结果）

- [ ] **Step 1: 全量自动化测试**

```bash
cargo test --lib
cd web && npm run test
```

Expected: 全绿。失败则回到对应 Task 修复。

- [ ] **Step 2: 手工端到端清单**（设计文档「测试策略 · 端到端手工」逐条执行）

- [ ] 启动 daemon + web，dispatch 一个长任务 subagent，切到其 tab：
  - Composer 输入发送 → 面板消息列表（3s 轮询内）出现该用户消息，subagent 下一轮消费
  - 正文流式出现（无 3s 等待），markdown 渲染；reasoning（如模型支持）以折叠气泡流式出现
  - Composer Stop → subagent 取消（与面板「取消」等效）
  - 模型/权限 chips 显示主会话状态
- [ ] 低配额/人为 429（可用测试 provider 或 mock）：面板 meta 行出现「限流等待中 · 剩余 Ns」倒计时 → 恢复后消失
- [ ] 旧 daemon + 新前端（无新字段事件）：面板正常、无徽标（降级安全）；新 daemon + 旧前端：serde 兼容由 Task 1 replay 测试覆盖

- [ ] **Step 3: 写验证报告**

`verification-report.md` 按 spec 三个 Requirement（Composer 复用 / 流式展示 / 限流徽标）逐 Scenario 核对，记录测试结果命令与手工验证结果、已知限制（如 SSE Lagged 丢帧兜底语义保留）。

- [ ] **Step 4: 提交**

```bash
git add openspec/changes/subagent-interaction-visibility/verification-report.md
git commit -m "docs(openspec): verification report for subagent-interaction-visibility"
```

---

## Self-Review 记录

- **Spec 覆盖**：Requirement 1（Composer 复用）→ Task 4（textarea 移除）+ Task 5（路由 + chips 断言）；Requirement 2（流式展示）→ Task 1（后端事件）+ Task 3（store）+ Task 4（渲染）；Requirement 3（限流徽标）→ Task 2（后端事件）+ Task 3（store）+ Task 4（徽标）。三个「终态权威替换/降级安全」边界场景分别落在 Task 1 replay 测试、Task 3 终态清除测试、Task 2 无 context 跳过测试。
- **与设计文档的偏差**：决策 1 的 InflightRegistry 被现有 `UsageContext`（session_id + agent_id 已在 subagent ApiClient 上）取代，省掉注册表与 RAII guard——路由精度相同（agent 级），实现面更小；执行时如确认 `for_subagent` 的 agent 字段与 trace 树 node_id 不一致，需在 Task 2 修正映射。
- **类型一致性**：`liveReasoning`/`rateLimitedUntilMs`/`activeSubagentTarget`/`rate_limit_remaining_secs` 在 Task 3 定义、Task 4/5 消费，命名一致；`on_reasoning_delta`/`ReasoningDelta` kind 在 Task 1 定义、Task 3 消费，wire 形状一致（snake_case）。
