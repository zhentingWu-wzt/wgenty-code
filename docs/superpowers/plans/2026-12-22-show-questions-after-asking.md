---
change: show-questions-after-asking
design-doc: docs/superpowers/specs/2026-12-22-show-questions-after-asking-design.md
base-ref: 49d2b3b1317ed5b8b0ca8c1436749f66a039e868
archived-with: 2026-12-22-show-questions-after-asking
---

# Web 端提问问答卡片与参数容错 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 `ask_user_question` 在 web 聊天流中渲染完整问答卡片（问题 + 选项 → 答案回填，回放可见），并对 `QuestionPayload::from_args` 补齐参数容错（snake_case / 默认文案）。

**Architecture:** 服务端 loop 在两处 `dispatch_ask` 点（主路径 ~:1006 与 all_task 并行路径 ~:827）前后发射标准 `RuntimeEvent::ToolStart/ToolResult`，与普通工具同管道；web sessionRunner 的通用 `tool_start/tool_result` 分支零改动即获得 pendingTools 配对、历史落盘、回放加载；前端仅新增 `ToolCallCard` 的 ask 专属展开区组件。弹窗（QuestionModal）与卡片双通道同源（同一份 args/payload），职责分离：卡片管展示，弹窗管交互。

**Tech Stack:** Rust (Tokio, serde), Vitest + React Testing Library, 现有 sessionRunner/sessionStore/ChatView 管道。

**Design Doc:** `docs/superpowers/specs/2026-12-22-show-questions-after-asking-design.md`（已确认方案，决策 D1-D5）

**任务边界（openspec）:** `openspec/changes/show-questions-after-asking/tasks.md`（16 任务，5 组）

## Global Constraints

- 设计文档 D3：`question` 缺失/非字符串 → 默认文案 `Choose an option:`（协议层英文常量，前端展示文案由 i18n 层负责）；`multi_select` 接受 `multiSelect`（camelCase 优先）或 `multi_select`（snake_case 回退）；选项缺 `label` 保持 `filter_map` 丢弃（与 TUI adapters.rs:607 一致）。
- 设计文档 D1/D2：不新增 SessionEventKind，不改 QuestionModal，不改 resolve HTTP 协议；卡片只读展示，作答仍走弹窗（范围控制，见设计文档 Non-Goals）。
- `dispatch_ask` 返回的答案字符串原样作为 `ToolResult.content`（answer JSON），不做二次包装。
- TUI 兼容：loop 新发的 ToolStart/ToolResult 经 `TuiEventSink`（adapters.rs:138-149）映射为 `AppEvent::ToolStart/ToolResult`，TUI 侧只多一行工具描述卡（`tool_collapsed: true` 默认折叠，event.rs:214-231），QuestionPopup 由独立的 `AppEvent::QuestionAsked` 驱动（adapters.rs:625），不产生双重交互阻塞——设计文档 D1 已确认此路径。
- run 取消（waiter dropped）：现有 Err 分支返回 `{"selected":[],"text":""}`（interaction_bridge.rs:151），卡片显示「未回答」。
- 旧 daemon + 新 web：空 question 降级显示（非崩溃）；新 daemon 必然非空。
- 验证命令：后端 `cargo test`（按模块过滤），前端在 `web/` 目录 `npm test`（vitest run）。
- 提交信息与文档使用中文；TDD：每步先写失败测试。

archived-with: 2026-12-22-show-questions-after-asking
---

## File Structure（总体文件职责）

| 文件 | 改动 | 职责 |
|---|---|---|
| `src/daemon/interaction_bridge.rs` | 修改 | `from_args` 容错（group 1） |
| `src/agent/runtime/loop_.rs` | 修改 | 两处 dispatch 点事件发射 + all_task parse_err 补齐（group 2） |
| `src/agent/runtime/loop_tests.rs` | 修改 | loop 事件发射单测（group 2） |
| `web/src/features/chat/QuestionToolSection.tsx` | 新建 | ask 专属展开区组件（问题 + 选项 + 答案回填）（group 3） |
| `web/src/features/chat/ToolCallCard.tsx` | 修改 | ask 卡片挂接展开区（group 3） |
| `web/src/features/chat/QuestionToolSection.test.tsx` | 新建 | 展开区渲染测试（group 3） |
| `web/src/agent/sessionRunner.test.ts` | 修改 | ask 配对测试（group 3） |
| `web/src/agent/sessionLoad.test.ts` | 修改 | 回放重建测试（group 4） |
| `docs/superpowers/reports/2026-12-22-show-questions-after-asking-verify.md` | 新建 | 验证报告（group 5） |

archived-with: 2026-12-22-show-questions-after-asking
---

### Task 1: `from_args` 容错（multiSelect snake_case 回退）

**Files:**
- Modify: `src/daemon/interaction_bridge.rs:40-79`（`QuestionPayload::from_args`）
- Test: `src/daemon/interaction_bridge.rs`（文件内 `mod tests`，:204 起）

**Interfaces:**
- Consumes: `args: &serde_json::Value`（工具入参）、`session_id: &str`。
- Produces: `QuestionPayload { request_id, session_id, question: String（非空）, options: Vec<QuestionOption>, multi_select: bool }`——签名不变，仅行为容错；后续 Task 3/4 依赖「question 恒非空、multi_select 认双拼写」这一契约。

- [x] **Step 1: 写失败测试（multi_select snake_case + question 缺失回退）**

在 `src/daemon/interaction_bridge.rs` 的 `mod tests` 内追加（放在 `fn sample` 之后）：

```rust
    #[test]
    fn from_args_accepts_snake_case_multi_select() {
        let args = serde_json::json!({
            "question": "Which framework?",
            "options": [{"label": "React", "description": ""}],
            "multi_select": true
        });
        let p = QuestionPayload::from_args(&args, "s1");
        assert!(p.multi_select, "snake_case multi_select must activate multi-select");
        assert_eq!(p.question, "Which framework?");
        assert_eq!(p.options.len(), 1);
    }

    #[test]
    fn from_args_missing_question_falls_back_to_default() {
        let args = serde_json::json!({"options": []});
        let p = QuestionPayload::from_args(&args, "s1");
        assert_eq!(p.question, "Choose an option:");
    }

    #[test]
    fn from_args_non_string_question_falls_back_to_default() {
        let args = serde_json::json!({"question": 42, "options": []});
        let p = QuestionPayload::from_args(&args, "s1");
        assert_eq!(p.question, "Choose an option:");
    }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib daemon::interaction_bridge::tests::from_args -- --nocapture`
