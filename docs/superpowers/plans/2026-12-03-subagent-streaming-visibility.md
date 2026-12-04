---
archived-with: 2026-12-04-subagent-streaming-visibility
status: final
---
# 子代理流式实时文字可见性 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**change:** subagent-streaming-visibility
**design-doc:** docs/superpowers/specs/2026-12-03-subagent-streaming-visibility-design.md
**base-ref:** 11426fee7c8912afc5ad750079acb471e77bed67

**Goal:** 子代理 LLM 请求切流式，正文增量经节流聚合实时推到 TUI 状态栏/聚焦视图与 Web，非流式回退不劣化，可配置关闭。

**Architecture:** `LoopHooks::emit`（子代理 `NullEventSink`）拦截 `ContentDelta` → `DeltaThrottle`（250ms/200字符纯函数节流）→ `RoundObserver::on_text_delta`（trait 新增默认空实现）→ `SubagentObserver` 发非终态 `SubagentProgress{text_delta}` → 既有 trace hub/SSE/WS 推送链。reasoning delta 与其余事件全部丢弃（白名单）。

**Tech Stack:** Rust（tokio/serde），无新依赖。Web：zustand store + React。

## Global Constraints

- 白名单硬约束：`NullEventSink::emit` 只处理 `RuntimeEvent::ContentDelta`（转 delta 通道）与 `StreamError`（既有 warn 日志）；`StreamDone`/`UsageUpdate`/`ReasoningDelta`/其余一律丢弃——`StreamDone` 透传会误触发宿主 `TurnDone`。
- reasoning 不转发：不加 `on_reasoning_delta`（YAGNI），hooks 处直接丢弃。
- 终态协议不变：终态 `text_snapshot` 投递、`result` 载荷语义不动；delta 事件 `text_snapshot: None`。
- 配置：`agent.subagent.streaming` serde 默认 `true`；false 时在装配点（`subagent_loop.rs` 构造 `RunLoopArgs` 处）覆写 `prefer_non_stream: true`，**不修改 `StreamStyle::subagent()` 常量**。
- SQLite transcript 不消费 delta；SSE/WS 端点零改动（delta 是普通 trace 事件字段）。
- 非流式路径无 `ContentDelta`，自然回退现状行为，无需专门 fallback 代码。
- 每个任务结束：`cargo test`（相关子集）通过 + git commit。

---

### Task 1: 配置开关 `agent.subagent.streaming`

**Files:**
- Modify: `src/config/agent.rs:210`（`SubagentLimits` 结构体）+ `:256`（`Default` impl）
- Modify: `src/config/tests.rs`（新增测试）
- Modify: `settings.json.template:27`（subagent 块）
- Modify: `README.md:166` / `README.zh.md:166`（配置表）

**Interfaces:**
- Produces: `SubagentLimits.streaming: bool`（serde default true）。后续任务经 `settings.agent.subagent.streaming` 读取。

- [x] **Step 1: 写失败测试**（`src/config/tests.rs`，加在 fallback_config_tests 模块附近）

```rust
#[test]
fn subagent_streaming_defaults_true_and_parses_false() {
    let s = Settings::default();
    assert!(s.agent.subagent.streaming);

    let raw = r#"{
      "agent": { "subagent": { "streaming": false } }
    }"#;
    let s: Settings = serde_json::from_str(raw).expect("parse streaming=false");
    assert!(!s.agent.subagent.streaming);
}
```

- [x] **Step 2: 跑测试确认失败**

Run: `cargo test --lib config::tests::subagent_streaming_defaults 2>&1 | tail -3`
Expected: FAIL（no field `streaming`）

- [x] **Step 3: 最小实现**（`src/config/agent.rs`）

`SubagentLimits` 加字段（放在 `timeout_secs` 后）：

```rust
    /// Stream subagent LLM requests (live text deltas). `false` restores the
    /// non-streaming whole-round request and round-boundary snapshots.
    #[serde(default = "default_true")]
    pub streaming: bool,
```

`Default for SubagentLimits` 加 `streaming: true,`。若 `default_true` 不存在，加：

```rust
fn default_true() -> bool {
    true
}
```

`settings.json.template` subagent 块加 `"streaming": true,`。

