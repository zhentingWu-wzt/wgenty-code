---
change: subagent-interaction-visibility
design-doc: docs/superpowers/specs/2026-12-22-subagent-interaction-visibility-design.md
base-ref: 9a66f632bb590b5afb5649ac5de5ab71c750f6f6
archived-with: 2026-12-22-subagent-interaction-visibility
---

# subagent 面板交互与可观察性 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 web 端 subagent tab 支持直接对话（复用 Composer）、正文+reasoning 流式渲染、429 限流徽标，三个能力均通过 trace SSE 事件流驱动。

**Architecture:** 三条增量链路：(1) 前端 App 层按 activeTab 类型把 Composer 的 onSend/onStop 路由到 child inbox API（sendChildMessage/cancelChild），面板内简易 textarea 移除；(2) 后端 `RoundObserver` 增 `on_reasoning_delta` → `SubagentProgress.reasoning_delta` → `TraceEvent.reasoning_delta` → 前端 store `liveReasoning` 缓冲（与 liveText 同语义）→ 面板 markdown/折叠气泡渲染；(3) `ApiClient` 429 退避点查进程级 InflightRegistry（`agent_id+session_id` 键、RAII guard 注销）→ 经 trace_hub 广播 `rate_limited`/`rate_limit_cleared` 对称事件对 → 前端易失徽标 + 倒计时。

**Tech Stack:** Rust（tokio/serde/reqwest/tracing）、React + TypeScript（zustand/vitest/ReactMarkdown）。

**设计文档：** `docs/superpowers/specs/2026-12-22-subagent-interaction-visibility-design.md`（三大决策的权威依据，歧义处以设计文档为准）。

**OpenSpec 任务边界：** `openspec/changes/subagent-interaction-visibility/tasks.md`（5 大节 18 个任务；本计划任务头标注对应编号）。

## Global Constraints

- `TraceEvent` / `SubagentProgress` 新增字段一律 `#[serde(default, skip_serializing_if = "Option::is_none")]`，旧 replay JSONL（无该字段）必须可反序列化（serde 向后兼容）。
- 新 `TraceEventKind` 变体 snake_case 序列化（`rate_limited` / `rate_limit_cleared`）；旧前端 dispatch 白名单外 kind 必须被忽略（`usePermissionTrace.ts` 现状即满足，须保持）。
- 限流路由优先级：`agent_id + session_id` 精确路由（决策 1）；否决 session 级降级匹配。注销必须 RAII（drop 即注销，防 panic/早退泄漏）。
- `NullEventSink`（`src/teams/subagent_loop.rs`）**不得转发 `StreamDone`**（会误触发宿主 TurnDone）；仅新增 `ReasoningDelta` 转发。
- reasoning 缓冲语义与 liveText 完全一致：非终态追加、终态清除 + `result` 权威替换；SSE Lagged 丢帧为可容忍的 best-effort。
- 降级安全：旧 daemon + 新前端 → 无 reasoning/徽标渲染；旧前端 + 新 daemon → 忽略新字段/新 kind。
- 429 退避常数不动：`RATE_LIMIT_BACKOFF_BASE_SECS = 2`、`RATE_LIMIT_BACKOFF_MAX_SECS = 30`（src/api/mod.rs:56-60）。
- 徽标数据**不进持久 store**（组件内易失 state + 60s stale 清扫）。
- Composer 上方模型/权限 chips 不改动（本就绑定主会话 store，只读跟随）。
- 前端测试命令：`cd web && npx vitest run <file>`；后端：`cargo test <module>`。

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 1: `RoundObserver::on_reasoning_delta` 链路（后端 reasoning 流） — tasks.md 2.1

**Files:**
- Modify: `src/agent/runtime/ports.rs:122-132`（trait 加默认方法）
- Modify: `src/teams/subagent_loop.rs:571-599`（NullEventSink emit 白名单）、`src/teams/subagent_loop.rs:639-653`（TestObserver shim）、`src/teams/subagent_loop.rs:1299-1310`（SubagentObserver::on_text_delta 旁加新方法）
- Test: `src/teams/subagent_loop.rs`（文件内 `#[cfg(test)] mod tests`）

**Interfaces:**
- Consumes: `RuntimeEvent::ReasoningDelta(String)`（`src/agent/events.rs:11`，已由 `src/agent/runtime/stream.rs:179-182` 从 `reasoning_content` 提取发射）
- Produces: `RoundObserver::on_reasoning_delta(&self, _text: &str) {}`（默认 no-op）；`NullEventSink` 转发之；`SubagentObserver::on_reasoning_delta` 暂为 no-op（Task 3 才接 SubagentProgress）

**关键现状说明：** `NullEventSink` 的 throttle（`DeltaThrottle`）只缓冲正文 delta；reasoning 不走 throttle（reasoning chunk 粒度已够粗，直接 forward），避免与正文缓冲交错冲刷。emit 白名单分支与 `ContentDelta` 平级新增。

- [x] **Step 1: 写失败测试**（追加到 `src/teams/subagent_loop.rs` tests mod，`forwarded_text_deltas` 测试旁）

```rust
#[test]
fn forwarded_reasoning_deltas() {
    let collector: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = NullEventSink::for_test(Arc::clone(&collector));
    sink.emit(RuntimeEvent::ReasoningDelta("think-1".into()));
    sink.emit(RuntimeEvent::ReasoningDelta("think-2".into()));
    assert_eq!(
        collector.lock().unwrap().as_slice(),
        ["think-1".to_string(), "think-2".to_string()]
    );
}
```

同时把 `TestObserver`（subagent_loop.rs:648）扩展为记录两种 delta：

```rust
struct TestObserver(Arc<Mutex<Vec<String>>>);
impl RoundObserver for TestObserver {
    fn on_text_delta(&self, text: &str) { self.0.lock().unwrap().push(text.to_string()); }
    fn on_reasoning_delta(&self, text: &str) { self.0.lock().unwrap().push(text.to_string()); }
}
```

（`for_test` 现有 reasoning 测试若复用同一 collector，断言需含两类 delta；保持原有 `forwarded_text_deltas` 测试断言不变——它只发 ContentDelta。）

- [x] **Step 2: 跑测试确认失败**

Run: `cargo test teams::subagent_loop::tests::forwarded_reasoning_deltas`
Expected: FAIL — ReasoningDelta 被 `_ => {}` 丢弃，collector 为空。

- [x] **Step 3: 最小实现**

`src/agent/runtime/ports.rs` trait 内（`on_text_delta` 之后）：

```rust
/// Live reasoning (thinking) delta, forwarded only by streaming subagent
/// observers. Default no-op: existing implementers are unaffected.
fn on_reasoning_delta(&self, _text: &str) {}
```

`src/teams/subagent_loop.rs` `NullEventSink::emit` 的 match 中，`ContentDelta` 分支后加：

```rust
RuntimeEvent::ReasoningDelta(delta) => {
    if let Some(obs) = self.observer.as_ref().and_then(|w| w.upgrade()) {
        obs.on_reasoning_delta(&delta);
    }
}
```

更新 emit 上方注释白名单说明（reasoning 现在转发；`StreamDone` 仍不转发）。

- [x] **Step 4: 跑测试确认通过 + 回归**

Run: `cargo test teams::subagent_loop`
Expected: PASS（含原有 `forwarded_text_deltas` 等）

- [x] **Step 5: Commit**

```bash
git add src/agent/runtime/ports.rs src/teams/subagent_loop.rs
git commit -m "feat(teams): forward reasoning deltas through RoundObserver"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 2: `SubagentProgress.reasoning_delta` → `TraceEvent.reasoning_delta`（tasks.md 2.2 + 2.4）

**Files:**
- Modify: `src/progress.rs:110-130`（SubagentProgress 加字段）
- Modify: `src/teams/trace_sink.rs:80-125`（TraceEvent 加字段）、`src/teams/trace_sink.rs:147-200`（from_progress 映射）、`src/teams/trace_sink.rs:242-271`（question() 构造器补 `reasoning_delta: None`）
- Modify: `src/teams/subagent_loop.rs`（SubagentObserver::on_reasoning_delta 从 no-op 变为 emit；SubagentObserver::emit 签名加 `reasoning_delta: Option<String>` 参数——参考现有第 5 参 `text_delta` 的传递方式；emit 内构造 SubagentProgress 时填充）
- Test: `src/teams/trace_sink.rs` tests mod

**Interfaces:**
- Consumes: Task 1 的 `SubagentObserver::on_reasoning_delta`
- Produces:
  - `SubagentProgress { ..., reasoning_delta: Option<String> }`（serde default）
  - `TraceEvent { ..., reasoning_delta: Option<String> }`（serde default + skip_serializing_if）
  - `SubagentObserver::emit(&self, status, round, current_tool_override, error_override, text_delta: Option<String>, reasoning_delta: Option<String>)` — 所有现有调用点（on_round_start/on_tool_start/on_completed/on_failed/on_text_delta）末位补 `None`

**关键现状说明：** `from_progress` 对 `text_delta` 的终态门控（trace_sink.rs:187-191：终态为 None）同样适用于 `reasoning_delta`。`question()` 构造器是结构体字面量全字段构造，新增字段必须显式补 `reasoning_delta: None`，否则编译错——同一 PR 内会有两处编译错误指引所有构造点。TUI 侧 `trace_event_to_app_events`（src/tui/app/server_side.rs:399）只匹配 `kind`，不读取 reasoning_delta，serde 忽略未知字段，天然兼容（满足 tasks.md 2.4，无需改动，但须跑 TUI 测试验证）。

- [x] **Step 1: 写失败测试**（追加到 `src/teams/trace_sink.rs` tests mod，`from_progress_carries_text_delta_on_non_terminal` 旁）

```rust
#[tokio::test]
async fn from_progress_carries_reasoning_delta_on_non_terminal() {
    let mut p = make_progress();
    p.reasoning_delta = Some("thinking step".into());
    let ev = TraceEvent::from_progress(&p, "sess-1");
    assert_eq!(ev.reasoning_delta.as_deref(), Some("thinking step"));
}