Expected: FAIL —— `from_args_accepts_snake_case_multi_select` 断言 `multi_select == true` 失败（当前只认 camelCase）；两个 question 回退测试断言 `question == "Choose an option:"` 失败（当前为 `""`）。

- [x] **Step 3: 最小实现**

修改 `from_args`（interaction_bridge.rs:40-49 两处取值）。同时在该文件顶部（`use` 区之后）加常量：

```rust
/// Protocol-level fallback when the tool args carry no usable `question`
/// string. Matches the TUI adapter (src/tui/agent/adapters.rs:600). The
/// payload is a protocol layer — presentation-layer i18n stays client-side.
pub const DEFAULT_QUESTION: &str = "Choose an option:";
```

`from_args` 内替换：

```rust
        let question = args
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_QUESTION)
            .to_string();
        // Schema declares `multiSelect` (camelCase); accept `multi_select`
        // (snake_case) as a robustness fallback for models that emit it —
        // mirrors TuiInteractionPort (src/tui/agent/adapters.rs:620).
        let multi_select = args
            .get("multiSelect")
            .and_then(|v| v.as_bool())
            .or_else(|| args.get("multi_select").and_then(|v| v.as_bool()))
            .unwrap_or(false);
```

注意：`unwrap_or(DEFAULT_QUESTION)` 借助 deref 把 `&str` 转成 `&str`（`as_str()` 返回 `Option<&str>`，`DEFAULT_QUESTION` 是 `&'static str`，类型一致，可直接 `unwrap_or`）。

- [x] **Step 4: 运行确认通过**

Run: `cargo test --lib daemon::interaction_bridge -- --nocapture`
Expected: PASS（新旧全部，含 `request_blocks_until_resolved` 等既有测试）。

- [x] **Step 5: 提交**

```bash
git add src/daemon/interaction_bridge.rs
git commit -m "feat(daemon): from_args 容错 multi_select snake_case 回退与 question 默认文案"
```

archived-with: 2026-12-22-show-questions-after-asking
---

### Task 2: `from_args` 容错（选项 label 丢弃 + 全损兜底）

**Files:**
- Modify: `src/daemon/interaction_bridge.rs`（`from_args` options 段，:50-71——本任务预期零代码改动，仅测试固化行为）
- Test: `src/daemon/interaction_bridge.rs`（`mod tests`）

**Interfaces:**
- Consumes: Task 1 的 `DEFAULT_QUESTION` 常量与容错后的 `from_args`。
- Produces: 行为契约「缺 label 选项被跳过；全损时 options 为空但 question 仍非空」——设计文档「全损时仍有问题文本 + Other 输入兜底」的服务端保证。

- [x] **Step 1: 写测试（现状应直接通过——固化契约）**

```rust
    #[test]
    fn from_args_skips_options_missing_label() {
        let args = serde_json::json!({
            "question": "Pick one",
            "options": [
                {"description": "no label"},
                {"label": "A", "description": "ok"}
            ]
        });
        let p = QuestionPayload::from_args(&args, "s1");
        assert_eq!(p.options.len(), 1);
        assert_eq!(p.options[0].label, "A");
    }

    #[test]
    fn from_args_all_broken_options_keeps_question_nonempty() {
        let args = serde_json::json!({
            "options": [{"description": "x"}, {"description": "y"}]
        });
        let p = QuestionPayload::from_args(&args, "s1");
        assert!(p.options.is_empty());
        assert_eq!(p.question, "Choose an option:", "question must stay readable (Task 1 default) when the model emitted no question");
    }
```

- [x] **Step 2: 运行（预期直接 PASS；若 FAIL 说明 Task 1 实现有误，先修）**

Run: `cargo test --lib daemon::interaction_bridge::tests::from_args -- --nocapture`
Expected: PASS。若 `all_broken_options_keeps_question_nonempty` 失败，回 Task 1 检查 `DEFAULT_QUESTION` 接线。

- [x] **Step 3: 提交**

```bash
git add src/daemon/interaction_bridge.rs
git commit -m "test(daemon): 固化 from_args 选项缺 label 丢弃与全损兜底契约"
```

archived-with: 2026-12-22-show-questions-after-asking
---

### Task 3: 主路径 dispatch 发射 ToolStart/ToolResult

**Files:**
- Modify: `src/agent/runtime/loop_.rs:1005-1010`（主路径 `match tc.function.name.as_str()` 的 `ask_user_question` 分支）
- Test: `src/agent/runtime/loop_tests.rs`（文件末尾追加）

**Interfaces:**
- Consumes: `events: &dyn EventSink`、`history: &dyn HistoryStore`（RunLoopArgs 已有）；`dispatch_ask(hooks.interaction, &args) -> String`（loop_.rs:1509）。
- Produces: 主路径行为契约——`ask_user_question` dispatch 前后各发一个 `RuntimeEvent::ToolStart { name: "ask_user_question", args }` / `RuntimeEvent::ToolResult { name, args, content, metadata: None }`（content = 答案 JSON 字符串），`history.push(ChatMessage::tool(&tc.id, content))` 不变。Task 5（前端）依赖该事件流经 `DaemonEventSink`（run_loop.rs:279-295）自动转 `SessionEventKind::ToolStart/ToolResult`。

- [x] **Step 1: 写失败测试（成对事件 + headless 降级路径）**

在 `loop_tests.rs` 末尾追加。测试用既有 `ScriptedLlm`/`MockToolPort`/`VecSink`/`MutexHistoryStore` 桩（见文件头 mocks 区），`LoopHooks::default()` 的 `interaction` 为 `None` → `dispatch_ask` 走 headless 降级（loop_.rs:1515-1527 返回 takeover guidance JSON），正好验证无前端时事件仍成对且不挂起：