- [x] **Step 4: 跑测试确认通过**

Run: `cargo test --lib config::tests::subagent_streaming 2>&1 | tail -3`
Expected: PASS

- [x] **Step 5: README 中英文配置表**（`agent.subagent.max_concurrent` 行后各加一行）

```markdown
| `agent.subagent.streaming` | `true` | 子代理流式请求（实时文字增量）；false 回退非流式整轮 |
```
```markdown
| `agent.subagent.streaming` | `true` | Stream subagent LLM requests (live text deltas); false restores non-streaming whole-round requests |
```

- [x] **Step 6: 全量 config 测试 + 提交**

Run: `cargo test --lib config 2>&1 | tail -3`
Expected: PASS

```bash
git add src/config/agent.rs src/config/tests.rs settings.json.template README.md README.zh.md
git commit -m "feat(config): agent.subagent.streaming toggle (default on)"
```

---

### Task 2: `RoundObserver::on_text_delta` + `SubagentProgress.text_delta`

**Files:**
- Modify: `src/agent/runtime/ports.rs:120-127`（`RoundObserver` trait）
- Modify: `src/progress.rs:144`（`SubagentProgress` 加字段）
- Modify: `src/teams/subagent_loop.rs:785`（`SubagentObserver::emit` 签名）+ 所有 `observer.emit(...)` 调用点（~1317、~1386 及 completed/failed/timeout 路径）+ `SubagentObserver` impl 块（~888-1019）
- Modify: 全仓库所有 `SubagentProgress {` 构造点（grep `progress: SubagentProgress {`：`subagent_status_bar.rs:218`、`subagent_focus_view.rs:731`、`subagent_tree.rs` ×2、daemon、web 相关 Rust 侧测试等）

**Interfaces:**
- Produces: `RoundObserver::on_text_delta(&self, _text: &str) {}`（默认空）；`SubagentProgress.text_delta: Option<String>`（serde default）；`SubagentObserver::emit(status, round, current_tool, error_msg, messages, text_delta: Option<String>)`。

- [x] **Step 1: trait 加默认方法**（`ports.rs` `RoundObserver` 内、`on_usage` 前）

```rust
    /// Live assistant text delta, forwarded only by streaming subagent
    /// observers. Default no-op: existing implementers are unaffected.
    fn on_text_delta(&self, _text: &str) {}
```

- [x] **Step 2: `SubagentProgress` 加字段**（`src/progress.rs:124` `text_snapshot` 后）

```rust
    /// Live text delta chunk (throttled aggregation). `Some` only on
    /// non-terminal streaming progress events; terminal events carry the
    /// full `text_snapshot` instead.
    #[serde(default)]
    pub text_delta: Option<String>,
```

- [x] **Step 3: 修复所有构造点**（编译器驱动）

Run: `cargo check --all-targets 2>&1 | grep 'text_delta' | head -20`

对每个报错构造点补 `text_delta: None,`。预计位置：`src/teams/subagent_loop.rs`（SubagentObserver::emit 的 `SubagentProgress {`）、`src/tui/components/subagent_status_bar.rs:218`、`subagent_focus_view.rs:731`、`subagent_tree.rs` ×2、`src/daemon/`、`tests/` 下相关测试 fixture。

- [x] **Step 4: `SubagentObserver::emit` 加参数并透传**（`subagent_loop.rs:785`）

签名加尾参 `text_delta: Option<String>`，构造 `SubagentProgress` 时填 `text_delta`。所有既有调用点补 `None`（初始 Running ~1317、Cancelled ~1386、completed、failed、timeout 路径）。

- [x] **Step 5: 实现 `on_text_delta`**（`SubagentObserver` impl 块末尾，`on_usage` 附近）

```rust
    fn on_text_delta(&self, text: &str) {
        self.emit(
            SubagentStatus::Running,
            Some(self.current_round.load(Ordering::Relaxed)),
            None,
            None,
            Vec::new(),
            Some(text.to_string()),
        );
    }
```

注意：delta 事件 `messages` 传 `Vec::new()`（messages 全量随终态/轮次边界走，delta 事件保持小帧）。既有 `emit` 内部 messages 用途不变。

- [x] **Step 6: 编译 + 全量 lib 测试**