#[tokio::test]
async fn from_progress_drops_reasoning_delta_on_terminal() {
    let mut p = make_progress();
    p.status = SubagentStatus::Completed;
    p.reasoning_delta = Some("late chunk".into());
    let ev = TraceEvent::from_progress(&p, "sess-1");
    assert_eq!(ev.reasoning_delta, None);
}

#[test]
fn replay_json_without_reasoning_delta_deserializes() {
    // 旧版 JSONL 行（无 reasoning_delta 字段）必须可反序列化。
    let mut p = make_progress();
    p.reasoning_delta = Some("x".into());
    let ev = TraceEvent::from_progress(&p, "sess-1");
    let mut v = serde_json::to_value(&ev).unwrap();
    v.as_object_mut().unwrap().remove("reasoning_delta");
    let back: TraceEvent = serde_json::from_value(v).unwrap();
    assert_eq!(back.reasoning_delta, None);
    // 且序列化时 None 不输出该字段。
    let json = serde_json::to_string(&back).unwrap();
    assert!(!json.contains("reasoning_delta"));
}
```

- [x] **Step 2: 跑测试确认失败**

Run: `cargo test teams::trace_sink`
Expected: FAIL（编译错误：`SubagentProgress`/`TraceEvent` 无 `reasoning_delta` 字段）

- [x] **Step 3: 最小实现**

`src/progress.rs` SubagentProgress（`text_delta` 字段后）：

```rust
/// Live reasoning (thinking) delta chunk. `Some` only on non-terminal
/// streaming progress events; terminal events omit it (same gate as
/// `text_delta`).
#[serde(default)]
pub reasoning_delta: Option<String>,
```

`src/teams/trace_sink.rs` TraceEvent（`text_delta` 字段后）：

```rust
/// Non-terminal live reasoning delta. `None` on terminal events.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub reasoning_delta: Option<String>,
```

`from_progress` 映射（`text_delta` 映射后）：

```rust
reasoning_delta: if p.status.is_terminal() {
    None
} else {
    p.reasoning_delta.clone()
},
```

`question()` 构造器补 `reasoning_delta: None,`。

`src/teams/subagent_loop.rs`：
- `SubagentObserver::emit` 签名末位加 `reasoning_delta: Option<String>`，构造 SubagentProgress 时传入；grep 该文件全部 `self.emit(` 调用点（on_round_start / on_tool_start / on_completed / on_failed / on_text_delta，约 5-7 处），末位实参补 `None`。
- `on_reasoning_delta` 实现（镜像 `on_text_delta`，subagent_loop.rs:1299）：

```rust
fn on_reasoning_delta(&self, text: &str) {
    self.emit(
        SubagentStatus::Running,
        Some(self.current_round.load(Ordering::Relaxed)),
        None,
        None,
        None,
        Some(text.to_string()),
    );
}
```

- 处理全代码库其他构造 `SubagentProgress { ... }` 字面量的编译错误（`cargo check` 指引，补 `reasoning_delta: None`；已知 subagent_loop.rs:1139 一处，其余以编译器为准）。

- [x] **Step 4: 跑测试确认通过 + TUI 回归（tasks.md 2.4）**

Run: `cargo test teams::trace_sink teams::subagent_loop`
Run: `cargo test tui::app::server_side`
Expected: 全部 PASS（TUI trace 消费不受新字段影响）

- [x] **Step 5: Commit**

```bash
git add src/progress.rs src/teams/trace_sink.rs src/teams/subagent_loop.rs
git commit -m "feat(teams): carry reasoning_delta through SubagentProgress and TraceEvent"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 3: 前端 liveReasoning 缓冲 + SSE 路由（tasks.md 3.1 + 2.2 前端侧）

**Files:**
- Modify: `web/src/api/types.ts:256-285`（TraceEvent 接口）
- Modify: `web/src/state/subagentTraceStore.ts:13-31`（SubagentNode 加 liveReasoning）、`web/src/state/subagentTraceStore.ts:62-110`（upsertFromEvent）
- Modify: `web/src/hooks/usePermissionTrace.ts:58-64`（progress 路由条件）
- Test: `web/src/state/subagentTraceStore.test.ts`

**Interfaces:**
- Consumes: Task 2 的 `TraceEvent.reasoning_delta`（SSE JSON 字段名 `reasoning_delta`，snake_case）
- Produces: `SubagentNode.liveReasoning: string`（Task 8 渲染消费；语义同 liveText：非终态 `+= ev.reasoning_delta`，终态 `""`）

**关键现状说明：** 现路由 `if (ev.kind === "progress" || !ev.kind) upsertFromEvent(ev)` 会把 permission/question 事件也塞进 trace store（node_id 形如 `question:<id>` 的幽灵节点）。本任务顺带修正为白名单：仅 `progress`/缺省 kind 进 store。测试 fixture `ev()`（subagentTraceStore.test.ts:15-32）需加 `reasoning_delta: partial.reasoning_delta` 透传。

- [x] **Step 1: 写失败测试**（追加到 `web/src/state/subagentTraceStore.test.ts` 的 `describe("subagentTraceStore liveText")` 之后）

```ts
describe("subagentTraceStore liveReasoning", () => {
  beforeEach(() => useSubagentTraceStore.getState().clear());

  it("非终态 reasoning_delta 累积到 liveReasoning", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", reasoning_delta: "想一" }));
    s.upsertFromEvent(ev({ node_id: "n1", reasoning_delta: "想二" }));
    expect(useSubagentTraceStore.getState().nodes.get("n1")?.liveReasoning).toBe("想一想二");
  });

  it("终态事件清空 liveReasoning，且不与 result 拼接", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", reasoning_delta: "想" }));
    s.upsertFromEvent(ev({ node_id: "n1", status: "completed", result: "最终正文" }));
    const node = useSubagentTraceStore.getState().nodes.get("n1");
    expect(node?.liveReasoning).toBe("");
    expect(node?.resultText).toBe("最终正文");
  });

  it("缺 reasoning_delta 字段的事件不炸（旧 daemon 降级）", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", text_delta: "正文" }));
    expect(useSubagentTraceStore.getState().nodes.get("n1")?.liveReasoning).toBe("");
  });
});
```

- [x] **Step 2: 跑测试确认失败**

Run: `cd web && npx vitest run src/state/subagentTraceStore.test.ts`
Expected: FAIL（`liveReasoning` undefined / fixture 类型报错）

- [x] **Step 3: 最小实现**

`web/src/api/types.ts` TraceEvent 接口（`text_delta` 后）：

```ts
  /** Non-terminal live reasoning (thinking) delta. */
  reasoning_delta?: string | null;
```

（kind 联合类型此任务不动，Task 11 统一加限流两个 kind。）

`web/src/state/subagentTraceStore.ts` SubagentNode 接口（`liveText` 后）：

```ts
  /** Accumulated live reasoning deltas (non-terminal). Cleared on terminal,
   *  same contract as `liveText`. */
  liveReasoning: string;
```

upsertFromEvent 的 node 字面量（`liveText` 赋值后）：

```ts
        liveReasoning:
          !terminal && ev.reasoning_delta
            ? (existing?.liveReasoning ?? "") + ev.reasoning_delta
            : terminal
              ? ""
              : (existing?.liveReasoning ?? ""),
```

`web/src/hooks/usePermissionTrace.ts` 路由改白名单：

```ts
    if (!ev.kind || ev.kind === "progress") {
      useSubagentTraceStore.getState().upsertFromEvent(ev);
    }
```

（与原条件 `ev.kind === "progress" || !ev.kind` 逻辑等价但明确白名单语义；permission/question 事件本就不该进树，原代码让它们穿透属于副作用，此处顺手收口——幽灵节点 `question:<id>` 不再出现。）

测试 fixture `ev()` 透传加一行：`reasoning_delta: partial.reasoning_delta,`

- [x] **Step 4: 跑测试确认通过 + 回归**

Run: `cd web && npx vitest run src/state/subagentTraceStore.test.ts src/hooks`
Expected: PASS

- [x] **Step 5: Commit**

```bash
git add web/src/api/types.ts web/src/state/subagentTraceStore.ts web/src/state/subagentTraceStore.test.ts web/src/hooks/usePermissionTrace.ts
git commit -m "feat(web): accumulate liveReasoning buffer in subagent trace store"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 4: InflightRegistry 进程级注册表（tasks.md 4.1 前置，决策 1）

**Files:**
- Create: `src/api/inflight.rs`
- Modify: `src/api/mod.rs`（`mod inflight; pub use inflight::{...}` 或 `pub(crate) use`，在文件顶部 mod 声明区）
- Test: `src/api/inflight.rs`（文件内 `#[cfg(test)] mod tests`）

**Interfaces:**
- Consumes: 无（纯新模块）
- Produces（Task 5、Task 7 消费）:
  - `pub struct InflightRegistry`（`#[derive(Default)]`）
  - `pub fn InflightRegistry::global() -> &'static InflightRegistry`（`OnceLock` 单例）
  - `pub struct InflightKey { pub agent_id: Option<String>, pub session_id: String }`
  - `pub fn InflightRegistry::register(&self, key: InflightKey) -> InflightGuard`
  - `pub struct InflightGuard`（`Drop` 时自动注销；key 存于 guard 内）
  - `pub fn InflightRegistry::find_for_waiter(&self, session_id: &str) -> Option<InflightKey>`——同一 session 下多个 inflight 时优先返回带 `agent_id` 的（subagent 优先于主 loop，主 loop 无面板消费方）
  - `pub fn InflightRegistry::inflight_count(&self)`（测试断言用）

**关键现状说明：** 决策 1 要求 RAII 注销防泄漏。内部结构 `Mutex<HashSet<InflightKey>>`（InflightKey derive Hash+Eq+Clone）。同一 key 重复 register（同 client 重试重入不会发生——permit 持有期间单请求串行）不去重计费，guard drop 移除自己注册的那份即可；用 `Vec<InflightKey>` + drop remove 首次匹配项，比 HashSet 更能容忍重复 key。简单起见用 `Mutex<Vec<InflightKey>>`。

- [x] **Step 1: 写失败测试**（`src/api/inflight.rs`）

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn key(agent: Option<&str>, session: &str) -> InflightKey {
        InflightKey { agent_id: agent.map(str::to_string), session_id: session.to_string() }
    }

    #[test]
    fn register_then_guard_drop_removes_entry() {
        let reg = InflightRegistry::default();
        {
            let _g = reg.register(key(Some("agent-1"), "sess-1"));
            assert_eq!(reg.inflight_count(), 1);
        } // drop 即注销（RAII）
        assert_eq!(reg.inflight_count(), 0);
    }

    #[test]
    fn find_for_waiter_prefers_agent_entry_over_main_loop() {
        let reg = InflightRegistry::default();
        let _main = reg.register(key(None, "sess-1"));
        let _sub = reg.register(key(Some("agent-9"), "sess-1"));
        let found = reg.find_for_waiter("sess-1").expect("must find");
        assert_eq!(found.agent_id.as_deref(), Some("agent-9"));
    }

    #[test]
    fn find_for_waiter_returns_none_for_unknown_session() {
        let reg = InflightRegistry::default();
        let _g = reg.register(key(Some("agent-1"), "sess-1"));
        assert!(reg.find_for_waiter("sess-2").is_none());
    }

    #[test]
    fn duplicate_keys_unregister_independently() {
        let reg = InflightRegistry::default();
        let g1 = reg.register(key(Some("a"), "s"));
        let _g2 = reg.register(key(Some("a"), "s"));
        drop(g1);
        assert_eq!(reg.inflight_count(), 1);
    }
}
```

- [x] **Step 2: 跑测试确认失败**

Run: `cargo test api::inflight`
Expected: FAIL（模块不存在，编译错误）

- [x] **Step 3: 最小实现**（`src/api/inflight.rs` 全文）

```rust
//! Process-wide registry of in-flight LLM requests, keyed by requester.
//!
//! `ApiClient::send_with_retry_impl` registers before send and unregisters on
//! completion/failure via the RAII guard (drop = unregister, so panics and
//! early returns cannot leak entries). The 429 backoff point looks the
//! requester up to route `rate_limited` / `rate_limit_cleared` trace events
//! to the right subagent panel (design decision 1: precise routing, no
//! session-wide fallback matching).