```rust
#[tokio::test]
async fn ask_user_question_main_path_emits_paired_tool_events() {
    // Headless (no InteractionPort): dispatch_ask answers with the takeover
    // guidance JSON. The loop must still emit paired ToolStart/ToolResult so
    // thin clients render the card (design D1).
    let llm = ScriptedLlm::new(vec![
        tool_call_response(
            "q1",
            "ask_user_question",
            r#"{"question":"Which?","options":[{"label":"A","description":"a"}]}"#,
        ),
        text_response("done"),
    ]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let _ = run(
        &llm,
        &tools,
        &events,
        &history,
        &default_config(),
        &mut state,
    )
    .await
    .unwrap();

    let snap = events.snapshot();
    let starts = snap.iter().filter(|s| *s == "tool_start:ask_user_question").count();
    let results = snap.iter().filter(|s| *s == "tool_result:ask_user_question").count();
    assert_eq!(starts, 1, "one ToolStart: {snap:?}");
    assert_eq!(results, 1, "one ToolResult: {snap:?}");
    // Pairing order: start strictly before result.
    let s = snap.iter().position(|s| s == "tool_start:ask_user_question").unwrap();
    let r = snap.iter().position(|s| s == "tool_result:ask_user_question").unwrap();
    assert!(s < r, "ToolStart before ToolResult: {snap:?}");
    // The answer is still pushed into history (unchanged behavior).
    let final_history = history.get().await;
    assert!(final_history.iter().any(|m| m.role == "tool"
        && m.content.as_deref().is_some_and(|c| c.contains("not available"))));
}
```

（VecSink.snapshot 的 `tool_start:{name}` / `tool_result:{name}` 格式见 loop_tests.rs:187-188；headless 降级 JSON 含 `"not available"`，见 loop_.rs:1523。）

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib agent::runtime::loop_tests::ask_user_question_main_path -- --nocapture`
Expected: FAIL —— `starts == 0`（当前主路径不发射任何事件）。

- [x] **Step 3: 最小实现**

修改 `loop_.rs:1005-1010` 的主路径分支：

```rust
                        "ask_user_question" => {
                            events.emit(RuntimeEvent::ToolStart {
                                name: "ask_user_question".to_string(),
                                args: args.clone(),
                            });
                            let content = dispatch_ask(hooks.interaction, &args).await;
                            events.emit(RuntimeEvent::ToolResult {
                                name: "ask_user_question".to_string(),
                                args: args.clone(),
                                content: content.clone(),
                                metadata: None,
                            });
                            history.push(ChatMessage::tool(&tc.id, content)).await;
                            continue;
                        }