Run: `cargo test --lib 2>&1 | tail -3`
Expected: 全 PASS（既有测试不受影响——默认方法 + None 填充）

- [x] **Step 7: 提交**

```bash
git add -A
git commit -m "feat(runtime): RoundObserver::on_text_delta + SubagentProgress.text_delta"
```

---

### Task 3: `DeltaThrottle` 节流纯函数（TDD）

**Files:**
- Modify: `src/teams/subagent_loop.rs`（新增模块级 struct + 测试；放在 `NullEventSink` 附近 ~386 行）

**Interfaces:**
- Produces: `DeltaThrottle::new()`、`push(&mut self, delta: &str) -> Option<String>`、`flush(&mut self) -> Option<String>`；常量 `DELTA_FLUSH_INTERVAL_MS: u64 = 250`、`DELTA_FLUSH_CHARS: usize = 200`。Task 4 的 hooks 使用。

- [x] **Step 1: 写失败测试**（`subagent_loop.rs` 底部 `mod tests` 内）

```rust
    #[test]
    fn delta_throttle_flushes_on_char_threshold() {
        let mut t = DeltaThrottle::new();
        assert!(t.push(&"a".repeat(150)).is_none());
        let flushed = t.push(&"b".repeat(51));
        assert_eq!(flushed.map(|s| s.len()), Some(201));
        assert!(t.flush().is_none(), "buffer cleared after threshold flush");
    }

    #[test]
    fn delta_throttle_flushes_on_time_threshold() {
        let mut t = DeltaThrottle::new();
        t.last_flush -= std::time::Duration::from_millis(300);
        let flushed = t.push("hello");
        assert_eq!(flushed.as_deref(), Some("hello"));
    }

    #[test]
    fn delta_throttle_under_thresholds_buffers() {
        let mut t = DeltaThrottle::new();
        assert!(t.push("abc").is_none());
        assert!(t.flush().as_deref() == Some("abc"));
        assert!(t.flush().is_none());
    }

    #[test]
    fn delta_throttle_empty_flush_is_none() {
        let mut t = DeltaThrottle::new();
        assert!(t.flush().is_none());
    }
```

- [x] **Step 2: 跑测试确认失败**

Run: `cargo test --lib teams::subagent_loop::tests::delta_throttle 2>&1 | tail -3`
Expected: FAIL（`DeltaThrottle` not found）

- [x] **Step 3: 实现**（`NullEventSink` 上方）

```rust
/// Throttle window for live subagent text deltas: flush when either the
/// accumulated char count or the time since last flush crosses the
/// threshold. Keeps trace-hub broadcast frames small and bounded.
const DELTA_FLUSH_INTERVAL_MS: u64 = 250;
const DELTA_FLUSH_CHARS: usize = 200;

#[derive(Debug)]
struct DeltaThrottle {
    buffer: String,
    last_flush: std::time::Instant,
}

impl DeltaThrottle {
    fn new() -> Self {
        Self { buffer: String::new(), last_flush: std::time::Instant::now() }
    }

    /// Accumulate a delta; returns the aggregated text when a threshold fires.
    fn push(&mut self, delta: &str) -> Option<String> {
        self.buffer.push_str(delta);
        let chars_full = self.buffer.chars().count() >= DELTA_FLUSH_CHARS;
        let elapsed = self.last_flush.elapsed() >= std::time::Duration::from_millis(DELTA_FLUSH_INTERVAL_MS);
        if chars_full || elapsed {
            self.take_buffer()
        } else {
            None
        }
    }

    /// Force-drain remaining buffered text (round boundary / terminal).
    fn flush(&mut self) -> Option<String> {
        self.take_buffer()
    }

    fn take_buffer(&mut self) -> Option<String> {
        self.last_flush = std::time::Instant::now();
        if self.buffer.is_empty() { None } else { Some(std::mem::take(&mut self.buffer)) }
    }
}
```

- [x] **Step 4: 跑测试确认通过**

Run: `cargo test --lib teams::subagent_loop::tests::delta_throttle 2>&1 | tail -3`
Expected: 4 PASS

- [x] **Step 5: 提交**

```bash
git add src/teams/subagent_loop.rs
git commit -m "feat(teams): DeltaThrottle pure-function aggregation for live deltas"
```