use std::sync::{Mutex, OnceLock};

/// Identity of one in-flight LLM request's requester.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InflightKey {
    /// Subagent id when the requester is a subagent; `None` for the main loop.
    pub agent_id: Option<String>,
    pub session_id: String,
}

#[derive(Default)]
pub struct InflightRegistry {
    entries: Mutex<Vec<InflightKey>>,
}

impl InflightRegistry {
    /// Process-global registry shared by every ApiClient instance.
    pub fn global() -> &'static InflightRegistry {
        static REG: OnceLock<InflightRegistry> = OnceLock::new();
        REG.get_or_init(InflightRegistry::default)
    }

    /// Register an in-flight request; the returned guard unregisters on drop.
    pub fn register(&self, key: InflightKey) -> InflightGuard {
        self.entries
            .lock()
            .expect("lock poisoned: inflight registry")
            .push(key.clone());
        InflightGuard { registry: self, key }
    }

    /// Look up the requester to attribute a 429 wait to. Prefers a subagent
    /// entry (agent_id present) over the main loop's bare-session entry when
    /// both are in flight under the same session.
    pub fn find_for_waiter(&self, session_id: &str) -> Option<InflightKey> {
        let entries = self.entries.lock().expect("lock poisoned: inflight registry");
        entries
            .iter()
            .find(|k| k.session_id == session_id && k.agent_id.is_some())
            .or_else(|| entries.iter().find(|k| k.session_id == session_id))
            .cloned()
    }

    pub fn inflight_count(&self) -> usize {
        self.entries.lock().expect("lock poisoned: inflight registry").len()
    }
}

/// RAII unregister: dropping the guard removes exactly the entry it added.
pub struct InflightGuard<'a> {
    registry: &'a InflightRegistry,
    key: InflightKey,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        let mut entries = self
            .registry
            .entries
            .lock()
            .expect("lock poisoned: inflight registry");
        if let Some(pos) = entries.iter().position(|k| *k == self.key) {
            entries.remove(pos);
        }
    }
}
```

注意：`InflightGuard<'a>` 生命周期绑定 `&'a InflightRegistry`。`send_with_retry_impl` 是 `&self` 方法，guard 持有 `InflightRegistry::global()`（`'static`）即可，无生命周期问题。若 ApiClient 持有 `Arc<InflightRegistry>` 字段，guard 改为持有 `Arc<InflightRegistry>` 克隆（避免生命周期），二选一在实现时以编译为准——**推荐 Arc 版本**（guard: `pub struct InflightGuard { registry: Arc<InflightRegistry>, key: InflightKey }`，`register(&self: &Arc<Self>, ...)`；global() 返回 `&'static Arc<InflightRegistry>` 不可行则 global 用 `OnceLock<InflightRegistry>` + `&'static` 引用版 guard）。测试用 `InflightRegistry::default()` 则必须 Arc 包裹：`Arc::new(InflightRegistry::default())`，register 签名 `self: &Arc<Self>`。采用此形态并把上面测试中 `InflightRegistry::default()` 改为 `Arc::new(InflightRegistry::default())`。

`src/api/mod.rs` 顶部加：

```rust
mod inflight;
pub(crate) use inflight::{InflightGuard, InflightKey, InflightRegistry};
```

- [x] **Step 4: 跑测试确认通过**

Run: `cargo test api::inflight`
Expected: PASS（4 tests）

- [x] **Step 5: Commit**

```bash
git add src/api/inflight.rs src/api/mod.rs
git commit -m "feat(api): add process-wide InflightRegistry with RAII unregister"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 5: ApiClient 注册/注销接线（tasks.md 4.1 前半）

**Files:**
- Modify: `src/api/mod.rs:201-221`（ApiClient 加 requester 字段）、`src/api/mod.rs:265-285`（with_clients 初始化）、`src/api/mod.rs:290-304`（新增 with_requester 方法，紧邻 with_usage_context）、`src/api/mod.rs:454-470`（send_with_retry_impl 注册）
- Modify: `src/teams/subagent.rs:296`（`.with_requester(...)`）、`src/teams/subagent_loop.rs:921`（同上）
- Test: `src/api/inflight.rs` tests（集成向测试放 mod.rs tests 亦可）

**Interfaces:**
- Consumes: Task 4 的 `InflightRegistry/InflightKey/InflightGuard`；现有 `crate::usage::UsageContext`（`src/usage/attribution.rs:68`：`session_id: Option<String>`、`agent: Option<String>`）
- Produces:
  - `ApiClient::with_requester(self, agent_id: Option<String>, session_id: String) -> Self`
  - `ApiClient` 内部字段 `requester: Option<InflightKey>`（default None = 未注册，行为与现状一致）
  - Task 6 依赖：send_with_retry_impl 作用域内可取 `self.requester.clone()`

**关键现状说明：** requester 解析优先级——显式 `with_requester` > `usage_context`（agent/session 组合）> None（不注册）。这样 subagent.rs/subagent_loop.rs 即使不改调用点也能经 usage_context 自动注册（`UsageContext::main(session_id).for_subagent(...)` 两处均已带 session_id）。但显式接线两处调用点仍要做（任务边界要求，且语义明确）。**降级规则**（tasks.md 4.1「侵入大则降级 session_id」）：仅当 session_id 可得时才注册；agent_id 缺失时注册 `agent_id: None` 项（find_for_waiter 仍可按 session 匹配，徽标退化为 session 级——这是设计否决项的兜底，仅在 requester 信息不全时发生）。

- [x] **Step 1: 写失败测试**（追加 `src/api/inflight.rs` tests；ApiClient 构造需要 Settings——若过重，改为在 mod.rs tests 内用现有 `Settings::default()` 风格的 helper。先 grep `src/api/mod.rs` tests 区现有构造方式复用。）

```rust
#[test]
fn api_client_registers_and_unregisters_via_send_scope() {
    // 构造带 requester 的 ApiClient，手动调用其内部注册帮助函数
    // `register_inflight(&self) -> Option<InflightGuard>`（本任务新增的
    // pub(crate) 小函数，供 send_with_retry_impl 与测试共用）。
    let client = ApiClient::new(Settings::default())
        .with_requester(Some("agent-7".into()), "sess-x".into());
    {
        let guard = client.register_inflight().expect("requester set");
        let found = InflightRegistry::global().find_for_waiter("sess-x").unwrap();
        assert_eq!(found.agent_id.as_deref(), Some("agent-7"));
        drop(guard);
    }
    assert!(InflightRegistry::global().find_for_waiter("sess-x").is_none());
}

#[test]
fn requester_falls_back_to_usage_context() {
    let ctx = crate::usage::UsageContext::main("sess-y").for_subagent(Some("agent-8"), None);
    let client = ApiClient::new(Settings::default()).with_usage_context(ctx);
    let guard = client.register_inflight().expect("usage_context provides identity");
    drop(guard);
}

#[test]
fn no_requester_no_registration() {
    let client = ApiClient::new(Settings::default());
    assert!(client.register_inflight().is_none());
}
```

- [x] **Step 2: 跑测试确认失败**

Run: `cargo test api::inflight`
Expected: FAIL（`with_requester`/`register_inflight` 不存在）

- [x] **Step 3: 最小实现**

`src/api/mod.rs` ApiClient 字段（`usage_ledger` 后）：

```rust
    /// Requester identity for InflightRegistry routing of 429 events.
    /// `None` = don't register (callers without session context).
    requester: Option<InflightKey>,