```

（对照同文件 `all_task` 分支内 task 工具的既有发射模式 :880-883 / :871-876；`args` 变量在该 match 前已由 `parse_tool_args_lenient` 解出，:942。）

- [x] **Step 4: 运行确认通过**

Run: `cargo test --lib agent::runtime::loop_tests -- --nocapture`
Expected: PASS（全部 loop 测试，无回归）。

- [x] **Step 5: 提交**

```bash
git add src/agent/runtime/loop_.rs src/agent/runtime/loop_tests.rs
git commit -m "feat(loop): 主路径 ask_user_question dispatch 发射成对 ToolStart/ToolResult"
```

archived-with: 2026-12-22-show-questions-after-asking
---

### Task 4: all_task 并行路径事件发射 + parse_err 补齐

**Files:**
- Modify: `src/agent/runtime/loop_.rs:826-832`（all_task 分支的 `ask_user_question` 分支）
- Test: `src/agent/runtime/loop_tests.rs`（追加）

**Interfaces:**
- Consumes: Task 3 的行为契约（同名事件、同 content 语义）。
- Produces: all_task 路径同样成对发射；且坏 JSON 时发错误 `ToolResult` + `continue`（不进 `from_args`），错误 content 格式对齐主路径 :988-1002（`Error: tool call arguments are invalid JSON ...` 前缀 + parse_error_guidance）。

- [x] **Step 1: 写失败测试（all_task 路径成对发射）**

all_task 触发条件（loop_.rs:805-821）：`stream_style.allow_parallel_tasks`（`StreamStyle::default()` 即 true）+ 全部 tool_calls ∈ {task, ask_user_question, update_plan, compact} + 至少 >1 个 `task`。用既有 `run()` helper 不行（它固定 `StreamStyle::subagent()`，:286），需内联构造：

```rust
#[tokio::test]
async fn ask_user_question_all_task_path_emits_paired_tool_events() {
    // all_task batch: one ask + two task calls (see loop_.rs:805-821 gating).
    let llm = ScriptedLlm::new(vec![
        ChatCompletion {
            message: ChatMessage {
                role: "assistant".to_string(),
                content: None,
                reasoning_content: None,
                tool_calls: Some(vec![
                    ToolCall {
                        id: "t1".to_string(),
                        r#type: "function".to_string(),
                        function: ToolCallFunction {
                            name: "task".to_string(),
                            arguments: r#"{"description":"a"}"#.to_string(),
                        },
                    },
                    ToolCall {
                        id: "t2".to_string(),
                        r#type: "function".to_string(),
                        function: ToolCallFunction {
                            name: "task".to_string(),
                            arguments: r#"{"description":"b"}"#.to_string(),
                        },
                    },
                    ToolCall {
                        id: "q1".to_string(),
                        r#type: "function".to_string(),
                        function: ToolCallFunction {
                            name: "ask_user_question".to_string(),
                            arguments: r#"{"question":"Which?","options":[]}"#.to_string(),
                        },
                    },
                ]),
                tool_call_id: None,
            },
            finish_reason: "tool_calls".to_string(),
            usage: None,
            usage_recorded: false,
        },
        text_response("done"),
    ]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    let _ = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::default(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await
    .unwrap();

    let snap = events.snapshot();
    assert_eq!(
        snap.iter().filter(|s| *s == "tool_start:ask_user_question").count(),
        1,
        "one ToolStart on the all_task path: {snap:?}"
    );
    assert_eq!(
        snap.iter().filter(|s| *s == "tool_result:ask_user_question").count(),
        1,
        "one ToolResult on the all_task path: {snap:?}"
    );
}
```

（注意：`task` 工具在 MockToolPort 无注册结果时按 registry 语义返回错误也无妨——本测试只断言 ask 的成对事件。）

- [x] **Step 2: 写失败测试（all_task 坏 JSON 不挂起）**

```rust
#[tokio::test]
async fn ask_user_question_all_task_bad_json_errors_without_hanging() {
    // ask with irrecoverable garbage JSON: the all_task path must emit an
    // error ToolResult and continue — NOT feed from_args (design risk #4).
    let llm = ScriptedLlm::new(vec![
        ChatCompletion {
            message: ChatMessage {
                role: "assistant".to_string(),
                content: None,
                reasoning_content: None,
                tool_calls: Some(vec![
                    ToolCall {
                        id: "t1".to_string(),
                        r#type: "function".to_string(),
                        function: ToolCallFunction {
                            name: "task".to_string(),
                            arguments: r#"{"description":"a"}"#.to_string(),
                        },
                    },
                    ToolCall {
                        id: "t2".to_string(),
                        r#type: "function".to_string(),
                        function: ToolCallFunction {
                            name: "task".to_string(),
                            arguments: r#"{"description":"b"}"#.to_string(),
                        },
                    },
                    ToolCall {
                        id: "q1".to_string(),
                        r#type: "function".to_string(),
                        function: ToolCallFunction {
                            name: "ask_user_question".to_string(),
                            arguments: r#"{not json"#.to_string(),
                        },
                    },
                ]),
                tool_call_id: None,
            },
            finish_reason: "tool_calls".to_string(),
            usage: None,
            usage_recorded: false,
        },
        text_response("done"),
    ]);
    let tools = MockToolPort::new();
    let events = VecSink::new();
    let history =
        MutexHistoryStore::new(Arc::new(TokioMutex::new(vec![ChatMessage::user("hi")])));

    let mut state = LoopTurnState::default();
    // No hang: the turn must settle within the normal round budget.
    let result = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &default_config(),
        state: &mut state,
        stream_style: StreamStyle::default(),
        hooks: LoopHooks::default(),
        system_messages: &[],
    })
    .await;
    assert!(result.is_ok(), "loop settles: {result:?}");

    let snap = events.snapshot();
    let results: Vec<&String> = snap
        .iter()
        .filter(|s| s.starts_with("tool_result:ask_user_question"))
        .collect();
    assert_eq!(results.len(), 1, "exactly one error ToolResult: {snap:?}");
    // And it must NOT be preceded by a ToolStart (the bad call never ran).
    assert!(!snap.contains(&"tool_start:ask_user_question".to_string()));
}
```

（VecSink 断言需 `Vec<String>` 的 `contains`——`snap` 是 `Vec<String>`，`snap.contains(&"...".to_string())` 成立。）

- [x] **Step 3: 运行确认失败**

Run: `cargo test --lib agent::runtime::loop_tests::ask_user_question_all_task -- --nocapture`
Expected: FAIL —— 第一个测试 starts == 0；第二个测试当前坏 JSON 会进 `dispatch_ask`（headless 返回 takeover JSON，即「发了一个 result 但语义错误」或断言不满足）。

- [x] **Step 4: 最小实现**

修改 `loop_.rs:826-832` 的 all_task `ask_user_question` 分支（当前 :828-832 是 `parse_tool_args_lenient` 后直接 dispatch）：

```rust
                        "ask_user_question" => {
                            let (args, parse_err) =
                                parse_tool_args_lenient(&tc.function.arguments, &tc.function.name);
                            // Irrecoverable JSON never reaches from_args
                            // (mirrors the main path check at :988-1002).
                            if let Some(ref e) = parse_err {
                                if !recovered_useful_fields(&args) {
                                    let mut content = format!(
                                        "Error: tool call arguments are invalid JSON (likely truncated by max_tokens): {e}. Please re-issue the tool call."
                                    );
                                    content.push_str(&parse_error_guidance(
                                        &tc.function.name,
                                        e,
                                        &tc.function.arguments,
                                    ));
                                    events.emit(RuntimeEvent::ToolResult {
                                        name: "ask_user_question".to_string(),
                                        args: args.clone(),
                                        content: content.clone(),
                                        metadata: None,
                                    });
                                    history.push(ChatMessage::tool(&tc.id, content)).await;
                                    continue;
                                }
                            }
                            events.emit(RuntimeEvent::ToolStart {
                                name: "ask_user_question".to_string(),
                                args: args.clone(),
                            });
                            let content = dispatch_ask(hooks.interaction, &args).await;
                            events.emit(RuntimeEvent::ToolResult {
                                name: "ask_user_question".to_string(),
                                args: args.clone(),
                                content: content.clone(),
                                metadata: None,
                            });
                            history.push(ChatMessage::tool(&tc.id, content)).await;
                        }
```

说明：主路径（:942-1003）在 match 前统一做了 parse_err 分类（含 `recovered_useful_fields` 判定与连续错误计数）；all_task 分支没有这层前置，故在本分支内做同语义检查。测试的 `r#"{not json"#` 是「零字段提取」的不可恢复 case（lenient 解析无任何可用字段 → `recovered_useful_fields` 为 false）。若实现中发现 lenient 解析 `{not json` 仍解出非 `_` 前缀字段，把测试期望调整为「可恢复字段 + parse_err 共存时照常 dispatch」并同步收紧断言（对齐主路径 :1080-1082 的可恢复语义）。

- [x] **Step 5: 运行确认通过**

Run: `cargo test --lib agent::runtime -- --nocapture`
Expected: PASS（runtime 全模块）。

- [x] **Step 6: 提交**

```bash
git add src/agent/runtime/loop_.rs src/agent/runtime/loop_tests.rs
git commit -m "feat(loop): all_task 路径 ask 事件发射与坏 JSON 不可恢复检查"
```

archived-with: 2026-12-22-show-questions-after-asking
---