---

### Task 4: hooks 白名单桥接（方案 A 核心）

**Files:**
- Modify: `src/teams/subagent_loop.rs:386-395`（`NullEventSink`）+ `:1277`（装配）+ `:1355`（hooks 构造）

**Interfaces:**
- Produces: `NullEventSink { observer, throttle }`（原 unit struct 改为带字段）；流式开启时装配为 `NullEventSink::streaming(Arc<dyn RoundObserver>)`，否则保持 `NullEventSink`（丢弃一切）。`StreamStyle` 按配置覆写。

- [x] **Step 1: 写失败测试**（`mod tests`）

```rust
    #[test]
    fn null_event_sink_whitelist_content_delta_and_stream_error_only() {
        // StreamDone must NOT be forwarded (would mis-trigger TurnDone);
        // ReasoningDelta must NOT be forwarded (text-only policy).
        let forwarded = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let sink = NullEventSink::for_test(forwarded.clone());
        sink.emit(RuntimeEvent::StreamDone { finish_reason: "stop".into() });
        sink.emit(RuntimeEvent::ReasoningDelta("thinking".into()));
        sink.emit(RuntimeEvent::UsageUpdate {
            prompt_tokens: 1, cached_tokens: None, completion_tokens: 1, total_tokens: 2,
        });
        assert!(forwarded.borrow().is_empty(), "non-whitelisted events must be dropped");
        // Force time threshold so the delta flushes.
        sink.emit(RuntimeEvent::ContentDelta("hello ".into()));
        std::thread::sleep(std::time::Duration::from_millis(260));
        sink.emit(RuntimeEvent::ContentDelta("world".into()));
        assert_eq!(forwarded.borrow().join(""), "hello world");
    }
```

（`for_test` 是 `#[cfg(test)]` 构造器，接受 `Rc<RefCell<Vec<String>>>` 收集转发文本，绕过 Arc/RoundObserver 的异步复杂度。）

- [x] **Step 2: 跑测试确认失败**

Run: `cargo test --lib null_event_sink_whitelist 2>&1 | tail -3`
Expected: FAIL（`for_test` not found）

- [x] **Step 3: 实现**

`NullEventSink` 改造：

```rust
struct NullEventSink {
    /// Live-delta forwarding target (`Some` only when subagent streaming is
    /// enabled). `None` = legacy non-streaming behavior: drop everything.
    observer: Option<std::sync::Weak<dyn RoundObserver>>,
    throttle: std::sync::Mutex<DeltaThrottle>,
}

impl NullEventSink {
    fn streaming(observer: std::sync::Arc<dyn RoundObserver>) -> Self {
        Self { observer: Some(std::sync::Arc::downgrade(&observer)), throttle: std::sync::Mutex::new(DeltaThrottle::new()) }
    }

    /// Flush any pending buffered delta (round boundary / terminal).
    fn flush_pending(&self) {
        if let Some(text) = self.throttle.lock().expect("lock poisoned: delta throttle").flush() {
            self.forward(&text);
        }
    }

    fn forward(&self, text: &str) {
        if let Some(obs) = self.observer.as_ref().and_then(|w| w.upgrade()) {
            obs.on_text_delta(text);
        }
    }
}

impl EventSink for NullEventSink {
    fn emit(&self, event: RuntimeEvent) {
        // Whitelist: content deltas -> throttled live forwarding; stream
        // errors -> warn log. Everything else (StreamDone, UsageUpdate,
        // ReasoningDelta, ...) is dropped: forwarding StreamDone would
        // mis-trigger the host's TurnDone; reasoning is intentionally not
        // forwarded (text-only policy).
        match event {
            RuntimeEvent::StreamError(msg) => {
                tracing::warn!(error = %msg, "Subagent stream/runtime error");
            }
            RuntimeEvent::ContentDelta(delta) => {
                if let Some(text) = self.throttle
                    .lock()
                    .expect("lock poisoned: delta throttle")
                    .push(&delta)
                {
                    self.forward(&text);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
impl NullEventSink {
    fn for_test(collector: std::rc::Rc<std::cell::RefCell<Vec<String>>>) -> Self {
        // Test-only: forward via a shared collector instead of Arc observer.
        // Implemented as a custom RoundObserver shim stored in `observer`.
        Self::streaming(std::sync::Arc::new(TestObserver(collector)))
    }
}
```