```

`with_clients` 初始化补 `requester: None,`。

新方法（`with_usage_context` 旁）：

```rust
    /// Bind a requester identity for the InflightRegistry (429 event routing).
    /// Prefer over the `usage_context` fallback when the caller knows both ids.
    pub fn with_requester(mut self, agent_id: Option<String>, session_id: String) -> Self {
        self.requester = Some(InflightKey { agent_id, session_id });
        self
    }

    /// Resolve the requester key: explicit `with_requester` wins, then
    /// `usage_context` (agent + session), else `None` (no registration).
    pub(crate) fn requester_key(&self) -> Option<InflightKey> {
        if let Some(k) = &self.requester {
            return Some(k.clone());
        }
        let ctx = self.usage_context.as_ref()?;
        let session_id = ctx.session_id.clone()?;
        Some(InflightKey { agent_id: ctx.agent.clone(), session_id })
    }

    /// Register this client in the global InflightRegistry for the duration
    /// of the returned guard. `None` when no requester identity is known.
    pub(crate) fn register_inflight(&self) -> Option<InflightGuard> {
        self.requester_key()
            .map(|key| InflightRegistry::global().register(key))
    }
```

`send_with_retry_impl`（src/api/mod.rs:454）在 `let _permit = ...` 之后一行加：

```rust
        let _inflight = self.register_inflight();
```

调用点接线：

`src/teams/subagent.rs:296`：

```rust
        let api_client = crate::api::ApiClient::new(state.settings.clone())
            .with_usage_context(usage_context)
            .with_requester(Some(agent.name.to_string()), session_id.to_string());
```

`src/teams/subagent_loop.rs:921`（fallback 路径）：

```rust
        let api_client = ApiClient::new(fallback_settings.clone())
            .with_usage_context(usage_ctx)
            .with_requester(
                Some(failed.child_id.as_str().to_string()),
                self.context.session_id.as_str().to_string(),
            );
```

（`agent.name` 的确切类型/`failed.child_id` 的 Display 形态以编译器为准调整。）

- [x] **Step 4: 跑测试确认通过 + 回归**

Run: `cargo test api::`
Expected: PASS（inflight 新测试 + 现有 429 retry 测试不受影响）

- [x] **Step 5: Commit**

```bash
git add src/api/mod.rs src/api/inflight.rs src/teams/subagent.rs src/teams/subagent_loop.rs
git commit -m "feat(api): register LLM requesters in InflightRegistry during send"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 6: 429 退避点发 `rate_limited` / `rate_limit_cleared` 事件（tasks.md 4.1 后半 + 4.2 + 4.4 后端）

**Files:**
- Modify: `src/teams/trace_sink.rs:131-145`（TraceEventKind 加两变体）、`src/teams/trace_sink.rs:80-125`（TraceEvent 加 rate_limit 字段）、`src/teams/trace_sink.rs:272` 附近（新增 `TraceEvent::rate_limit` 构造器，紧邻 `question()`）、`from_progress`/`question()` 补 `rate_limit: None`
- Modify: `src/api/mod.rs:474-490`（429 退避分支挂事件）
- Test: `src/teams/trace_sink.rs` tests（序列化/反序列化）、`src/api/mod.rs` tests（事件触发）

**Interfaces:**
- Consumes: Task 5 的 `self.requester_key()`、Task 4 的 registry
- Produces:
  - `TraceEventKind::RateLimited` / `TraceEventKind::RateLimitCleared`（serde: `"rate_limited"` / `"rate_limit_cleared"`）
  - `TraceEvent { ..., rate_limit: Option<RateLimitInfo> }`
  - `pub struct RateLimitInfo { pub agent_id: Option<String>, pub session_id: String, pub retry_after_secs: u64 }`
  - `TraceEvent::rate_limit(key: &InflightKey, retry_after: Duration, cleared: bool) -> Self`
  - 前端消费契约（Task 10/11）：kind=rate_limited → 亮徽标 + `rate_limit.retry_after_secs` 倒计时；kind=rate_limit_cleared → 灭徽标。node_id 固定为 `agent_id`（subagent）或 `session_id`（主 loop 降级），面板按 node_id 匹配。

**关键现状说明：** 事件发送位置在 `send_with_retry_impl` 的 429 分支（mod.rs:474-490）：sleep 前查 `self.requester_key()`（Task 5 已解析，无需再查 registry——注册表的价值在于显式 register 路径与调试可见性；429 分支直接用 self.requester_key() 最简单且语义等价，因为发事件的正是被限流的 client 自己）。若 `requester_key()` 为 None（无身份调用方，如 mcp sampling）则静默跳过事件。`rate_limit_cleared` 在退避后重试成功（下一次 loop 迭代 `return Ok(resp)`）或最后一次尝试放弃时发送；简化契约：**每次进入 429 分支且前一次已发过 rate_limited 则先发 cleared 再发新的 limited**（连续 429 = 亮-灭-亮，倒计时重置）。首次非 429 返回时若发过 limited 则发 cleared。用局部 `let mut rate_limited_sent = false;` 跟踪。

- [x] **Step 1: 写失败测试**

`src/teams/trace_sink.rs` tests：

```rust
#[test]
fn rate_limit_event_serializes_snake_case_kind() {
    let key = InflightKey { agent_id: Some("agent-1".into()), session_id: "sess-1".into() };
    let ev = TraceEvent::rate_limit(&key, Duration::from_secs(7), false);
    let json = serde_json::to_string(&ev).unwrap();
    assert!(json.contains("\"rate_limited\""));
    assert!(json.contains("\"retry_after_secs\":7"));
    let cleared = TraceEvent::rate_limit(&key, Duration::ZERO, true);
    assert!(serde_json::to_string(&cleared).unwrap().contains("\"rate_limit_cleared\""));
}

#[test]
fn replay_json_without_rate_limit_deserializes() {
    let key = InflightKey { agent_id: None, session_id: "sess-1".into() };
    let ev = TraceEvent::rate_limit(&key, Duration::from_secs(2), false);
    let mut v = serde_json::to_value(&ev).unwrap();
    v.as_object_mut().unwrap().remove("rate_limit");
    let back: TraceEvent = serde_json::from_value(v).unwrap();
    assert_eq!(back.rate_limit, None);
}
```

`src/api/mod.rs` tests（利用现有 `response_with_retry_after` helper 风格；若 429 重试路径已有 wiremock/假 server 基建则复用，否则把事件决策逻辑提取为纯函数测试）：

```rust
#[test]
fn rate_limit_events_emitted_around_backoff() {
    // 提取的纯函数：给定 (requester, wait, already_sent) 返回应发的零到两个事件。
    let key = InflightKey { agent_id: Some("a".into()), session_id: "s".into() };
    let evs = super::rate_limit_events_for_backoff(Some(&key), Duration::from_secs(5), false);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].kind, crate::teams::trace_sink::TraceEventKind::RateLimited);
    assert_eq!(
        evs[0].rate_limit.as_ref().map(|r| r.retry_after_secs),
        Some(5)
    );
    // 连续第二次 429：先 cleared 再 limited（倒计时重置）。
    let evs = super::rate_limit_events_for_backoff(Some(&key), Duration::from_secs(9), true);
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].kind, crate::teams::trace_sink::TraceEventKind::RateLimitCleared);
    assert_eq!(evs[1].kind, crate::teams::trace_sink::TraceEventKind::RateLimited);
    assert_eq!(
        evs[1].rate_limit.as_ref().map(|r| r.retry_after_secs),
        Some(9)
    );
    // 无 requester：静默跳过。
    assert!(super::rate_limit_events_for_backoff(None, Duration::from_secs(5), false).is_empty());
}
```

- [x] **Step 2: 跑测试确认失败**

Run: `cargo test teams::trace_sink api::`
Expected: FAIL（kind 变体 / rate_limit 字段 / rate_limit_events_for_backoff 不存在）

- [x] **Step 3: 最小实现**

`src/teams/trace_sink.rs`：

```rust
// TraceEventKind 枚举末尾：
    /// An LLM request hit 429 and is backing off (carries `rate_limit`).
    RateLimited,
    /// A previously rate-limited request resumed (retry succeeded or gave up).
    RateLimitCleared,

// RateLimitInfo（TraceEvent 定义前）：
/// Payload for `rate_limited` / `rate_limit_cleared` events. Not persisted
/// to JSONL replay consumers' critical path — purely advisory for live UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RateLimitInfo {
    pub agent_id: Option<String>,
    pub session_id: String,
    /// Server-supplied (or default) backoff, for badge countdown display.
    pub retry_after_secs: u64,
}

// TraceEvent 字段（question 字段后）：
    /// Present only for rate-limit events (`kind` = rate_limited /
    /// rate_limit_cleared).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimitInfo>,
```

`from_progress`、`question()` 补 `rate_limit: None`。新构造器（`question()` 旁）：

```rust
    /// Build a rate-limit lifecycle event (429 backoff pending / cleared).
    /// `node_id` = agent_id when known (subagent panel match), else the
    /// session id (main-loop degraded routing).
    pub fn rate_limit(key: &crate::api::InflightKey, retry_after: std::time::Duration, cleared: bool) -> Self {
        Self {
            ts: chrono::Utc::now().timestamp_millis(),
            session_id: key.session_id.clone(),
            node_id: key
                .agent_id
                .clone()
                .unwrap_or_else(|| key.session_id.clone()),
            parent_id: None,
            label: "rate limited".into(),
            status: if cleared { "running".into() } else { "rate_limited".into() },
            round: None,
            current_tool: None,
            current_params: None,
            elapsed_ms: 0,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error: None,
            result: None,
            text_delta: None,
            reasoning_delta: None,
            kind: if cleared {
                TraceEventKind::RateLimitCleared
            } else {
                TraceEventKind::RateLimited
            },
            permission: None,
            question: None,
            rate_limit: Some(RateLimitInfo {
                agent_id: key.agent_id.clone(),
                session_id: key.session_id.clone(),
                retry_after_secs: retry_after.as_secs(),
            }),
        }
    }
```