### Task 5: TUI 影响验证（验证型任务，预期零改动）

**Files:**
- Read-only 验证：`src/tui/agent/adapters.rs:138-149`（TuiEventSink 映射）、`src/tui/app/event.rs:214-231`（ToolStart 渲染）、`src/agent/runtime/loop_tests.rs`（Task 3/4 已含 headless 路径回归）
- Test: 无新增；运行既有 TUI 测试作回归

**Interfaces:**
- Consumes: Task 3/4 新增的 ToolStart/ToolResult（经 `TuiEventSink::emit` 自动映射为 `AppEvent::ToolStart/ToolResult`，adapters.rs:138-149）。
- Produces: 验证结论（写入本任务 checkbox 说明）——TUI 侧 ask 卡片仅一行折叠描述（`tool_collapsed: true`），QuestionPopup 由 `AppEvent::QuestionAsked`（独立通道，adapters.rs:625）驱动，无双重交互阻塞。

- [x] **Step 1: 运行 TUI 相关回归测试**

Run: `cargo test --lib tui -- --nocapture`
Expected: PASS。

- [x] **Step 2: 人工核对事件映射路径（读代码，不改）**

核对三点并在计划勾选时记录结论：
1. `RuntimeEvent::ToolStart` → `AppEvent::ToolStart`（adapters.rs:138）：TUI 渲染一行折叠工具卡（event.rs:220-230，`tool_collapsed: true`），无交互。
2. `AppEvent::QuestionAsked`（adapters.rs:625）→ QuestionPopup（event.rs:633-641）：唯一交互入口，未受本改动影响。
3. `AppEvent::ToolResult`（event.rs:232 起）：仅关闭运行态卡片，无弹窗逻辑。
结论预期：无双弹窗/双阻塞（与设计文档 D1 代价段一致）。

- [x] **Step 3: 提交（若有微小测试补丁才提交；零改动则跳过）**

```bash
git add src/tui 2>/dev/null || true
git commit -m "verify(tui): ask 工具事件映射无双重交互（零代码改动）" --allow-empty
```

archived-with: 2026-12-22-show-questions-after-asking
---

### Task 6: `QuestionToolSection` 展开（问题 + 选项 + 答案回填）

**Files:**
- Create: `web/src/features/chat/QuestionToolSection.tsx`
- Create: `web/src/features/chat/QuestionToolSection.test.tsx`
- Modify: `web/src/features/chat/ToolCallCard.tsx`（挂接展开区）

**Interfaces:**
- Consumes: `ToolExecution`（web/src/agent/types.ts:11-17：`call.function.name` / `call.function.arguments` / `response.content`）；`QuestionOption`（web/src/api/types.ts:373-377）。
- Produces: `export function QuestionToolSection({ exec }: { exec: ToolExecution }): JSX.Element | null`——`call.function.name !== "ask_user_question"` 时返回 null；内部解析 `call.function.arguments`（JSON.parse，失败返回 null→卡片退回通用渲染）与 `response.content`（答案 JSON）。Task 7/8 依赖该导出名与 props 签名。

- [x] **Step 1: 写失败测试**

`web/src/features/chat/QuestionToolSection.test.tsx`（渲染测试模式对齐 `RuntimeNoticeCard.test.tsx`：@testing-library/react + jsdom）：

```tsx
import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { QuestionToolSection } from "./QuestionToolSection";
import type { ToolExecution } from "../../agent/types";

function askExec(args: string, content?: string, success = true): ToolExecution {
  return {
    call: {
      id: "server-1",
      type: "function",
      function: { name: "ask_user_question", arguments: args },
    },
    response: { success, content },
  } as ToolExecution;
}

const ARGS = JSON.stringify({
  question: "用哪个框架？",
  options: [
    { label: "React", description: "生态最大" },
    { label: "Vue", description: "上手快" },
  ],
  multiSelect: false,
});

describe("QuestionToolSection", () => {
  it("发起态：渲染问题全文与选项 label+description", () => {
    render(<QuestionToolSection exec={askExec(ARGS)} />);
    expect(screen.getByText("用哪个框架？")).toBeInTheDocument();
    expect(screen.getByText("React")).toBeInTheDocument();
    expect(screen.getByText("生态最大")).toBeInTheDocument();
    expect(screen.getByText("Vue")).toBeInTheDocument();
    expect(screen.getByText("上手快")).toBeInTheDocument();
  });

  it("完成态：解析 tool_result content 的 selected 数组并回填", () => {
    const content = JSON.stringify({ selected: ["React"] });
    render(<QuestionToolSection exec={askExec(ARGS, content)} />);
    expect(screen.getByText("React")).toBeInTheDocument();
    // 选中项带选中标记（具体标记见实现）。
    expect(screen.getByTestId("ask-answer-React")).toBeInTheDocument();
  });

  it("完成态：解析失败降级原文展示", () => {
    render(<QuestionToolSection exec={askExec(ARGS, "not json at all"))} />);
    expect(screen.getByText(/not json at all/)).toBeInTheDocument();
  });

  it("未回答：selected 为空数组时显示未回答", () => {
    const content = JSON.stringify({ selected: [], text: "" });
    render(<QuestionToolSection exec={askExec(ARGS, content)} />);
    expect(screen.getByText("未回答")).toBeInTheDocument();
  });

  it("非 ask 工具返回 null（不渲染）", () => {
    const exec = {
      ...askExec(ARGS),
      call: {
        id: "server-1",
        type: "function",
        function: { name: "file_read", arguments: ARGS },
      },
    } as ToolExecution;
    const { container } = render(<QuestionToolSection exec={exec} />);
    expect(container.firstChild).toBeNull();
  });

  it("arguments JSON 解析失败返回 null（退回通用卡片）", () => {
    const { container } = render(<QuestionToolSection exec={askExec("{bad")} />);
    expect(container.firstChild).toBeNull();
  });
});
```

- [x] **Step 2: 运行确认失败**

Run: `cd web && npx vitest run src/features/chat/QuestionToolSection.test.tsx`
Expected: FAIL —— 模块不存在（Cannot find module）。