测试 shim（`mod tests` 内）：

```rust
    struct TestObserver(std::rc::Rc<std::cell::RefCell<Vec<String>>>);
    impl crate::agent::runtime::ports::RoundObserver for TestObserver {
        fn on_text_delta(&self, text: &str) {
            self.0.borrow_mut().push(text.to_string());
        }
    }
```

（若 `Arc<dyn RoundObserver>` 要求 `Send+Sync` 而 `Rc` 不满足：`for_test` 改为直接构造 `NullEventSink { observer: None, throttle }` 并在 `forward` 上拆一个 `#[cfg(test)]` 可注入钩子——按编译器反馈调整，保持白名单断言不变。）

- [x] **Step 4: 装配点接线**（`run_subagent_loop_with_permissions` 内，~1277 与 ~1347）

```rust
    // ~1277 替换 `let events = NullEventSink;`
    let streaming_enabled = settings.agent.subagent.streaming;
    let observer_arc = std::sync::Arc::new(observer); // observer 移入 Arc
    let events = if streaming_enabled {
        NullEventSink::streaming(observer_arc.clone())
    } else {
        NullEventSink { observer: None, throttle: std::sync::Mutex::new(DeltaThrottle::new()) }
    };
```

hooks 里 `observer: Some(&observer)` 改为 `observer: Some(observer_arc.as_ref())`（`RunLoopArgs` 里 `hooks` 与 `events` 同轮借用，注意生命周期：`events` 持 Weak 不参与借用检查）。`observer.emit(...)` 调用点改为 `observer_arc.emit(...)`（Arc<dyn RoundObserver> 也实现 RoundObserver，需 `impl RoundObserver for Arc<dyn RoundObserver>` 或直接 `(*observer_arc).emit(...)`——按编译器反馈选简单路径）。

**轮次边界 flush**：`on_round_start` / `on_tool_start` 在 observer 内无法触达 events（反向依赖）。改为在 `SubagentObserver` 的 `emit()` 里不处理（delta flush 只由 hooks 的下一轮 ContentDelta 或非流式路径自然处理）；轮次结束时的残余文本会在下一轮首个 delta 或终态 `text_snapshot` 中收口——**接受此取舍**（残余延迟可见 ≤ 一轮间隔），不为此引入 events→observer 反向引用。

流式关闭时：`events` 全丢弃 = 现行为；`stream_style` 覆写：

```rust
        // ~1354
        let mut stream_style = StreamStyle::subagent();
        if !streaming_enabled {
            stream_style.prefer_non_stream = true;
        }
```

- [x] **Step 5: 跑白名单测试 + 全量**

Run: `cargo test --lib null_event_sink_whitelist delta_throttle 2>&1 | tail -4 && cargo test --lib 2>&1 | tail -3`
Expected: 白名单 PASS + 全量 PASS（含既有 `subagent_runtime_inherits_stream_resilience_settings`）

- [x] **Step 6: 提交**

```bash
git add src/teams/subagent_loop.rs
git commit -m "feat(teams): bridge streaming ContentDelta to observer via throttled whitelist"
```

---

### Task 5: `TraceSink` delta 载荷 + web 类型

**Files:**
- Modify: `src/teams/trace_sink.rs:80`（`TraceEvent` 加字段）+ `:144`（`from_progress` 映射）
- Modify: `web/src/api/types.ts:252`（`TraceEvent` 加 `text_delta?`）
- Modify: `src/teams/trace_sink.rs` 测试（~597 附近既有 from_progress 测试扩展）

**Interfaces:**
- Produces: `TraceEvent.text_delta: Option<String>`（`#[serde(default, skip_serializing_if = "Option::is_none")]`，与 `result` 同款）；web `text_delta?: string | null`。

- [x] **Step 1: 写失败测试**（trace_sink tests 模块）