（注意循环依赖方向：`teams::trace_sink` 引用 `api::InflightKey`——确认 crate 内模块无循环；若有，把 `RateLimitInfo` 字段直接作为 `rate_limit()` 的参数传入：`pub fn rate_limit(agent_id: Option<String>, session_id: String, retry_after: Duration, cleared: bool)`，api/mod.rs 调用处自己拆 key。**采用此无依赖形态**，上文测试相应调整。）

`src/api/mod.rs`：

```rust
/// Pure decision helper for 429 backoff trace events (unit-testable without
/// a live endpoint). Returns the events to broadcast for this backoff round:
/// on a repeated 429 the previous limited is cleared first (badge countdown
/// resets), then the new limited fires.
pub(crate) fn rate_limit_events_for_backoff(
    requester: Option<&InflightKey>,
    wait: Duration,
    already_sent: bool,
) -> Vec<crate::teams::trace_sink::TraceEvent> {
    let Some(key) = requester else { return Vec::new() };
    let mut evs = Vec::with_capacity(2);
    if already_sent {
        evs.push(crate::teams::trace_sink::TraceEvent::rate_limit(
            key.agent_id.clone(), key.session_id.clone(), Duration::ZERO, true,
        ));
    }
    evs.push(crate::teams::trace_sink::TraceEvent::rate_limit(
        key.agent_id.clone(), key.session_id.clone(), wait, false,
    ));
    evs
}
```

429 分支接线（mod.rs:474 起，`if attempt < API_MAX_RETRIES` 块内 `tracing::warn!` 后）：

```rust
                            for ev in rate_limit_events_for_backoff(
                                self.requester_key().as_ref(),
                                wait,
                                rate_limited_sent,
                            ) {
                                let _ = crate::teams::trace_sink::trace_hub().send(ev);
                            }
                            rate_limited_sent = true;
```

`rate_limited_sent` 声明在 `for attempt` 循环前（`let mut rate_limited_sent = false;`）；成功返回路径（`return Ok(resp)` 前）与最终放弃路径补：

```rust
                    if rate_limited_sent {
                        if let Some(key) = self.requester_key() {
                            let _ = crate::teams::trace_sink::trace_hub().send(
                                crate::teams::trace_sink::TraceEvent::rate_limit(
                                    key.agent_id.clone(), key.session_id.clone(),
                                    Duration::ZERO, true,
                                ),
                            );
                        }
                    }
```

- [x] **Step 4: 跑测试确认通过 + 回归**

Run: `cargo test api:: teams::trace_sink`
Run: `cargo test tui::app::server_side`
Expected: PASS（TUI `trace_event_to_app_events` 对新 kind 落 `_ => vec![]` 忽略分支——**先确认该 match 有兜底**；若无兜底导致编译错误，在 server_side.rs 加 `TraceEventKind::RateLimited | TraceEventKind::RateLimitCleared => vec![]`，这正是 tasks.md 2.4/边界条件要求的忽略语义）

- [x] **Step 5: Commit**

```bash
git add src/api/mod.rs src/teams/trace_sink.rs src/tui/app/server_side.rs
git commit -m "feat(api): broadcast rate_limited/rate_limit_cleared trace events on 429 backoff"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 7: 主 loop 注册进 InflightRegistry（决策 1「主 loop 也注册」）

**Files:**
- Modify: 主 loop ApiClient 构造点（TUI：`src/tui/app/turn.rs`；daemon：`grep -rn "ApiClient::new\|with_clients" src/daemon src/agent | head` 定位的构造点）

**Interfaces:**
- Consumes: Task 5 的 `with_requester`
- Produces: 主会话请求以 `InflightKey { agent_id: None, session_id }` 注册；本期无主 UI 消费（通道就绪，决策 1）

- [x] **Step 1: 定位主 loop 构造点**

Run: `grep -rn "ApiClient::new\|ApiClient::with_clients" src/daemon src/tui src/agent --include="*.rs" | grep -v test`
Expected: 列出主会话 turn 路径的构造点（预期 src/tui/app/turn.rs 与 daemon chat handler 各一处）

- [x] **Step 2: 接线（每处构造点）**

在既有 `.with_usage_context(...)` 链后追加 `.with_requester(None, <session_id>.to_string())`；若该处 usage_context 已含 session_id（`UsageContext::main(session_id)` 形态），则 Task 5 的 fallback 已自动覆盖，**无需显式调用**——此时仅需在代码注释中确认，并直接进入 Step 3 验证。

- [x] **Step 3: 验证注册生效**

Run: `cargo test api::inflight`
并人工检查：`requester_falls_back_to_usage_context` 测试（Task 5）已证明 usage_context 路径；主 loop 各构造点若带 `UsageContext::main(<session>)` 即自动注册。

- [x] **Step 4: Commit**

```bash
git add -u
git commit -m "feat(api): register main-loop LLM requests in InflightRegistry"
```

（若 Step 2 结论是「全部被 usage_context fallback 覆盖、零改动」，则跳过 commit，在 PR 描述中注明。）

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 8: SubagentDetailPanel 渲染升级——markdown 正文 + reasoning 折叠气泡（tasks.md 3.2 + 3.3 部分）

**Files:**
- Modify: `web/src/features/panels/SubagentDetailPanel.tsx:321-322`（LiveTextCard 挂载点）、`:444-470`（LiveTextCard 实现）、`:646` 附近（ReactMarkdown 渲染 helper 复用）
- Test: `web/src/features/panels/SubagentDetailPanel.test.tsx`

**Interfaces:**
- Consumes: Task 3 的 `SubagentNode.liveReasoning`、`liveNode`（现有 `useSubagentTraceStore` 订阅）
- Produces:
  - `<LiveTextCard text streaming />` 正文升级为 markdown 气泡（ReactMarkdown + remarkGfm，复用文件内 646 行既有渲染 helper 的组件形态）
  - `<ReasoningCard text streaming />`：折叠气泡（默认折叠，可展开），样式区别于正文（斜体/淡色 `text-muted-foreground` + 左侧边框或 `bg-muted/40`，与现有 meta 行风格一致）
  - 挂载规则：非终态 `liveNode.liveText` → LiveTextCard(streaming)；非终态 `liveNode.liveReasoning` → ReasoningCard(streaming)；终态 → resultText 权威替换（现状 321-322 行的 terminal 分支保留）；流式优先于 3s 轮询消息列表（LiveTextCard 本就渲染在消息列表上方，保持）

**关键现状说明：** 面板现有 `ReactMarkdown` import（第 2 行）与 `remarkGfm` 已在 646 行用于历史消息渲染——LiveTextCard 直接复用同一组件树形态即可。LiveTextCard 现有「尾部 6 行折叠 + 展开」逻辑（444-470）对 markdown 不再适用（按行截断会切坏 markdown 结构）：streaming 态改为整体渲染 + 容器 `max-h` 滚动（`max-h-64 overflow-y-auto`），保留 expanded 状态仅用于 reasoning 气泡。ReasoningCard 默认折叠显示「思考过程（N 字符）」摘要行，点击展开渲染 markdown 全文。

- [x] **Step 1: 写失败测试**（`SubagentDetailPanel.test.tsx` 追加；复用文件内既有 render helper/mock client 模式）

```tsx
describe("streaming markdown + reasoning", () => {
  it("非终态 liveText 以 markdown 渲染（**bold** 变为 <strong>）", async () => {
    useSubagentTraceStore.getState().upsertFromEvent(makeTraceEv({
      node_id: NODE, status: "running", text_delta: "这是 **重点** 内容",
    }));
    renderPanel();
    expect(await screen.findByText("重点")).toHaveProperty("tagName", "STRONG");
  });

  it("reasoning 以折叠气泡渲染，默认折叠、点击展开", async () => {
    useSubagentTraceStore.getState().upsertFromEvent(makeTraceEv({
      node_id: NODE, status: "running", reasoning_delta: "推理片段一",
    }));
    renderPanel();
    const toggle = await screen.findByText(/思考过程/);
    expect(screen.queryByText("推理片段一")).not.toBeInTheDocument();
    fireEvent.click(toggle);
    expect(await screen.findByText("推理片段一")).toBeInTheDocument();
  });

  it("终态后 liveReasoning 气泡消失，result 权威替换正文", async () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(makeTraceEv({ node_id: NODE, status: "running", reasoning_delta: "想", text_delta: "流式" }));
    s.upsertFromEvent(makeTraceEv({ node_id: NODE, status: "completed", result: "最终结果" }));
    renderPanel();
    expect(screen.queryByText(/思考过程/)).not.toBeInTheDocument();
    expect(await screen.findByText("最终结果")).toBeInTheDocument();
  });
});
```

（`makeTraceEv`/`renderPanel` 为测试文件内既有或需补的 helper：makeTraceEv 镜像 subagentTraceStore.test.ts 的 ev()；renderPanel 用现有测试的 client mock + `<SubagentDetailPanel client={...} rootSessionId="sess" nodeId={NODE} .../>` 形态，props 以该组件实际签名为准。）

- [x] **Step 2: 跑测试确认失败**

Run: `cd web && npx vitest run src/features/panels/SubagentDetailPanel.test.tsx`
Expected: FAIL（markdown 未渲染 / 无「思考过程」气泡）

- [x] **Step 3: 最小实现**

LiveTextCard 改造（替换 444-470 的按行截断实现）：

```tsx
function LiveTextCard({ text, streaming = false }: { text: string; streaming?: boolean }) {
  const tailRef = useRef<HTMLDivElement>(null);
  // Streaming markdown: render the whole buffer in a scroll-capped bubble;
  // per-line tail truncation is gone (it would slice markdown structures).
  useEffect(() => {
    const tail = tailRef.current;
    if (streaming && tail) tail.scrollTop = tail.scrollHeight;
  }, [text, streaming]);
  return (
    <div
      ref={tailRef}
      className="max-h-64 overflow-y-auto rounded-md border border-border bg-muted/40 px-3 py-2 text-[13px]"
    >
      <ReactMarkdown remarkPlugins={[remarkGfm]}>{text}</ReactMarkdown>
      {streaming && <span className="animate-pulse text-muted-foreground">▍</span>}
    </div>
  );
}