- [x] **Step 3: 最小实现**

`web/src/features/chat/QuestionToolSection.tsx`：

```tsx
import { Check } from "lucide-react";
import type { ToolExecution } from "../../agent/types";
import { cn } from "../../lib/utils";

/**
 * ask_user_question 卡片的专属展开区（设计 D2/D5）：发起态渲染问题全文 +
 * 选项列表；tool_result 到达后回填用户所选答案。只读展示——作答仍走弹窗
 * (QuestionModal)，这是范围控制（design Non-Goals）。
 *
 * 答案解析：content 是 resolve 端点的答案 JSON（`{"selected":["A"]}` 或
 * waiter-dropped 默认 `{"selected":[],"text":""}`）；解析失败降级原文展示。
 */
export function QuestionToolSection({ exec }: { exec: ToolExecution }) {
  const toolName = exec.call.function.name;
  if (toolName !== "ask_user_question") return null;

  let args: { question?: unknown; options?: unknown };
  try {
    args = JSON.parse(exec.call.function.arguments) as typeof args;
  } catch {
    return null; // 退回 ToolCallCard 的通用 args 预览渲染
  }
  const question = typeof args.question === "string" ? args.question : "";
  const options = Array.isArray(args.options)
    ? args.options.filter(
        (o): o is { label: string; description?: string } =>
          typeof o === "object" &&
          o !== null &&
          typeof (o as { label?: unknown }).label === "string",
      )
    : [];

  const content = exec.response.content;
  let selected: string[] | null = null;
  let rawFallback: string | null = null;
  if (typeof content === "string" && content.length > 0) {
    try {
      const parsed = JSON.parse(content) as { selected?: unknown };
      selected = Array.isArray(parsed.selected)
        ? parsed.selected.filter((s): s is string => typeof s === "string")
        : [];
    } catch {
      rawFallback = content;
    }
  }

  return (
    <div className="flex flex-col gap-1.5">
      <p className="text-[12px] leading-relaxed text-foreground">
        {question || "Choose an option:"}
      </p>
      <div className="flex flex-col gap-1">
        {options.map((opt) => {
          const picked = selected?.includes(opt.label) ?? false;
          return (
            <div
              key={opt.label}
              className={cn(
                "flex flex-col gap-0.5 rounded-md border px-2 py-1.5",
                picked ? "border-success" : "border-border",
              )}
              data-testid={picked ? `ask-answer-${opt.label}` : undefined}
            >
              <span className="flex items-center gap-1.5 text-[12px] font-medium">
                {picked && <Check size={12} className="shrink-0 text-success" />}
                {opt.label}
              </span>
              {opt.description && (
                <span className="text-[11px] text-muted-foreground">{opt.description}</span>
              )}
            </div>
          );
        })}
        {selected !== null &&
          // 选中项可能是自由文本（Other），不在 options 里——原样列出。
          selected
            .filter((s) => !options.some((o) => o.label === s))
            .map((s) => (
              <div
                key={s}
                className="flex items-center gap-1.5 rounded-md border border-success px-2 py-1.5 text-[12px] font-medium"
                data-testid={`ask-answer-${s}`}
              >
                <Check size={12} className="shrink-0 text-success" />
                {s}
              </div>
            ))}
      </div>
      {selected !== null && selected.length === 0 && (
        <p className="text-[11px] text-muted-foreground">未回答</p>
      )}
      {rawFallback !== null && (
        <pre className="max-h-40 overflow-y-auto font-mono text-[11px] whitespace-pre-wrap text-muted-foreground">
          {rawFallback}
        </pre>
      )}
    </div>
  );
}
```

- [x] **Step 4: 挂接进 ToolCallCard**

`web/src/features/chat/ToolCallCard.tsx`——import 区加：

```tsx
import { QuestionToolSection } from "./QuestionToolSection";
```

组件体内（`const showDiff = hasDiff(...)` 之后）加：

```tsx
  const askSection = QuestionToolSection({ exec });
```

渲染区（`<div className="border-t border-border px-2.5 pb-2">` 内，`argsPreview` 块之前）改为：

```tsx
      <div className="border-t border-border px-2.5 pb-2">
        {askSection ?? null}
        {argsPreview && !showDiff && !askSection && (
          <pre className="mt-1.5 max-h-56 overflow-y-auto font-mono text-[11px] whitespace-pre-wrap text-muted-foreground">
            {argsPreview}
          </pre>
        )}
```

（后两个原有块 `response.error` / `showDiff ? DiffView : response.content` 保持不变。ask 卡有专属展开区时抑制原始 JSON args 预览，避免重复。）

- [x] **Step 5: 运行确认通过**

Run: `cd web && npx vitest run src/features/chat/QuestionToolSection.test.tsx`
Expected: PASS（6 例）。

- [x] **Step 6: 提交**

```bash
git add web/src/features/chat/QuestionToolSection.tsx web/src/features/chat/QuestionToolSection.test.tsx web/src/features/chat/ToolCallCard.tsx
git commit -m "feat(web): ask_user_question 卡片专属展开区（问题/选项/答案回填）"
```

archived-with: 2026-12-22-show-questions-after-asking
---

### Task 7: sessionRunner ask 配对测试（零改动验证）+ toolDescribe 模板验证

**Files:**
- Modify: `web/src/agent/sessionRunner.test.ts`（追加测试，仅测试改动）
- Read-only 验证：`web/src/agent/sessionRunner.ts:736-786`（`tool_start`/`tool_result` 通用分支）、`web/src/features/chat/toolDescribe.ts:200/:278`（`tool-desc-ask` 模板已存在）

**Interfaces:**
- Consumes: Task 5 后端发射的事件契约（`SessionEventKind::ToolStart/ToolResult`，name=`ask_user_question`）；Task 6 的 `ToolCallCard` 渲染。
- Produces: 前端配对行为契约固化——`pushToolStart(name, args)` 开 running 占位卡，`completeTool(msgId, exec)` 回填；`AskUser` SessionEvent 无分支（保持现状，设计文档已确认不消费）。