```rust
    #[tokio::test]
    async fn from_progress_carries_text_delta_on_non_terminal() {
        let mut p = make_progress(); // 既有 fixture（~568）
        p.text_delta = Some("live chunk".into());
        p.text_snapshot = None;
        let ev = TraceEvent::from_progress(&p, "sess-1");
        assert_eq!(ev.text_delta.as_deref(), Some("live chunk"));
        assert_eq!(ev.result, None, "non-terminal must not carry result");
    }
```

- [x] **Step 2: 跑失败**

Run: `cargo test --lib trace_sink::tests::from_progress_carries_text_delta 2>&1 | tail -3`
Expected: FAIL（no field `text_delta`）

- [x] **Step 3: 实现**

`TraceEvent` 加（`result` 字段后）：

```rust
    /// Non-terminal live text delta (throttled). `None` on terminal events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_delta: Option<String>,
```

`from_progress` 构造里加 `text_delta: if p.status.is_terminal() { None } else { p.text_delta.clone() },`。

web `types.ts:252` `result` 后加：

```typescript
  /** Non-terminal live text delta (throttled streaming chunk). */
  text_delta?: string | null;
```

- [x] **Step 4: 跑通过 + web 构建**

Run: `cargo test --lib trace_sink 2>&1 | tail -3 && (cd web && npm run build 2>&1 | tail -3)`
Expected: PASS + build OK

- [x] **Step 5: 提交**

```bash
git add src/teams/trace_sink.rs web/src/api/types.ts
git commit -m "feat(trace): text_delta payload on non-terminal trace events"
```

---

### Task 6: TUI 状态栏摘要 + 聚焦视图实时流

**Files:**
- Modify: `src/tui/components/subagent_status_bar.rs:97`（detail 渲染处）
- Modify: `src/tui/components/subagent_focus_view.rs`（live text 区域）
- Modify: `src/tui/` 下持有 `SubagentNode.progress` 的同步处（`grep -rn 'text_delta' src/tui/` 编译器驱动）

**Interfaces:**
- Consumes: `SubagentProgress.text_delta`（Task 2）。
- Produces: 状态栏 detail 显示 `…{末尾80字符}`；聚焦视图 delta append 到 live text buffer，终态以 `text_snapshot` 收口。

- [x] **Step 1: 状态栏摘要**（`subagent_status_bar.rs:97` detail match 处）

```rust
        // Live text summary: trailing ~80 chars of the latest streamed delta,
        // ellipsis-prefixed; updated in place as deltas arrive.
        let live_summary = node.progress.text_delta.as_ref().map(|d| {
            const TAIL: usize = 80;
            let tail: String = d.chars().rev().take(TAIL).collect::<Vec<_>>().into_iter().rev().collect();
            format!("…{}", tail)
        });
```

detail 渲染行拼接 `live_summary`（在 `current_tool` 摘要后追加，空则跳过——具体格式对齐该文件既有渲染风格）。

- [x] **Step 2: 聚焦视图**：找到该组件渲染 `text_snapshot` 的位置，新增 live 流渲染：节点状态非终态且 `text_delta` 存在时，在快照区域上方渲染 delta 流（组件持有 `Vec<String>` per node_id 累积 buffer，收到 delta push，终态事件到达时清空 buffer 只显示 `text_snapshot`）。buffer 生命周期挂在组件状态（与该文件既有 per-node 状态同款管理）。

- [x] **Step 3: 手动验证**：`cargo run`（TUI）派发一个 task 子代理，观察状态栏摘要与聚焦视图文字滚动。无头环境则跳过手动，依赖 Task 8 集成测试。

- [x] **Step 4: 全量 TUI 测试 + 提交**

Run: `cargo test --lib tui 2>&1 | tail -3`
Expected: PASS（fixture 构造点补 `text_delta: None` 已在 Task 2 完成）

```bash
git add src/tui/
git commit -m "feat(tui): live delta summary in status bar + full stream in focus view"
```

---

### Task 7: Web 折叠+展开渲染

**Files:**
- Modify: `web/src/state/subagentTraceStore.ts`（node 加 live buffer）
- Modify: `web/src/features/panels/SubagentDetailPanel.tsx`（渲染）
- Modify: `web/src/state/subagentTraceStore.test.ts`（若有；无则新建）

**Interfaces:**
- Consumes: `TraceEvent.text_delta`（Task 5）。
- Produces: `SubagentNode.liveText: string`（delta 累积，终态被 `resultText` 收口）；`expanded: Set<string>` 纯 UI state。