function ReasoningCard({ text, streaming = false }: { text: string; streaming?: boolean }) {
  const [expanded, setExpanded] = useState(false);
  return (
    <div className="rounded-md border border-dashed border-border bg-muted/20 px-3 py-2 text-[12px] italic text-muted-foreground">
      <button
        type="button"
        className="flex w-full items-center gap-1 text-left"
        onClick={() => setExpanded((v) => !v)}
      >
        {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
        思考过程（{text.length} 字符）{streaming ? "· 生成中" : ""}
      </button>
      {expanded && <ReactMarkdown remarkPlugins={[remarkGfm]}>{text}</ReactMarkdown>}
    </div>
  );
}
```

挂载点（321-322 行区域）：

```tsx
      {!terminal && liveNode?.liveReasoning && (
        <ReasoningCard text={liveNode.liveReasoning} streaming />
      )}
      {!terminal && liveNode?.liveText && <LiveTextCard text={liveNode.liveText} streaming />}
      {terminal && liveNode?.resultText && <LiveTextCard text={liveNode.resultText} />}
```

（`ChevronDown/ChevronRight` import 自 lucide-react，与文件既有 import 风格一致；`LIVE_TEXT_TAIL_LINES` 常量删除。）

- [x] **Step 4: 跑测试确认通过 + 回归**

Run: `cd web && npx vitest run src/features/panels/SubagentDetailPanel.test.tsx`
Expected: PASS（含既有轮询/消息列表用例）

- [x] **Step 5: Commit**

```bash
git add web/src/features/panels/SubagentDetailPanel.tsx web/src/features/panels/SubagentDetailPanel.test.tsx
git commit -m "feat(web): stream assistant text as markdown bubble with collapsible reasoning card"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 9: Composer 路由分流 + 面板输入口移除（tasks.md 1.1 + 1.2 + 1.3 + 1.4）

**Files:**
- Create: `web/src/state/subagentComposerStore.ts`（跨组件共享 targetCap/terminal 的 zustand store）
- Modify: `web/src/App.tsx:86-90`（subagentTabMeta 已有）、`:479-498`（Composer onSend/onStop 分流）
- Modify: `web/src/features/panels/SubagentDetailPanel.tsx:216-233`（删 sendReply）、`:377-410` 附近（删 textarea + 发送按钮块，保留「取消」按钮 286 行块）、组件挂载/卸载与 targetCap/terminal 变化时同步 store
- Test: `web/src/state/subagentComposerStore.test.ts`（新建）、`web/src/features/panels/SubagentDetailPanel.test.tsx`（textarea 消失断言）、App 路由测试（若 App.test 不存在则并入 composerStore/panel 测试覆盖路由纯函数）

**Interfaces:**
- Consumes: `client.sendChildMessage(sessionId, capability, content)`（client.ts:700）、`client.cancelChild(sessionId, capability)`（client.ts:684）；面板现有 `rootSessionId`/`targetCap`/`terminal`
- Produces:
  - `useSubagentComposerStore`：`{ targetCap: string | null; rootSessionId: string | null; terminal: boolean; setTarget(cap, rootSessionId, terminal): void; clear(): void }`
  - App.tsx 分流逻辑：activeTab 为 subagent tab（`activeTabId.startsWith("subagent:")` 且 subagentTabMeta 存在）且 store.targetCap 非空且非 terminal → onSend 调 sendChildMessage、onStop 调 cancelChild；否则走现有主会话回调
  - 判活禁用：subagent tab 下 `terminal === true` 或 `targetCap === null` 时 Composer 显示禁用态（见 Step 3 的 placeholder/禁用方案）

**关键现状说明：** Composer 无 `disabled` prop（发送按钮仅 `disabled={!text.trim() || !modelReady}`，Composer.tsx:202）。最小侵入方案：subagent tab 终态时**不卸载 Composer**，而是在 App 层分流函数中拦截（onSend 时若 terminal → `toast.info("该子代理已结束，无法继续对话")` 直接 return；onStop 同理 toast 提示），并在 subagent tab 下传一个惰性提示——因 Composer 无 placeholder prop，终态提示用 toast 即可满足「判活禁用（提示已结束）」的边界条件，不扩 Composer 组件 API（YAGNI）。textarea 移除后，「消息已发送，子代理将在下一轮开始时收到」的 replyNotice 语义由 toast 承接。tasks.md 1.3：ModelModeChips 在 App.tsx:478 无条件渲染（`!usagePageOpen && !toolMetricsPageOpen && !showWelcome`），确认无 subagent tab 条件分支即可，写一个渲染断言测试。

- [x] **Step 1: 写失败测试**

`web/src/state/subagentComposerStore.test.ts`（新建）：

```ts
import { beforeEach, describe, expect, it } from "vitest";
import { useSubagentComposerStore } from "./subagentComposerStore";

describe("subagentComposerStore", () => {
  beforeEach(() => useSubagentComposerStore.getState().clear());

  it("setTarget 记录 cap/session/terminal，clear 复位", () => {
    useSubagentComposerStore.getState().setTarget("cap-1", "sess-1", false);
    expect(useSubagentComposerStore.getState().targetCap).toBe("cap-1");
    expect(useSubagentComposerStore.getState().rootSessionId).toBe("sess-1");
    expect(useSubagentComposerStore.getState().terminal).toBe(false);
    useSubagentComposerStore.getState().clear();
    expect(useSubagentComposerStore.getState().targetCap).toBeNull();
  });
});
```

`SubagentDetailPanel.test.tsx` 追加：

```tsx
it("subagent tab 不再渲染面板内 textarea，取消按钮保留", async () => {
  renderPanelRunning(); // 既有 helper：非终态、带 targetCap 的面板
  expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
  expect(await screen.findByText(/取消/)).toBeInTheDocument();
});

it("面板挂载时把 targetCap 写入 subagentComposerStore，卸载时清除", async () => {
  const { unmount } = renderPanelRunning();
  expect(useSubagentComposerStore.getState().targetCap).toBe("cap-mock");
  unmount();
  expect(useSubagentComposerStore.getState().targetCap).toBeNull();
});
```

App 分流纯函数测试（`web/src/state/subagentComposerStore.test.ts` 内，把分流决策提取为纯函数 `resolveComposerTarget` 便于单测）：

```ts
it("subagent tab 且存活 → child 目标；chat tab / 终态 / 无 cap → 主会话", () => {
  const child = { kind: "child" as const, sessionId: "sess-1", cap: "cap-1" };
  expect(resolveComposerTarget("subagent:sess-1:n1", { targetCap: "cap-1", rootSessionId: "sess-1", terminal: false }))
    .toEqual(child);
  expect(resolveComposerTarget("chat", { targetCap: "cap-1", rootSessionId: "sess-1", terminal: false })).toEqual({ kind: "main" });
  expect(resolveComposerTarget("subagent:sess-1:n1", { targetCap: "cap-1", rootSessionId: "sess-1", terminal: true })).toEqual({ kind: "main" });
  expect(resolveComposerTarget("subagent:sess-1:n1", { targetCap: null, rootSessionId: null, terminal: false })).toEqual({ kind: "main" });
});
```

- [x] **Step 2: 跑测试确认失败**

Run: `cd web && npx vitest run src/state/subagentComposerStore.test.ts src/features/panels/SubagentDetailPanel.test.tsx`
Expected: FAIL（store / resolveComposerTarget 不存在；textarea 仍在）

- [x] **Step 3: 最小实现**

`web/src/state/subagentComposerStore.ts`（全文）：

```ts
/**
 * Bridge between SubagentDetailPanel (which resolves the scoped navigation
 * capability via polling) and the App-level Composer (which owns send/stop).
 * The panel publishes its target on mount/poll; the App routes Composer
 * callbacks to the child inbox while a subagent tab is active.
 */
import { create } from "zustand";

export interface SubagentComposerTarget {
  targetCap: string | null;
  rootSessionId: string | null;
  terminal: boolean;
  setTarget: (cap: string | null, rootSessionId: string | null, terminal: boolean) => void;
  clear: () => void;
}

export const useSubagentComposerStore = create<SubagentComposerTarget>((set) => ({
  targetCap: null,
  rootSessionId: null,
  terminal: false,
  setTarget: (targetCap, rootSessionId, terminal) => set({ targetCap, rootSessionId, terminal }),
  clear: () => set({ targetCap: null, rootSessionId: null, terminal: false }),
}));

/** Pure routing decision for the App-level Composer (unit-testable). */
export type ComposerRoute =
  | { kind: "child"; sessionId: string; cap: string }
  | { kind: "main" };

export function resolveComposerTarget(
  activeTabId: string | null,
  target: Pick<SubagentComposerTarget, "targetCap" | "rootSessionId" | "terminal">,
): ComposerRoute {
  if (
    activeTabId?.startsWith("subagent:") &&
    target.targetCap &&
    target.rootSessionId &&
    !target.terminal
  ) {
    return { kind: "child", sessionId: target.rootSessionId, cap: target.targetCap };
  }
  return { kind: "main" };
}
```

`SubagentDetailPanel.tsx`：
- 删 `sendReply`（216-233）、`replyText`/`sendingReply`/`replyNotice` state、textarea + 发送按钮 JSX 块（377-410 附近，以 `targetCap && !terminal` 包裹的输入区）；保留 286 行「取消」按钮块。
- 同步 store（组件体内，`targetCap`/`terminal`/`rootSessionId` 已就绪后）：

```tsx
  useEffect(() => {
    useSubagentComposerStore.getState().setTarget(targetCap, rootSessionId, terminal);
    return () => useSubagentComposerStore.getState().clear();
  }, [targetCap, rootSessionId, terminal]);
```

`web/src/App.tsx` Composer 回调（479-498 区域）：

```tsx
                  <Composer
                    onSend={(text) => {
                      const route = resolveComposerTarget(
                        activeTabId,
                        useSubagentComposerStore.getState(),
                      );
                      if (route.kind === "child") {
                        void client
                          .sendChildMessage(route.sessionId, route.cap, text)
                          .then(() => toast.success("消息已发送，子代理将在下一轮开始时收到。"))
                          .catch((e) => toast.error(`发送失败：${e instanceof Error ? e.message : e}`));
                        return;
                      }
                      const tabState = useSubagentComposerStore.getState();
                      if (activeTabId?.startsWith("subagent:") && (tabState.terminal || !tabState.targetCap)) {
                        toast.info("该子代理已结束或不可寻址，无法继续对话。");
                        return;
                      }
                      if (!activeId || !activeStore) return;
                      const state = activeStore.getState();
                      if (state.isRunning) {
                        state.enqueueInput(text);
                      } else {
                        void runSessionTurn(client, activeId, text);
                      }
                    }}
                    onStop={() => {
                      const route = resolveComposerTarget(
                        activeTabId,
                        useSubagentComposerStore.getState(),
                      );
                      if (route.kind === "child") {
                        void client.cancelChild(route.sessionId, route.cap);
                        return;
                      }
                      if (activeId) void stopSessionTurn(client, activeId);
                    }}
                    onSteer={(index) => {
                      if (activeId) void steerQueuedInput(client, activeId, index);
                    }}
                    onCommand={handleCommand}
                  />
```

（import：`resolveComposerTarget, useSubagentComposerStore` from `./state/subagentComposerStore`；`toast` 已在 App.tsx 使用 sonner——确认现有 import。）

tasks.md 1.3 验证测试（SubagentDetailPanel.test.tsx 或 App 级）：断言 subagent tab 激活时 ModelModeChips 仍渲染（App.tsx:478 无 tab 条件）。若 App 级渲染测试基建缺失，以人工核对 + 在 1.3 任务勾选说明中记录「代码走查确认无 tab 条件渲染」代替自动化用例。

- [x] **Step 4: 跑测试确认通过 + 回归**

Run: `cd web && npx vitest run src/state/subagentComposerStore.test.ts src/features/panels/SubagentDetailPanel.test.tsx`
Expected: PASS

- [x] **Step 5: Commit**

```bash
git add web/src/state/subagentComposerStore.ts web/src/state/subagentComposerStore.test.ts web/src/App.tsx web/src/features/panels/SubagentDetailPanel.tsx web/src/features/panels/SubagentDetailPanel.test.tsx
git commit -m "feat(web): route Composer to child inbox on subagent tabs, drop in-panel textarea"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 10: 前端限流事件类型 + usePermissionTrace 路由（tasks.md 4.3 前置）

**Files:**
- Modify: `web/src/api/types.ts:278-285`（kind 联合 + rate_limit 字段）
- Modify: `web/src/hooks/usePermissionTrace.ts:58-90`（handleEvent 加限流分支）
- Create: `web/src/state/rateLimitStore.ts`
- Test: `web/src/state/rateLimitStore.test.ts`（新建）

**Interfaces:**
- Consumes: Task 6 的 `rate_limited` / `rate_limit_cleared` SSE 事件
- Produces:
  - `interface RateLimitInfo { agent_id?: string | null; session_id: string; retry_after_secs: number }`；`TraceEvent.rate_limit?: RateLimitInfo | null`；kind 联合加 `"rate_limited" | "rate_limit_cleared"`
  - `useRateLimitStore`：`{ limited: Map<string, { retryAfterSecs: number; since: number }>; applyEvent(ev: TraceEvent): void; sweep(): void }`——key 为 `ev.node_id`（subagent agent_id 或 session 降级键）；`applyEvent` 在 rate_limited 时 set、rate_limit_cleared 时 delete；`sweep()` 清除 `Date.now() - since > (retryAfterSecs + 60) * 1000` 的过期项（cleared 事件丢失兜底）
  - Task 11 消费：`useRateLimitStore((s) => s.limited.get(nodeId))`

- [x] **Step 1: 写失败测试**（`web/src/state/rateLimitStore.test.ts`）

```ts
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { TraceEvent } from "../api/types";
import { useRateLimitStore } from "./rateLimitStore";

function rlEv(kind: "rate_limited" | "rate_limit_cleared", nodeId: string, secs = 7): TraceEvent {
  return {
    ts: Date.now(), session_id: "sess", node_id: nodeId, parent_id: null,
    label: "rate limited", status: kind === "rate_limited" ? "rate_limited" : "running",
    elapsed_ms: 0, cumulative_tokens: 0, kind,
    rate_limit: { agent_id: nodeId, session_id: "sess", retry_after_secs: secs },
  };
}

describe("rateLimitStore", () => {
  beforeEach(() => {
    useRateLimitStore.setState({ limited: new Map() });
    vi.useRealTimers();
  });

  it("rate_limited 点亮、rate_limit_cleared 熄灭", () => {
    const s = useRateLimitStore.getState();
    s.applyEvent(rlEv("rate_limited", "agent-1", 7));
    expect(useRateLimitStore.getState().limited.get("agent-1")?.retryAfterSecs).toBe(7);
    useRateLimitStore.getState().applyEvent(rlEv("rate_limit_cleared", "agent-1"));
    expect(useRateLimitStore.getState().limited.has("agent-1")).toBe(false);
  });

  it("连续 rate_limited 重置倒计时（since 更新）", () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000);
    useRateLimitStore.getState().applyEvent(rlEv("rate_limited", "agent-1", 7));
    vi.setSystemTime(5_000);
    useRateLimitStore.getState().applyEvent(rlEv("rate_limited", "agent-1", 9));
    const entry = useRateLimitStore.getState().limited.get("agent-1");
    expect(entry?.since).toBe(5_000);
    expect(entry?.retryAfterSecs).toBe(9);
  });

  it("sweep 清除超过 retryAfterSecs+60s 未收到 cleared 的过期项", () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    useRateLimitStore.getState().applyEvent(rlEv("rate_limited", "agent-1", 2));
    vi.setSystemTime(63_000); // 2s + 60s 宽限之后
    useRateLimitStore.getState().sweep();
    expect(useRateLimitStore.getState().limited.has("agent-1")).toBe(false);
  });

  it("progress 等其他 kind 不影响限流状态", () => {
    const s = useRateLimitStore.getState();
    s.applyEvent(rlEv("rate_limited", "agent-1"));
    s.applyEvent({ ...rlEv("rate_limited", "agent-2"), kind: "progress" });
    expect(useRateLimitStore.getState().limited.has("agent-2")).toBe(false);
    expect(useRateLimitStore.getState().limited.has("agent-1")).toBe(true);
  });
});
```

- [x] **Step 2: 跑测试确认失败**

Run: `cd web && npx vitest run src/state/rateLimitStore.test.ts`
Expected: FAIL（store 不存在 / 类型缺 kind）

- [x] **Step 3: 最小实现**

`web/src/api/types.ts`：

```ts
export interface RateLimitInfo {
  agent_id?: string | null;
  session_id: string;
  retry_after_secs: number;
}
```

TraceEvent kind 联合加 `| "rate_limited" | "rate_limit_cleared"`；字段加 `rate_limit?: RateLimitInfo | null;`。

`web/src/state/rateLimitStore.ts`（全文）：

```ts
/**
 * Volatile rate-limit badge state, driven by rate_limited /
 * rate_limit_cleared trace events. NOT persisted (design: badge is advisory;
 * a lost `cleared` event is healed by the sweep grace window).
 */