- [x] **Step 1: 写测试（照既有 file_read 模式 :279-294，预期直接 PASS）**

在 `sessionRunner.test.ts` 的 `runSessionTurn (server-side observer)` describe 内、`"tool_start + tool_result renders as a standalone tool entry"` 之后追加：

```ts
  it("ask_user_question tool_start/tool_result pair renders as a tool card with the question args", async () => {
    const args = { question: "选哪个？", options: [{ label: "A", description: "a" }] };
    const client = fakeClient({
      events: [
        makeEvent(1, "tool_start", { name: "ask_user_question", args }),
        makeEvent(2, "tool_result", {
          name: "ask_user_question",
          args,
          content: JSON.stringify({ selected: ["A"] }),
        }),
        makeEvent(3, "turn_done", { finish_reason: "stop" }),
      ],
    });
    const id = useSessionManager.getState().createLocalSession("s1");
    await runSessionTurn(client as unknown as DaemonClient, id, "ask me");

    const store = useSessionManager.getState().entries[id].store.getState();
    const tool = store.messages.find((m) => m.role === "tool")!;
    expect(tool.toolExec?.call.function.name).toBe("ask_user_question");
    // Args survive the pendingTools pairing (feeds Task 6's card section).
    expect(tool.toolExec?.call.function.arguments).toBe(JSON.stringify(args));
    expect(tool.toolExec?.response.content).toBe(JSON.stringify({ selected: ["A"] }));
    // The running placeholder is resolved (not stuck streaming).
    expect(tool.streaming ?? false).toBe(false);
  });
```

（`makeEvent`/`fakeClient` 既有 helper 见测试文件 :60-108。）

- [x] **Step 2: 运行（预期直接 PASS——通用分支已覆盖；若 FAIL 需修 sessionRunner，属设计外情况，先报告）**

Run: `cd web && npx vitest run src/agent/sessionRunner.test.ts`
Expected: PASS。

- [x] **Step 3: 验证 toolDescribe 模板填充（读代码 + 既有测试回归）**

核对 `toolDescribe.ts`：`toolDescKeySegment` 的 `case "ask_user_question": return "ask"`（:200-201）与 `toolLabel` 的 `truncateDescArg(argStr(args, "question"))`（:278-279）→ 摘要行渲染「提问：{question 截断 60 字}」/「正在提问：…」。运行既有测试回归：

Run: `cd web && npx vitest run src/features/chat/toolDescribe.test.ts`
Expected: PASS（模板既有，零改动）。

- [x] **Step 4: 提交**

```bash
git add web/src/agent/sessionRunner.test.ts
git commit -m "test(web): 固化 ask_user_question 工具事件配对（sessionRunner 零改动验证）"
```

archived-with: 2026-12-22-show-questions-after-asking
---

### Task 8: 回放重建测试（sessionLoad 零改动验证）

**Files:**
- Modify: `web/src/agent/sessionLoad.test.ts`（追加测试，仅测试改动）
- Read-only 验证: `web/src/agent/sessionLoad.ts:178-259`（`sessionMessagesToDisplay` 通用转换）

**Interfaces:**
- Consumes: Task 3/4 落盘的 history 消息对形态（assistant(tool_calls) + tool(result)，loop_.rs `history.push` 既有行为）；Task 6 的卡片渲染。
- Produces: 回放契约固化——历史里的 ask 工具对重建为与实时一致的问答卡片（`role: "tool"` + `toolExec`，`call.function.name === "ask_user_question"`，`response.content` 为答案 JSON）。

- [x] **Step 1: 写测试（照既有 CALL 模式 :15-53，预期直接 PASS）**

```ts
  it("ask_user_question tool pair rebuilds as a question card on replay", () => {
    const ASK_CALL = {
      id: "call-q1",
      type: "function" as const,
      function: {
        name: "ask_user_question",
        arguments: JSON.stringify({
          question: "用哪个？",
          options: [{ label: "A", description: "a" }],
        }),
      },
    };
    const out = sessionMessagesToDisplay([
      {
        role: "user",
        content: "帮我选",
        tool_calls: undefined,
      } as unknown as Parameters<typeof sessionMessagesToDisplay>[0][number],
      {
        role: "assistant",
        content: null,
        tool_calls: [ASK_CALL],
      } as unknown as Parameters<typeof sessionMessagesToDisplay>[0][number],
      {
        role: "tool",
        tool_call_id: "call-q1",
        content: JSON.stringify({ selected: ["A"] }),
      } as unknown as Parameters<typeof sessionMessagesToDisplay>[0][number],
    ]);
    const toolMsg = out.find((m) => m.role === "tool");
    expect(toolMsg).toBeDefined();
    expect(toolMsg?.toolExec?.call.function.name).toBe("ask_user_question");
    expect(toolMsg?.toolExec?.call.function.arguments).toBe(ASK_CALL.function.arguments);
    expect(toolMsg?.toolExec?.response.content).toBe(JSON.stringify({ selected: ["A"] }));
  });
```

（若既有测试文件的 `SessionMessage` 类型可直接 import，用真实类型替换 `as unknown as` 断言链——参考文件内既有用例 :15-53 的 CALL 常量与消息字面量写法，保持同构即可。）

- [x] **Step 2: 运行（预期直接 PASS——通用转换已覆盖）**

Run: `cd web && npx vitest run src/agent/sessionLoad.test.ts`
Expected: PASS。

- [x] **Step 3: 提交**

```bash
git add web/src/agent/sessionLoad.test.ts
git commit -m "test(web): 固化 ask 问答卡回放重建（sessionLoad 零改动验证）"
```

archived-with: 2026-12-22-show-questions-after-asking
---

### Task 9: 端到端验证清单 + 验证报告

**Files:**
- Create: `docs/superpowers/reports/2026-12-22-show-questions-after-asking-verify.md`
- Read-only 验证：真实 daemon + web 手工清单（openspec tasks.md 4.2/4.3）

**Interfaces:**
- Consumes: Task 1-8 全部产出（后端容错 + 事件发射 + 前端卡片 + 回放）。
- Produces: `docs/superpowers/reports/2026-12-22-show-questions-after-asking-verify.md`——按 openspec specs 逐场景核对的结果记录（question-chat-card 3 场景 + server-interaction-tools 4 场景）。