- [x] **Step 1: store 扩展**（`subagentTraceStore.ts`）

`SubagentNode` 加：

```typescript
  /** Accumulated live text deltas (non-terminal streaming). Replaced by
   *  `resultText` when the terminal event arrives (single source of truth). */
  liveText: string;
```

`upsertFromEvent` 里：

```typescript
      liveText: ev.text_delta
        ? (existing?.liveText ?? "") + ev.text_delta
        : (existing?.liveText ?? ""),
      // terminal event: resultText wins, liveText cleared
```

终态（`ev.status` 为 completed/failed/cancelled）时 `liveText: ""` 且 `resultText: ev.result ?? null`。注意现有实现整体替换 node 对象——需改为读 `state.nodes.get(ev.node_id)` 的 `liveText` 增量合并。

- [x] **Step 2: 折叠+展开**（`SubagentDetailPanel.tsx`）

组件内 `const [expanded, setExpanded] = useState(false)`；渲染逻辑：非终态且 `liveText` 非空 → 默认显示末尾 ~6 行（按 `\n` 分割取尾），`expanded` 时全量 + 自动滚动到底；终态 → 只显示 `resultText`。展开按钮文案："展开完整流" / "收起"。

- [x] **Step 3: 测试**（仿 `SubagentDetailPanel.test.tsx` 既有 fixture 风格）

```typescript
  it("appends text_delta to liveText and collapses on terminal", () => {
    // upsert non-terminal event with text_delta "a" then "b" -> liveText "ab"
    // upsert terminal event with result "final" -> liveText "", resultText "final"
  });

  it("shows trailing lines collapsed by default and expands on click", () => {
    // render with long liveText (>6 lines) -> collapsed view; click expand -> full text
  });
```

- [x] **Step 4: 跑 web 测试 + 提交**

Run: `cd web && npm test -- --run 2>&1 | tail -5`
Expected: PASS

```bash
git add web/src/state/subagentTraceStore.ts web/src/features/panels/SubagentDetailPanel.tsx web/src/state/*.test.ts*
git commit -m "feat(web): live delta stream with collapse/expand in subagent detail"
```

---

### Task 8: 集成验证（WS push delta 场景）

**Files:**
- Modify: `tests/integration/daemon_ws_push.rs`（扩展既有 trace 推送测试）

- [x] **Step 1: 扩展测试**：在既有 trace push 测试旁新增场景——构造带 `text_delta` 的 `SubagentProgress`（非终态）→ 断言 WS 帧携带 `text_delta` 字段且脱敏后透传；终态事件不带 `text_delta`。fixture 复用该文件既有进度构造模式。

- [x] **Step 2: 跑集成测试**

Run: `cargo test --test integration daemon_ws_push 2>&1 | tail -3`
Expected: PASS

- [x] **Step 3: 提交**

```bash
git add tests/integration/daemon_ws_push.rs
git commit -m "test(integration): ws push carries live text_delta frames"
```

---

### Task 9: 端到端验证 + tasks.md 勾选 + README 容量公式

**Files:**
- Modify: `openspec/changes/subagent-streaming-visibility/tasks.md`（勾选）
- Modify: `README.md` / `README.zh.md`（并发闸容量说明，若 Task 1 未覆盖）

- [x] **Step 1: 全量验证**

Run: `cargo test 2>&1 | grep -E '^test result' | awk '{p+=$4; f+=$6} END {print "passed:",p," failed:",f}' && (cd web && npm run build 2>&1 | tail -2)`
Expected: failed: 0；web build OK

- [x] **Step 2: spec 场景核对**：逐条对照 `openspec/changes/subagent-streaming-visibility/specs/` 三个 spec 的 Scenario，确认实现覆盖（流式默认、并发闸计费、实时转发、终态快照、脱敏、非流式回退、配置关闭、reasoning 不转发、状态栏摘要、WS 等价）。

- [x] **Step 3: tasks.md 全部勾选 + 提交**

```bash
git add openspec/changes/subagent-streaming-visibility/tasks.md README.md README.zh.md
git commit -m "chore(openspec): tick subagent-streaming-visibility tasks (build complete)"
```