import { create } from "zustand";
import type { TraceEvent } from "../api/types";

export interface RateLimitEntry {
  retryAfterSecs: number;
  since: number;
}

/** Grace beyond retry_after before a never-cleared entry is swept. */
const SWEEP_GRACE_MS = 60_000;

interface RateLimitState {
  /** Keyed by trace event node_id (subagent agent_id, or session id for the
   *  main loop's degraded routing). */
  limited: Map<string, RateLimitEntry>;
  applyEvent: (ev: TraceEvent) => void;
  sweep: () => void;
}

export const useRateLimitStore = create<RateLimitState>((set) => ({
  limited: new Map(),
  applyEvent: (ev) => {
    if (ev.kind !== "rate_limited" && ev.kind !== "rate_limit_cleared") return;
    set((state) => {
      const limited = new Map(state.limited);
      if (ev.kind === "rate_limit_cleared") {
        limited.delete(ev.node_id);
      } else {
        limited.set(ev.node_id, {
          retryAfterSecs: ev.rate_limit?.retry_after_secs ?? 0,
          since: Date.now(),
        });
      }
      return { limited };
    });
  },
  sweep: () => {
    const now = Date.now();
    set((state) => {
      const limited = new Map(state.limited);
      for (const [k, v] of limited) {
        if (now - v.since > v.retryAfterSecs * 1000 + SWEEP_GRACE_MS) limited.delete(k);
      }
      return { limited };
    });
  },
}));
```

`usePermissionTrace.ts` handleEvent（question_resolved 分支后）：

```ts
    } else if (ev.kind === "rate_limited" || ev.kind === "rate_limit_cleared") {
      useRateLimitStore.getState().applyEvent(ev);
    }