- [x] **Step 1: 全量测试回归**

Run: `cargo test --lib daemon::interaction_bridge agent::runtime::loop_tests tui && cd web && npm test`
Expected: 全部 PASS。

- [x] **Step 2: 手工端到端清单（真实对话）**

按设计文档「端到端手工清单」执行并记录：
1. 真实对话触发提问 → 弹窗 + 卡片同时出现且内容一致（同一份 args）。
2. 弹窗提交答案 → 卡片回填所选（选中项带 ✓）。
3. 刷新页面 → 卡片从历史重建（问题 + 答案均可见）。
4. 构造 snake_case `multi_select` 参数提问 → 弹窗与卡片均多选模式。
5. 构造缺 `question` 参数提问 → 弹窗与卡片显示 "Choose an option:"，无空问题。
6. 提问期间取消 run → 卡片显示「未回答」。

（步骤 4/5 需临时用 curl 直接向 daemon 发送自定义参数的 run，或在测试对话中引导模型输出非常规格式；无法稳定复现时记录「已由单测 Task 1/2 覆盖」并注明。）

- [x] **Step 3: 写验证报告**

`docs/superpowers/reports/2026-12-22-show-questions-after-asking-verify.md` 模板：

```markdown
# show-questions-after-asking 验证报告

## 测试结果
- cargo test（interaction_bridge / loop_tests / tui）：PASS/FAIL 明细
- web npm test（QuestionToolSection / sessionRunner / sessionLoad / toolDescribe）：PASS/FAIL 明细

## Spec 场景核对（openspec/changes/show-questions-after-asking/specs/）
### question-chat-card
- [x] 提问发起（卡片 + 弹窗同源） <!-- 已覆盖: sessionRunner 契约测试 + QuestionToolSection.test.tsx 发起态渲染 -->
- [x] 用户提交答案（卡片回填） <!-- 已覆盖: QuestionToolSection.test.tsx selected 回填 + ask-answer 测试标记 -->
- [x] 会话回放（卡片仍在） <!-- 已覆盖: sessionLoad.test.ts ask_user_question 卡片重建（Task 8 方案A） -->
- [x] snake_case multi_select <!-- 已覆盖: interaction_bridge.rs from_args_accepts_snake_case_multi_select -->
- [x] question 缺失默认文案 <!-- 已覆盖: interaction_bridge.rs from_args_missing_question_falls_back_to_default -->
- [x] 选项缺 label 跳过 / 全损兜底 <!-- 已覆盖: from_args_skips_options_missing_label / all_broken_options_keeps_question_nonempty -->
### server-interaction-tools
- [x] loop 发射 tool-start（阻塞前）/ tool-result（回答后） <!-- 已覆盖: loop_tests ask_user_question_main_path_emits_paired_tool_events（成对+顺序断言） -->
- [x] 无前端（headless）：不挂起、返回降级 <!-- 已覆盖: loop_tests headless 降级断言 history 含 not available -->
- [x] trace SSE 推送容错（snake_case / 缺 question） <!-- 已覆盖: interaction_bridge 三个 from_args 容错测试（snake_case/缺question/非string） -->

## 端到端手工清单
（逐条记录实际观察）

## 已知边界
- 用户不作答：现状无限等待（设计文档已文档化）
- 旧 daemon + 新 web：空问题降级显示（非崩溃）
```

- [x] **Step 4: 提交**

```bash
git add docs/superpowers/reports/2026-12-22-show-questions-after-asking-verify.md
git commit -m "docs: show-questions-after-asking 验证报告"
```

archived-with: 2026-12-22-show-questions-after-asking
---

## Self-Review 结论

**1. Spec 覆盖（openspec tasks.md 16 任务 → 本计划 9 任务映射）：**
- 1.1/1.2（from_args 容错 + 单测）→ Task 1 + Task 2 ✓
- 2.1（主路径事件发射）→ Task 3 ✓
- 2.2（all_task 路径 + parse_err 补齐）→ Task 4 ✓
- 2.3（loop 单测）→ Task 3 Step 1 + Task 4 Step 1/2 ✓
- 2.4（TUI 验证）→ Task 5 ✓
- 3.1（sessionRunner 零改动验证）→ Task 7 ✓
- 3.2（卡片展开区）→ Task 6 ✓
- 3.3（toolDescribe 模板验证）→ Task 7 Step 3 ✓
- 3.4（前端测试）→ Task 6/7/8 ✓
- 4.1（回放验证）→ Task 8 ✓
- 4.2/4.3（端到端手工）→ Task 9 Step 2 ✓
- 5.1（全量测试）→ Task 9 Step 1 ✓
- 5.2（验证报告）→ Task 9 Step 3 ✓

**2. 占位符扫描：** 无 TBD/TODO/“稍后实现”；每个代码步骤含完整代码块；验证型任务（5/7/8）明确标注“预期零改动”并给出核对点与回归命令。

**3. 类型一致性：** `QuestionToolSection({ exec }: { exec: ToolExecution })` 在 Task 6 定义、Task 7 测试引用的 `tool.toolExec` 类型一致（sessionStore `DisplayMessage.toolExec: ToolExecution`）；`DEFAULT_QUESTION` 常量在 Task 1 定义、Task 2 测试引用；后端事件名 `"ask_user_question"` 与前端 `toolName === "ask_user_question"` 判断一致；答案 JSON `{"selected":[...]}` 与 interaction_bridge.rs:151 默认值及 QuestionModal.tsx:36 提交格式一致。

**风险提示（实现者注意）：**
- Task 4 的 `{not json` 在 lenient 解析下的字段提取行为需实测确认（Step 4 说明已含分支处理指引）。
- Task 6 挂接处 `QuestionToolSection({ exec })` 是直接函数调用而非 JSX（避免 hooks 语境混淆——该组件无 hooks，纯函数渲染安全）；若 lint 报警可改为 `<QuestionToolSection exec={exec} />` 并判空。