```

（import useRateLimitStore。注意 Task 3 已保证这两类 kind 不进 subagentTraceStore。）

- [x] **Step 4: 跑测试确认通过**

Run: `cd web && npx vitest run src/state/rateLimitStore.test.ts src/hooks`
Expected: PASS

- [x] **Step 5: Commit**

```bash
git add web/src/api/types.ts web/src/state/rateLimitStore.ts web/src/state/rateLimitStore.test.ts web/src/hooks/usePermissionTrace.ts
git commit -m "feat(web): volatile rate-limit store driven by trace events"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 11: SubagentDetailPanel 限流徽标 + 倒计时（tasks.md 4.3 + 4.4 前端）

**Files:**
- Modify: `web/src/features/panels/SubagentDetailPanel.tsx:296-300` 附近（状态 meta 行区域加徽标）
- Test: `web/src/features/panels/SubagentDetailPanel.test.tsx`

**Interfaces:**
- Consumes: Task 10 的 `useRateLimitStore`（key = 面板 `nodeId` props）
- Produces: 徽标 JSX：`<span className="text-warning ...">限流等待中 · 剩余 Ns</span>`，N 每秒递减（组件内 `useState` + 1s `setInterval`，从 `entry.since + retryAfterSecs*1000 - Date.now()` 推导，≤0 时本地移除显示）；徽标仅在 entry 存在时出现；组件挂载时起 30s 周期的 `sweep()` interval，卸载清理

**关键现状说明：** `text-warning` 为项目内既有语义色类（tasks.md 原文指定）；若 Tailwind 主题中不存在该类，用等价的既有 warning 色 utility（grep `text-warning` web/src 确认，已有用法则直接用）。倒计时显示用 Math.ceil 避免 "剩余 0s" 闪帧。

- [x] **Step 1: 写失败测试**（SubagentDetailPanel.test.tsx 追加）

```tsx
describe("rate-limit badge", () => {
  beforeEach(() => {
    useRateLimitStore.setState({ limited: new Map() });
    vi.useRealTimers();
  });

  it("rate_limited 事件后徽标出现并倒计时，cleared 后消失", async () => {
    renderPanelRunning();
    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limited", NODE, 5));
    });
    expect(await screen.findByText(/限流等待中 · 剩余 [45]s/)).toBeInTheDocument();
    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limit_cleared", NODE));
    });
    expect(screen.queryByText(/限流等待中/)).not.toBeInTheDocument();
  });

  it("非限流状态不显示徽标", async () => {
    renderPanelRunning();
    expect(screen.queryByText(/限流等待中/)).not.toBeInTheDocument();
  });

  it("其他 node 的限流事件不影响本面板", async () => {
    renderPanelRunning();
    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limited", "other-agent", 5));
    });
    expect(screen.queryByText(/限流等待中/)).not.toBeInTheDocument();
  });
});
```

（`makeRateLimitEv` helper 同 rateLimitStore.test.ts 的 rlEv；`act` 来自 @testing-library/react。）

- [x] **Step 2: 跑测试确认失败**

Run: `cd web && npx vitest run src/features/panels/SubagentDetailPanel.test.tsx`
Expected: FAIL（无徽标）

- [x] **Step 3: 最小实现**

SubagentDetailPanel 组件体内（meta 行渲染之前）：

```tsx
  const rateLimited = useRateLimitStore((s) => s.limited.get(nodeId));
  const [remainSecs, setRemainSecs] = useState<number | null>(null);
  useEffect(() => {
    if (!rateLimited) {
      setRemainSecs(null);
      return;
    }
    const tick = () => {
      const left = Math.ceil(
        (rateLimited.since + rateLimited.retryAfterSecs * 1000 - Date.now()) / 1000,
      );
      setRemainSecs(Math.max(left, 0));
    };
    tick();
    const id = setInterval(tick, 1000);
    return () => clearInterval(id);
  }, [rateLimited]);

  // Lost `rate_limit_cleared` events (SSE Lagged) would pin the badge
  // forever; sweep stale entries periodically.
  useEffect(() => {
    const id = setInterval(() => useRateLimitStore.getState().sweep(), 30_000);
    return () => clearInterval(id);
  }, []);
```

meta 行区域（约 298 行的 meta 容器内追加）：

```tsx
        {rateLimited && remainSecs !== null && (
          <span className="inline-flex items-center gap-1 rounded-full bg-warning/10 px-2 py-0.5 text-[11px] font-medium text-warning">
            <Timer size={11} /> 限流等待中 · 剩余 {remainSecs}s
          </span>
        )}
```

（`Timer` import 自 lucide-react；若 `text-warning`/`bg-warning/10` 不存在则改用项目既有等价类——先 `grep -rn "text-warning" web/src | head -3` 确认。）

- [x] **Step 4: 跑测试确认通过 + 回归**

Run: `cd web && npx vitest run src/features/panels/SubagentDetailPanel.test.tsx`
Expected: PASS

- [x] **Step 5: Commit**

```bash
git add web/src/features/panels/SubagentDetailPanel.tsx web/src/features/panels/SubagentDetailPanel.test.tsx
git commit -m "feat(web): rate-limit countdown badge on subagent detail panel"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

### Task 12: 全量回归 + 手工端到端 + 验证报告（tasks.md 5.1 + 5.2 + 5.3）

**Files:**
- Create: `openspec/changes/subagent-interaction-visibility/verification-report.md`

**Interfaces:**
- Consumes: Task 1-11 全部产物
- Produces: 验证报告（spec 场景逐条核对结论）

- [x] **Step 1: 后端全量测试（tasks.md 5.2）**

Run: `cargo test teams:: api::`
Expected: PASS

- [x] **Step 2: 前端全量测试（tasks.md 5.2）**

Run: `cd web && npx vitest run`
Expected: PASS

- [x] **Step 3: 手工端到端清单（tasks.md 5.1，逐项记录结果）**

启动 daemon + web dev server，逐项执行并记录：
1. 打开 subagent tab → 底部 Composer 输入消息发送 → 子代理下一轮边界消费（面板消息列表出现 user 消息）→ Stop 按钮调 cancelChild（子代理取消）。
2. 思考模型 subagent 运行中 → 正文 markdown 气泡实时增长（无 3s 轮询延迟）→ reasoning 折叠气泡出现、可展开 → 终态后 result 权威替换、reasoning 气泡消失。
3. 人为限流（低配额账号或 mock 429 响应）→ 面板 meta 行出现「限流等待中 · 剩余 Ns」→ 退避结束徽标消失。
4. 降级：旧 daemon + 新前端 → 无 reasoning/徽标、其余正常（可用注释掉后端新字段的本地构建验证，或以代码走查 + 单测的「缺字段不炸」用例佐证并注明方式）。

- [x] **Step 4: 写验证报告**（`openspec/changes/subagent-interaction-visibility/verification-report.md`）

结构：每条 spec 场景（Composer 复用 / 流式展示 / 限流徽标 / 边界条件六条）→ 验证方式（单测/手工）→ 结论（PASS/FAIL + 证据：测试名或手工步骤编号）。

- [x] **Step 5: Commit**

```bash
git add openspec/changes/subagent-interaction-visibility/verification-report.md
git commit -m "docs(subagent-interaction-visibility): end-to-end verification report"
```

archived-with: 2026-12-22-subagent-interaction-visibility
---

## 任务依赖与执行批次

- **批次 A（后端 reasoning，串行）：** Task 1 → Task 2
- **批次 B（后端限流，串行）：** Task 4 → Task 5 → Task 6 → Task 7
- **批次 C（前端）：** Task 3（依赖 Task 2 的字段契约）→ Task 8；Task 9 独立（仅依赖现状 API）；Task 10（依赖 Task 6 的事件契约）→ Task 11
- **收尾：** Task 12（依赖全部）
- A 与 B 互不依赖可并行；C 内 9 可与 3→8 并行；10→11 与 3→8 并行。

## Self-Review 记录

- **Spec 覆盖：** 决策 1（注册表精确路由 + RAII + 主 loop 注册）→ Task 4/5/6/7；决策 2（on_reasoning_delta / reasoning_delta 字段 / liveReasoning / markdown+折叠气泡 / 流式为主轮询兜底）→ Task 1/2/3/8；决策 3（App 路由 / targetCap 上移 / 移除面板 textarea / chips 不动 / 终态判活）→ Task 9。边界条件：多 subagent 并发（Task 4 注册表按 agent_id 精确路由 + Task 11 node 隔离测试）、SSE Lagged（Task 8 注释 + Task 11 sweep）、新旧 daemon/前端互操作（Task 2/3/6/10 的 serde 兼容与缺字段测试）、切 tab 累积（store 层无 tab 依赖，Task 3 语义保持）、终态发送判活（Task 9 toast 拦截）。tasks.md 18 项全部映射：1.1-1.4→T9，2.1→T1，2.2→T2(+T3 前端类型)，2.3→T2 Step1，2.4→T2/T6 Step4，3.1→T3，3.2→T8，3.3→T3/T8 Step1，4.1→T4+T5+T6，4.2→T6，4.3→T10+T11，4.4→T6(后端)+T11(前端)，5.1-5.3→T12。
- **类型一致性：** `on_reasoning_delta`（T1 trait/T2 observer）、`reasoning_delta`（T2 后端/T3 前端字段名 snake_case 一致）、`RateLimitInfo.retry_after_secs`（T6 Rust/T10 TS 一致）、`resolveComposerTarget` 返回 `{kind:"child",sessionId,cap}`（T9 定义与使用一致）、`useRateLimitStore.limited` key = `ev.node_id`（T10 写入/T11 读取一致，后端 node_id=agent_id 契约见 T6）。
- **已知实现期弹性点（非占位，均为编译器/走查指引的确定动作）：** T4 guard 的 Arc vs 引用形态；T5 `agent.name`/`failed.child_id` 的字符串化；T6 rate_limit() 采用无循环依赖的参数形态；T11 `text-warning` 类名走查。
