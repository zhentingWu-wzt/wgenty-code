---
change: fix-background-result-routing
design-doc: docs/superpowers/specs/2026-12-18-fix-background-result-routing-design.md
base-ref: f9415be090a9b0176df793dd9e8b5f810de6273f
archived-with: 2026-12-21-fix-background-result-routing
---

# Background 结果按 Agent 路由 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让 subagent 通过 `background` 工具启动的后台命令结果回到发起它的 subagent 自身（而不是注入父 session 的主 agent），并在 subagent 终止时清理其后台任务与未消费结果。

**Architecture:** `BackgroundResult` 新增可选 `agent_id`（root 为 `None`，serde default 兼容旧记录）。daemon 的 `BackgroundResultInbox` 按 `(session_id, agent_id)` 增加独立分区：root 结果走既有 `by_session` 路径与 `ResultReady` 调度，subagent 结果只进 agent 分区、只被该 subagent 认领。subagent loop 通过 teams 层的 `AgentBackgroundResults` trait（daemon 注入实现）在每轮顶部的组合 `InboxPort` 中领取自己的结果，退出时取消自己的后台任务并丢弃未消费结果。

**Tech Stack:** Rust（tokio、async-trait、serde、tokio_util::sync::CancellationToken）、cargo test / clippy / fmt（CI 强制）。

## Global Constraints

- **root 行为零变化**：`agent_id == None` 的结果必须完全沿用现有 `by_session` / `claim_for_session` / `ResultReady` / `prepare_background_continuation` 路径，现有 background/daemon/teams 测试必须全绿。
- **向后兼容**：`BackgroundResult.agent_id` 必须 `#[serde(default, skip_serializing_if = "Option::is_none")]`；缺失该字段的旧记录/旧 JSON 视为 root 结果。
- **精确匹配**：subagent 只能看到 `(session_id, agent_id)` 完全一致的结果，同 session 的兄弟 agent 与 root 都看不到。
- **不触发 root continuation 且不进入 UI 通道**：带 `agent_id` 的结果不得向 `background_scheduler_tx` 发送 `BackgroundSchedulerEvent::ResultReady`，也不得广播 `background_result` 全局事件或进入 `snapshot_all` / `snapshot_for_session`（这些通道的消费者只按 session_id 过滤，会把 subagent 结果误当成 root continuation / root 任务）。
- **不改** `background` 工具的参数、超时、沙箱隔离语义（sandbox profile / env / cwd 不变）；**不改** TUI/web 展示协议；**不引入**持久化 schema 变更，无 migration。**例外（Task 3 人类裁决）**：允许为 background 任务及其沙箱子进程设置独立进程组并在取消时对整组 kill，以真正终止被取消的命令（不再只杀 `sh` 留下孤儿孙进程）。
- 遵循 `AGENTS.md`：模块依赖上 `tools/` 不得依赖 `agent/`（用 `crate::tools::context::AgentExecutionContext`）；公开 API 补 `///` 文档注释；`cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning。
- 提交信息使用英文 Conventional Commits；计划/文档/注释说明使用中文。
- 所有路径相对于 worktree 根 `.worktrees/tool-call-fail-analysis/`（本计划中路径省略该前缀）。
- 回归命令（CI 同款）：`cargo test --lib`、`cargo test --all`、`cargo clippy --all-targets -- -D warnings`、`cargo fmt -- --check`。

archived-with: 2026-12-21-fix-background-result-routing
---

## 文件结构（先锁定分解，再拆任务）

> 任务依赖顺序：Task 1（`agent_id` 归属）→ Task 2（daemon 分区路由）→ Task 3（`cancel_agent_tasks`）→ Task 4（subagent 侧组合 inbox + 退出清理 + daemon 注入）→ Task 5（校验/回归）。每个任务独立可测、可单独提交。

| 文件 | 责任 | 动作 |
| --- | --- | --- |
| `src/tools/execution/background.rs` | `BackgroundResult.agent_id`、发起者采集、`spawn_for_session` 透传、`cancel_agent_tasks` 任务跟踪 | Modify |
| `src/daemon/state.rs` | `BackgroundResultInbox` 的 agent 分区 + 认领/丢弃 + 路由判定（`ResultRoute`）、`DaemonAgentBackgroundResults` 注入实现 | Modify |
| `src/daemon/run_loop.rs` | 只加测试（`prepare_background_continuation` 本身不改） | Modify (tests only) |
| `src/teams/agent_background_results.rs` | **新文件**：`AgentBackgroundResults` trait（teams 层 seam） | Create |
| `src/teams/subagent_loop.rs` | `SubagentInbox` 组合 inbox、`run_subagent_loop_with_permissions` 新参数、退出清理 | Modify |
| `src/teams/mod.rs` | 导出 `AgentBackgroundResults` | Modify |
| `src/tools/meta/task.rs` | `TaskTool` 持有并向下透传 background 结果来源 | Modify |
| `src/tools/meta/run_script.rs`、`src/tools/meta/rlm/pipeline.rs` | 调用点补 `None` | Modify |
| `src/tui/app/turn.rs`、`src/tui/app/event_key.rs`、`src/daemon/handlers/tests.rs`、`tests/integration/daemon_*.rs` | 结构体字面量补 `agent_id` | Modify |

archived-with: 2026-12-21-fix-background-result-routing
---

### Task 1: BackgroundResult 增加 agent 归属

**Files:**
- Modify: `src/tools/execution/background.rs`（`BackgroundResult` 定义 ~L21-43；`spawn_for_session` ~L140-295；`push_subagent_result` ~L305；`background_from_sandbox` ~L365-400；`failed_result` ~L406-440；`BackgroundTool::run` ~L505-575；测试模块 ~L582+）
- Modify: `src/tui/app/turn.rs:946`、`src/tui/app/event_key.rs:1241`（测试字面量）
- Modify: `src/daemon/run_loop.rs:3996`、`src/daemon/state.rs:2006`、`src/daemon/handlers/tests.rs:3833`、`tests/integration/daemon_global_events.rs:12`、`tests/integration/daemon_background_continuation.rs:38`（测试字面量）
- Modify: `src/daemon/handlers/tests.rs:4009`（`spawn_for_session` 调用点）

**Interfaces:**
- Consumes: `crate::tools::context::AgentExecutionContext { session_id, agent_id, parent_id, depth, .. }`（既有）
- Produces:
  - `BackgroundResult.agent_id: Option<String>`
  - `BackgroundManager::spawn_for_session(&self, command: &str, timeout_secs: u64, mode: EffectiveMode, workdir: Option<&Path>, session_id: Option<String>, agent_id: Option<String>) -> Result<String, ToolError>`（**6 参**，新增末尾 `agent_id`）
  - `BackgroundManager::spawn(...)`（4 参）保持不变，内部传 `agent_id = None`
  - `fn initiating_agent_id(agent: &crate::tools::context::AgentExecutionContext) -> Option<String>`（模块私有）
  - 任务跟踪（`running_tasks` / `AgentTaskHandle` / `cancel_agent_tasks`）不在本任务实现，见 Task 3

- [x] **Step 1: 写失败测试（3 个）**

在 `src/tools/execution/background.rs` 的 `mod tests` 末尾追加（`use super::*;` 已存在，`AgentId` 需通过全路径引用）：

```rust
    /// 旧记录（无 `agent_id` 字段）必须仍可反序列化，并被视为 root 结果。
    #[test]
    fn legacy_serialized_result_without_agent_id_is_root_owned() {
        let json = r#"{
            "task_id": "bg_1",
            "session_id": "session-a",
            "result_type": "command",
            "command": "true",
            "stdout": "ok",
            "stderr": "",
            "exit_code": 0,
            "success": true
        }"#;
        let result: BackgroundResult =
            serde_json::from_str(json).expect("legacy result must still deserialize");
        assert_eq!(result.agent_id, None);
        assert_eq!(result.session_id.as_deref(), Some("session-a"));
    }

    /// root 归属的结果不序列化 `agent_id` 字段（线上格式与变更前一致）。
    #[test]
    fn root_owned_result_omits_agent_id_on_the_wire() {
        let mut result = BackgroundResult {
            task_id: "bg_1".to_string(),
            session_id: Some("session-a".to_string()),
            agent_id: None,
            result_type: "command".to_string(),
            command: "true".to_string(),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: Some(0),
            success: true,
            duration_ms: None,
            sandbox_bypassed: false,
            permission_mode: None,
            sandbox_level: None,
        };
        assert!(!serde_json::to_string(&result)
            .expect("serialize")
            .contains("agent_id"));
        result.agent_id = Some("child-1".to_string());
        assert!(serde_json::to_string(&result)
            .expect("serialize")
            .contains("\"agent_id\":\"child-1\""));
    }

    /// subagent 上下文启动的后台命令，其结果携带发起者 agent_id。
    #[tokio::test]
    async fn subagent_context_result_carries_initiating_agent_id() {
        let manager = Arc::new(BackgroundManager::new());
        let tool = BackgroundTool::new(manager.clone());
        let root = AgentExecutionContext::root(SessionId::new("session-a"));
        let child = root.child(crate::tools::context::AgentId::new("child-1"));
        let context = ToolContext {
            agent: &child,
            invocation_id: ToolInvocationId::new("inv"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        };

        tool.execute_with_context(&context, json!({"command": "echo hi"}))
            .await
            .expect("background command should start");

        let result = wait_for_result(&manager).await;
        assert_eq!(result.session_id.as_deref(), Some("session-a"));
        assert_eq!(result.agent_id.as_deref(), Some("child-1"));
    }

    /// root 上下文（depth=0, parent_id=None）的结果 agent_id 为 None。
    #[tokio::test]
    async fn root_context_result_has_no_agent_id() {
        let manager = Arc::new(BackgroundManager::new());
        let tool = BackgroundTool::new(manager.clone());
        let root = AgentExecutionContext::root(SessionId::new("session-root"));
        let context = ToolContext {
            agent: &root,
            invocation_id: ToolInvocationId::new("inv"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        };

        tool.execute_with_context(&context, json!({"command": "echo hi"}))
            .await
            .expect("background command should start");

        let result = wait_for_result(&manager).await;
        assert_eq!(result.agent_id, None);
    }
```

- [x] **Step 2: 运行测试确认失败（RED）**

Run: `cargo test --lib tools::execution::background::tests -- --nocapture`
Expected: 编译失败 —— `BackgroundResult` 无 `agent_id` 字段（unknown field `agent_id` / no field `agent_id`）。

- [x] **Step 3: 加字段 + 采集函数 + 透传**

3a. `BackgroundResult` 增加字段（紧随 `session_id` 之后）：

```rust
    /// 发起该后台命令的 agent 身份。`None` 表示 root agent（或缺失该字段的
    /// 旧记录）——沿用按 session 注入的既有路径。`Some(_)` 的结果只会被该
    /// agent 自己的 subagent loop 认领，绝不注入父 session 的主 agent。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
```

3b. 在 `BackgroundResult` impl 之后新增（模块私有函数）：

```rust
/// 采集「发起 background 命令的 agent」身份。
///
/// subagent（`depth > 0` 或绑定了 parent）拥有自己的结果；root（depth=0 且
/// 无 parent）返回 `None`，保持变更前的 session 级行为。
fn initiating_agent_id(agent: &crate::tools::context::AgentExecutionContext) -> Option<String> {
    if agent.depth > 0 || agent.parent_id.is_some() {
        Some(agent.agent_id.as_str().to_string())
    } else {
        None
    }
}
```

3c. `spawn_for_session` 增加第 6 个参数 `agent_id: Option<String>`：

```rust
    pub async fn spawn_for_session(
        &self,
        command: &str,
        timeout_secs: u64,
        mode: EffectiveMode,
        workdir: Option<&std::path::Path>,
        session_id: Option<String>,
        agent_id: Option<String>,
    ) -> Result<String, ToolError> {
```

`spawn`（4 参）内部调用改为：

```rust
        self.spawn_for_session(command, timeout_secs, mode, workdir, None, None)
            .await
```

在 `tokio::spawn` 之前补一份 clone（与 `session_id_clone` 并列）：

```rust
        let agent_id_clone = agent_id.clone();
```

然后在 4 个结果构造点透传（顺序与 `session_id` 一致）：

- sandbox 成功路径：`background_from_sandbox(&task_id_clone, &cmd_inner, out, false, &mode_str, &level_str, session_id_clone.clone(), agent_id_clone.clone(), started_at.elapsed().as_millis() as u64)`
- sandbox 失败（HardFail）路径：`failed_result(&task_id_clone, &cmd_inner, format!(...), false, &mode_str, &level_str, session_id_clone.clone(), agent_id_clone.clone(), started_at.elapsed().as_millis() as u64)`
- direct 分支的字面量：在 `session_id: session_id_clone.clone(),` 之后加 `agent_id: agent_id_clone.clone(),`
- direct 失败路径与 timeout 路径（`failed_result(...)`）各补 `agent_id_clone.clone()` / `agent_id_clone`（timeout 分支是 `agent_id_clone` 的最后一次使用，按值传入）

3d. `background_from_sandbox` 与 `failed_result` 各增加参数 `agent_id: Option<String>`（放在 `session_id` 之后、`duration_ms` 之前），并在返回的 `BackgroundResult` 字面量里写 `agent_id,`。

3e. `push_subagent_result` 的字面量补 `agent_id: None,`（subagent 推送结果不归属某个 subagent）。

3f. `BackgroundTool::run` 增加参数 `agent_id: Option<&str>`，并把它传给 `spawn_for_session`：

```rust
        let task_id = self
            .manager
            .spawn_for_session(
                command,
                timeout,
                mode,
                workdir,
                session_id.map(str::to_string),
                agent_id.map(str::to_string),
            )
            .await?;
```

两个调用点改为：

```rust
    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        self.run(input, EffectiveMode::default(), None, None, None).await
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let agent_id = initiating_agent_id(context.agent);
        self.run(
            input,
            context.effective_mode,
            context.workdir,
            Some(context.agent.session_id.as_str()),
            agent_id.as_deref(),
        )
        .await
    }
```

- [x] **Step 4: 补齐所有 `BackgroundResult` 字面量与 `spawn_for_session` 调用点**

定位命令：`grep -rn "BackgroundResult {" src tests` 与 `grep -rn "spawn_for_session" src tests`

逐处补字段/参数（测试字面量一律 `agent_id: None,`）：
- `src/tui/app/turn.rs:946`
- `src/tui/app/event_key.rs:1241`
- `src/daemon/run_loop.rs:3996`（`background_result` 测试辅助函数）
- `src/daemon/state.rs:2006`（`result_for_session`）
- `src/daemon/handlers/tests.rs:3833`（`sample_bg_result`）、`:4009`（`spawn_for_session` 调用末尾补 `None`，该处是 root 结果）
- `tests/integration/daemon_global_events.rs:12`
- `tests/integration/daemon_background_continuation.rs:38`

Run: `cargo build --all-targets`
Expected: 编译通过（`--all-targets` 覆盖测试字面量）。

- [x] **Step 5: 运行测试确认通过（GREEN）**

Run: `cargo test --lib tools::execution::background::tests -- --nocapture`
Expected: PASS（含既有 `legacy_four_argument_spawn_remains_source_compatible`、`contextual_execution_scopes_result_to_originating_session`）。

Run: `cargo test --lib tools::execution`
Expected: 全 PASS。

- [x] **Step 6: Commit**

```bash
git add src/tools/execution/background.rs src/tui/app/turn.rs src/tui/app/event_key.rs \
        src/daemon/run_loop.rs src/daemon/state.rs src/daemon/handlers/tests.rs \
        tests/integration/daemon_global_events.rs tests/integration/daemon_background_continuation.rs
git commit -m "feat(background): record the initiating agent on background results"
```

archived-with: 2026-12-21-fix-background-result-routing
---

### Task 2: daemon 按 (session_id, agent_id) 路由分流

**Files:**
- Modify: `src/daemon/state.rs`：`BackgroundResultInbox`（~L166-334）、`DaemonState::new` 的 hook 消费任务（~L878-908）、`record_background_result`（~L1518-1537）、新增 `claim_agent_background_results` / `discard_agent_background_results`（~L1554 附近）、`retain_and_broadcast_background_result`（~L1969-1993）、测试模块 `background_inbox_lifecycle_tests`（~L2001+）
- Modify: `src/daemon/run_loop.rs`：**仅测试**（`background_result` 辅助函数附近，`mod tests` 内）

**Interfaces:**
- Consumes: `BackgroundResult.agent_id: Option<String>`（Task 1）；既有 `BACKGROUND_RESULTS_CAPACITY`、`claim_for_session`/`has_pending_for_session`/`snapshot_for_session`
- Produces:
  - `BackgroundResultInbox.agent_partitions: HashMap<(String, String), Vec<BackgroundResult>>`
  - `BackgroundResultInbox::claim_agent_background_results(&mut self, session_id: &str, agent_id: &str) -> Vec<BackgroundResult>`
  - `BackgroundResultInbox::discard_agent_background_results(&mut self, session_id: &str, agent_id: &str) -> usize`
  - `DaemonState::claim_agent_background_results(&self, session_id: &str, agent_id: &str) -> Vec<BackgroundResult>`（`pub(crate) async`）
  - `DaemonState::discard_agent_background_results(&self, session_id: &str, agent_id: &str) -> usize`（`pub(crate) async`）
  - `enum ResultRoute { Root, Agent }`（私有）与 `retain_and_broadcast_background_result(...) -> Option<ResultRoute>`（返回值由 `bool` 改为 `Option<ResultRoute>`）
  - `pub const BACKGROUND_AGENT_TOMBSTONE_CAPACITY: usize = 256;`

- [x] **Step 1: 写失败测试（inbox 层）**

在 `src/daemon/state.rs` 的 `mod background_inbox_lifecycle_tests` 内、`result_for_session` 辅助函数之后追加辅助函数与测试：

```rust
    fn result_for_agent(task_id: &str, session_id: &str, agent_id: &str) -> BackgroundResult {
        let mut result = result_for_session(task_id, session_id);
        result.agent_id = Some(agent_id.to_string());
        result
    }

    /// subagent 的结果不得出现在 root 的待处理队列/快照里，也不得被 root 认领。
    #[test]
    fn agent_owned_result_is_invisible_to_root_claims() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result_for_agent("bg_a", "session-a", "child-1")));

        assert!(
            !inbox.has_pending_for_session("session-a"),
            "agent 结果不得让 root continuation 就绪"
        );
        assert!(inbox.claim_for_session("session-a", "run-a").is_empty());
        assert!(inbox.snapshot_for_session("session-a").is_empty());

        // 只有归属的 (session, agent) 能认领，且认领即移除。
        let claimed = inbox.claim_agent_background_results("session-a", "child-1");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].task_id, "bg_a");
        assert!(inbox
            .claim_agent_background_results("session-a", "child-1")
            .is_empty());
    }

    /// 分区按 (session_id, agent_id) 精确匹配：兄弟 agent 与跨 session 同名 agent 都拿不到。
    #[test]
    fn agent_partitions_are_isolated_by_session_and_agent() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result_for_agent("bg_a1", "session-a", "child-1")));
        assert!(inbox.enqueue(result_for_agent("bg_b1", "session-a", "child-2")));
        assert!(inbox.enqueue(result_for_agent("bg_a2", "session-b", "child-1")));

        let first = inbox.claim_agent_background_results("session-a", "child-1");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].task_id, "bg_a1");
        // 兄弟 agent 的分区不受影响。
        assert_eq!(
            inbox.claim_agent_background_results("session-a", "child-2")[0].task_id,
            "bg_b1"
        );
        // 另一个 session 的同名 agent 分区仍在。
        assert_eq!(
            inbox
                .claim_agent_background_results("session-b", "child-1")[0]
                .task_id,
            "bg_a2"
        );
    }

    /// 丢弃未消费结果，并把该 agent 记为已退出：迟到的结果一律不入队。
    #[test]
    fn discard_agent_partition_drops_unconsumed_and_late_results() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result_for_agent("bg_a", "session-a", "child-1")));
        assert!(inbox.enqueue(result_for_agent("bg_b", "session-a", "child-1")));

        assert_eq!(
            inbox.discard_agent_background_results("session-a", "child-1"),
            2
        );
        assert!(inbox
            .claim_agent_background_results("session-a", "child-1")
            .is_empty());

        // 退出后到达的结果被丢弃（墓碑关闭 exit race，避免分区永久驻留）。
        assert!(!inbox.enqueue(result_for_agent("bg_late", "session-a", "child-1")));
        // 其他 agent 不受影响。
        assert!(inbox.enqueue(result_for_agent("bg_other", "session-a", "child-2")));
    }

    /// 全局快照（UI 的 GET /background/results）只暴露 root 结果；
    /// agent 结果不出现在任何 UI 可查询的快照中。
    #[test]
    fn snapshot_all_excludes_agent_results() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result_for_session("bg_root", "session-a")));
        assert!(inbox.enqueue(result_for_agent("bg_child", "session-a", "child-1")));

        let all: Vec<String> = inbox
            .snapshot_all()
            .into_iter()
            .map(|r| r.task_id)
            .collect();
        assert_eq!(all, vec!["bg_root".to_string()]);
    }

    /// 路由判定：root 结果可唤醒 session continuation，agent 结果不可。
    #[tokio::test]
    async fn retain_reports_route_by_agent_ownership() {
        let inbox = RwLock::new(BackgroundResultInbox::default());
        let hub = crate::daemon::global_events::new_global_event_hub();
        let seq = AtomicU64::new(1);

        assert_eq!(
            retain_and_broadcast_background_result(
                &inbox,
                &hub,
                &seq,
                result_for_session("bg_root", "session-a"),
            )
            .await,
            Some(ResultRoute::Root)
        );
        assert_eq!(
            retain_and_broadcast_background_result(
                &inbox,
                &hub,
                &seq,
                result_for_agent("bg_child", "session-a", "child-1"),
            )
            .await,
            Some(ResultRoute::Agent)
        );
    }
```

```rust
    /// agent 结果不广播全局事件；root 结果必须广播（防止两边都不发的假绿）。
    #[tokio::test]
    async fn agent_result_is_not_broadcast_to_global_hub() {
        let inbox = RwLock::new(BackgroundResultInbox::default());
        let hub = crate::daemon::global_events::new_global_event_hub();
        let mut rx = hub.subscribe();
        let seq = AtomicU64::new(1);

        assert_eq!(
            retain_and_broadcast_background_result(
                &inbox,
                &hub,
                &seq,
                result_for_agent("bg_child", "session-a", "child-1"),
            )
            .await,
            Some(ResultRoute::Agent)
        );
        assert!(
            rx.try_recv().is_err(),
            "subagent 结果不得广播到全局事件流（UI 消费端只按 session_id 过滤）"
        );

        assert_eq!(
            retain_and_broadcast_background_result(
                &inbox,
                &hub,
                &seq,
                result_for_session("bg_root", "session-a"),
            )
            .await,
            Some(ResultRoute::Root)
        );
        assert!(
            rx.try_recv().is_ok(),
            "root 结果必须广播（UI continuation observer 依赖它）"
        );
    }
```

> 注意：`retain_and_broadcast_background_result` 与 `ResultRoute` 是 `state.rs` 模块私有项，测试模块同文件可直接引用；`result_for_session` / `result_for_agent` 返回 `BackgroundResult`，`PartialEq` 需要给 `ResultRoute` 加 `#[derive(Debug, Clone, Copy, PartialEq, Eq)]`。

- [x] **Step 2: 写失败测试（continuation 层）**

在 `src/daemon/run_loop.rs` 的 `mod tests` 内，`background_result` 辅助函数之后追加：

```rust
    fn background_result_for_agent(
        task_id: &str,
        session_id: &str,
        agent_id: &str,
    ) -> crate::tools::execution::background::BackgroundResult {
        let mut result = background_result(task_id, session_id);
        result.agent_id = Some(agent_id.to_string());
        result
    }

    /// subagent 的 background 结果不得触发主 session 的 continuation。
    #[tokio::test]
    async fn subagent_owned_result_never_starts_root_continuation() {
        let state = continuation_test_state().await;
        assert!(state
            .record_background_result(background_result_for_agent("bg_a", "session-a", "child-1"))
            .await);

        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::ResultReady {
                session_id: "session-a".to_string(),
            },
        )
        .await;
        assert!(
            continuation.is_none(),
            "subagent 的 background 结果不得唤醒 root continuation"
        );
        assert!(state
            .background_results_snapshot_for_session("session-a")
            .await
            .is_empty());
        // 结果仍在，且归属的唯一 subagent 可以认领。
        assert_eq!(
            state
                .claim_agent_background_results("session-a", "child-1")
                .await
                .len(),
            1
        );
    }

    /// root 与 subagent 结果共存时，continuation 只消费 root 结果。
    #[tokio::test]
    async fn root_and_subagent_results_route_independently() {
        let state = continuation_test_state().await;
        state
            .record_background_result(background_result("bg_root", "session-a"))
            .await;
        state
            .record_background_result(background_result_for_agent(
                "bg_child",
                "session-a",
                "child-1",
            ))
            .await;

        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::ResultReady {
                session_id: "session-a".to_string(),
            },
        )
        .await
        .expect("root 结果应产生 continuation");

        let payload: serde_json::Value =
            serde_json::from_str(&continuation.message).expect("structured continuation JSON");
        let ids: Vec<&str> = payload["results"]
            .as_array()
            .expect("results array")
            .iter()
            .filter_map(|r| r["task_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["bg_root"]);
    }
```

- [x] **Step 3: 运行测试确认失败（daemon inbox RED）**

Run: `cargo test --lib daemon::state::background_inbox_lifecycle_tests -- --nocapture`
Expected: 编译失败 —— `agent_id` 字段缺失之外，还缺 `claim_agent_background_results` / `discard_agent_background_results` / `ResultRoute`。

- [x] **Step 4: 实现 inbox 的 agent 分区**

4a. 在 `BACKGROUND_RESULT_TOMBSTONE_CAPACITY` 之后新增常量：

```rust
/// 已退出 subagent 的有界墓碑窗口。subagent 丢弃结果之后仍可能有结果在
/// 途（hook 投递是异步的）；命中的结果被直接丢弃，不会留下永久驻留的分区。
pub const BACKGROUND_AGENT_TOMBSTONE_CAPACITY: usize = 256;
```

4b. `BackgroundResultInbox` 增加字段：

```rust
struct BackgroundResultInbox {
    by_session: HashMap<String, SessionBackgroundResults>,
    arrival_order: VecDeque<(String, String)>,
    /// subagent 归属的结果，按 `(session_id, agent_id)` 分区、分区内按到达顺序。
    /// root 的 `claim_for_session` / `has_pending_for_session` /
    /// `snapshot_for_session` 从不读取这个 map。
    agent_partitions: HashMap<(String, String), Vec<BackgroundResult>>,
    /// 跨分区的到达顺序：`(session_id, agent_id, task_id)`，用于全局快照。
    agent_arrival_order: VecDeque<(String, String, String)>,
    /// 已经丢过结果的 agent（已退出）：迟到结果直接丢弃。
    discarded_agents: HashSet<String>,
    discarded_agent_order: VecDeque<String>,
    /// Sessions whose last run failed final persistence. ...
    continuation_blocked: HashSet<String>,
}
```

4c. `enqueue` 开头分流（保留原有 root 逻辑之后不动）：

```rust
    fn enqueue(&mut self, result: BackgroundResult) -> bool {
        let Some(session_id) = result
            .session_id
            .as_deref()
            .filter(|session_id| !session_id.is_empty())
            .map(str::to_owned)
        else {
            return false;
        };
        let agent_id = result.agent_id.clone().filter(|agent_id| !agent_id.is_empty());
        if let Some(agent_id) = agent_id {
            return self.enqueue_agent_background_result(session_id, agent_id, result);
        }
        let task_id = result.task_id.clone();
        let session = self.by_session.entry(session_id.clone()).or_default();
        // …（以下与变更前完全一致）
    }
```

4d. 新增方法（放在 `enqueue` 之后）：

```rust
    /// 保留一条 subagent 归属的结果到它自己的 `(session_id, agent_id)` 分区。
    ///
    /// 返回 `true` 仅表示这是一条新保留的结果。已退出 agent 的迟到结果、
    /// 以及重复 task_id 都返回 `false`（不广播）。
    fn enqueue_agent_background_result(
        &mut self,
        session_id: String,
        agent_id: String,
        result: BackgroundResult,
    ) -> bool {
        if self.discarded_agents.contains(&agent_id) {
            return false;
        }
        let task_id = result.task_id.clone();
        // 分区与全局到达序是 `self` 的两处字段；分两次可变借用，避免同时持有
        // 两个 `&mut self`（borrowck 会拒绝）。先做分区内去重/淘汰，再登记到达序。
        let mut evicted: Option<String> = None;
        {
            let partition = self
                .agent_partitions
                .entry((session_id.clone(), agent_id.clone()))
                .or_default();
            if partition.iter().any(|retained| retained.task_id == task_id) {
                return false;
            }
            if partition.len() >= BACKGROUND_RESULTS_CAPACITY {
                evicted = Some(partition.remove(0).task_id);
            }
            partition.push(result);
        }
        if let Some(evicted) = evicted {
            self.agent_arrival_order
                .retain(|(s, a, t)| s != &session_id || a != &agent_id || t != &evicted);
        }
        self.agent_arrival_order
            .push_back((session_id, agent_id, task_id));
        true
    }

    /// 认领并移除 `(session_id, agent_id)` 名下的全部待处理结果（最早优先）。
    fn claim_agent_background_results(
        &mut self,
        session_id: &str,
        agent_id: &str,
    ) -> Vec<BackgroundResult> {
        let Some(results) = self
            .agent_partitions
            .remove(&(session_id.to_string(), agent_id.to_string()))
        else {
            return Vec::new();
        };
        self.agent_arrival_order
            .retain(|(s, a, _)| s != session_id || a != agent_id);
        results
    }

    /// 丢弃 subagent 未消费的结果，并把该 agent 标记为已退出（迟到结果被丢弃）。
    /// 返回被丢弃的结果条数。
    fn discard_agent_background_results(&mut self, session_id: &str, agent_id: &str) -> usize {
        let dropped = self
            .agent_partitions
            .remove(&(session_id.to_string(), agent_id.to_string()))
            .map_or(0, |results| results.len());
        self.agent_arrival_order
            .retain(|(s, a, _)| s != session_id || a != agent_id);
        if self.discarded_agents.insert(agent_id.to_string()) {
            self.discarded_agent_order.push_back(agent_id.to_string());
            while self.discarded_agent_order.len() > BACKGROUND_AGENT_TOMBSTONE_CAPACITY {
                if let Some(expired) = self.discarded_agent_order.pop_front() {
                    self.discarded_agents.remove(&expired);
                }
            }
        }
        dropped
    }
```

> agent_id 是进程内 UUID（`AgentExecutionContext`），全局唯一，因此墓碑只看 `agent_id`，不复合 session。

4e. `snapshot_all` 与 `snapshot_for_session` 都**只暴露 root 结果**：agent 结果不进入任何 UI 可查询的快照（`GET /api/v1/background/results` 只服务 root session 的 UI 展示；UI 协议保持不变，不新增 agent 字段）：

```rust
    // snapshot_all / snapshot_for_session 维持既有实现（只读 by_session / arrival_order），
    // 不追加 agent_partitions。
```

5f. 测试必须钉住「agent 结果不得发送 `ResultReady`」这条全局约束（当前 tests 只覆盖了 `prepare_background_continuation`，闸门失效也不会变红）：
- 在 `src/daemon/state.rs` 的 `background_inbox_lifecycle_tests` 中新增测试：构造 `DaemonState`（或直接取 `background_scheduler_rx`），`record_background_result(agent_result)` 后从 `background_scheduler_rx` 的 receiver `try_recv()` 断言队列为空；对 root 结果断言收到 `BackgroundSchedulerEvent::ResultReady`。
- 若 `DaemonState::new` 已把 receiver 存在 `background_scheduler_rx: Mutex<Option<...>>`，测试可直接 `state.background_scheduler_rx.lock().unwrap().take()` 后调用 `state.record_background_result(...)`，再 `try_recv()`；注意 `start_background_continuation_scheduler` 若已启动会消费该 receiver，测试中不要启动 scheduler。

- [x] **Step 5: 实现路由判定并改两个 `ResultReady` 发送点**

5a. 在 `retain_and_broadcast_background_result` 上方新增：

```rust
/// 一条新保留结果的路由归属。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResultRoute {
    /// root 结果（`agent_id == None`）：可以唤醒该 session 的 continuation 调度。
    Root,
    /// subagent 结果：只能被该 subagent 的 loop 认领，绝不唤醒 root continuation。
    Agent,
}
```

5b. 把 `retain_and_broadcast_background_result` 的返回类型由 `bool` 改为 `Option<ResultRoute>`：

```rust
async fn retain_and_broadcast_background_result(
    inbox: &RwLock<BackgroundResultInbox>,
    hub: &crate::daemon::global_events::GlobalEventHub,
    seq_counter: &AtomicU64,
    result: BackgroundResult,
) -> Option<ResultRoute> {
    // 路由判定必须与 `BackgroundResultInbox::enqueue` 的分区判定一致：空 agent_id
    // 视为未填写归属（root）。
    let route = if result
        .agent_id
        .as_deref()
        .is_some_and(|agent_id| !agent_id.is_empty())
    {
        ResultRoute::Agent
    } else {
        ResultRoute::Root
    };
    if !inbox.write().await.enqueue(result.clone()) {
        return None;
    }
    // 只有 root 结果才广播：全局 `background_result` 事件与 `/api/v1/background/results`
    // 快照的消费端（web continuation observer、TUI 通知、session 任务面板）都按
    // session_id 过滤，subagent 结果发给它们会让 root session 被误当成有 continuation。
    // agent 结果只留在 agent 分区里，由该 subagent 自己的 loop 认领。
    if route == ResultRoute::Root {
        let event = crate::daemon::global_events::GlobalEvent {
            seq: seq_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            kind: crate::daemon::global_events::GlobalEventKind::BackgroundResult,
            data: serde_json::json!({ "result": result }),
        };
        // No subscribers is normal; ignore the error (same as broadcast_global).
        let _ = hub.send(event);
    }
    Some(route)
}
```

5c. `DaemonState::new` 的 hook 消费任务（~L890）：

```rust
                while let Some(result) = rx.recv().await {
                    let session_id = result.session_id.clone();
                    // 只有 root 结果才唤醒 continuation 调度；subagent 结果由该
                    // subagent 自己的 loop 认领，不得触发主 agent 的 turn。
                    if retain_and_broadcast_background_result(&inbox, &hub, &seq, result).await
                        == Some(ResultRoute::Root)
                    {
                        if let Some(session_id) = session_id {
                            let _ = scheduler.send(
                                crate::daemon::run_loop::BackgroundSchedulerEvent::ResultReady {
                                    session_id,
                                },
                            );
                        }
                    }
                }
```

5d. `DaemonState::record_background_result`（~L1518）：

```rust
    pub async fn record_background_result(&self, result: BackgroundResult) -> bool {
        let session_id = result.session_id.clone();
        let route = retain_and_broadcast_background_result(
            &self.background_result_inbox,
            &self.global_event_hub,
            &self.global_seq_counter,
            result,
        )
        .await;
        if route == Some(ResultRoute::Root) {
            if let Some(session_id) = session_id {
                let _ = self.background_scheduler_tx.send(
                    crate::daemon::run_loop::BackgroundSchedulerEvent::ResultReady { session_id },
                );
            }
        }
        route.is_some()
    }
```

5e. `DaemonState` 新增两个薄封装（放在 `claim_background_results_for_session` 之后）：

```rust
    /// 认领某个 subagent 名下已完成的 background 结果（认领即移除）。
    pub(crate) async fn claim_agent_background_results(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> Vec<BackgroundResult> {
        self.background_result_inbox
            .write()
            .await
            .claim_agent_background_results(session_id, agent_id)
    }

    /// 丢弃某个 subagent 未消费的结果，并阻断其迟到结果（退出清理用）。
    pub(crate) async fn discard_agent_background_results(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> usize {
        self.background_result_inbox
            .write()
            .await
            .discard_agent_background_results(session_id, agent_id)
    }
```

> `prepare_background_continuation` **不修改**：它依赖 `has_pending_background_results` / `claim_background_results_for_session`，二者只见 `by_session`（root）。

- [x] **Step 6: 运行测试确认通过（GREEN）**

Run: `cargo test --lib daemon::state::background_inbox_lifecycle_tests -- --nocapture`
Expected: PASS（新旧用例全绿）。

Run: `cargo test --lib daemon::run_loop::tests -- --nocapture`
Expected: PASS（含新增 2 个 + 既有 continuation 用例）。

Run: `cargo test --lib daemon`
Expected: 全 PASS。

- [x] **Step 7: Commit**

```bash
git add src/daemon/state.rs src/daemon/run_loop.rs
git commit -m "feat(daemon): partition background results by (session, agent)"
```

archived-with: 2026-12-21-fix-background-result-routing
---

### Task 3: BackgroundManager 任务跟踪与 cancel_agent_tasks

**Files:**
- Modify: `src/tools/execution/background.rs`（`AgentTaskHandle`、`BackgroundManager.running_tasks`、`spawn_for_session` 注册/自清理、`cancel_agent_tasks`、进程组终止、测试）
- Modify: `src/sandbox/mod.rs`（`SandboxManager::execute` 改为在独立进程组中运行，取消/abort 时对整组 kill）
- Modify: `src/sandbox/backends/{macos,linux,none,windows}.rs` 与 `backends/mod.rs`（spawn 的子进程设置独立进程组；Windows 用 Job Object 已有机制或保持直接子进程语义）
- Modify: `src/sandbox/backends/mod.rs`（`shell_command_captured` / 直连路径：background 任务需要独立进程组）

**Interfaces:**
- Consumes: `spawn_for_session(..., agent_id: Option<String>)`（Task 1）
- Produces:
  - `struct AgentTaskHandle { agent_id: String, abort: tokio::task::AbortHandle, pgid: Arc<std::sync::Mutex<Option<i32>>> }`（私有；`pgid` 在 Unix 上为子进程 PID/PGID，其他平台为 `None`）
  - `BackgroundManager.cancel_agent_tasks(&self, agent_id: &str) -> usize`（返回被 abort 的任务数；Unix 上同时 `kill(-pgid, SIGKILL)` 终止整组）
  - 供 Task 4 消费：`AgentBackgroundResults::cancel_tasks` 的实现体 `self.background_manager.cancel_agent_tasks(agent_id);`
- 进程组辅助：`#[cfg(unix)] fn kill_process_group(pgid: i32)`（私有）— 仅当 `pgid > 0` 且不等于当前进程组时发 `libc::kill(-pgid, SIGKILL)`。

- [x] **Step 1: 写失败测试（cancel_agent_tasks 3 个）**

在 `src/tools/execution/background.rs` 的 `mod tests` 末尾追加：

```rust
    /// 取消某 agent 的运行中任务：只 abort 它的，兄弟 agent 的继续运行，
    /// 且被 abort 的命令（含孙进程）真的被终止、不投递结果。
    #[tokio::test]
    async fn cancel_agent_tasks_aborts_only_that_agents_tasks() {
        let manager = Arc::new(BackgroundManager::new());
        let marker_dir = tempfile::tempdir().expect("tempdir");
        let marker = marker_dir.path().join("child-1-survived");
        // 命令写一个标记文件：若 abort 只杀了 sh 而孙进程继续跑，标记文件会出现。
        let cmd = format!("sleep 1; touch {}", marker.display());
        manager
            .spawn_for_session(
                &cmd,
                30,
                EffectiveMode::Yolo,
                None,
                Some("session-a".to_string()),
                Some("child-1".to_string()),
            )
            .await
            .expect("spawn child-1 task");
        manager
            .spawn_for_session(
                "sleep 30",
                30,
                EffectiveMode::Yolo,
                None,
                Some("session-a".to_string()),
                Some("child-2".to_string()),
            )
            .await
            .expect("spawn child-2 task");

        assert_eq!(manager.cancel_agent_tasks("child-1"), 1);
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(
            !marker.exists(),
            "被取消的命令（含孙进程）必须真的被终止，而不是只杀掉 sh 包装进程"
        );
        assert!(
            manager.drain_results().await.is_empty(),
            "被 abort 的任务不得投递结果"
        );
        assert_eq!(
            manager.cancel_agent_tasks("child-1"),
            0,
            "取消后跟踪条目必须已移除"
        );
        // 兄弟 agent 的任务未受影响，仍在跟踪中。
        assert_eq!(manager.cancel_agent_tasks("child-2"), 1);
    }

    /// root 任务（agent_id = None）不进入 agent 跟踪表，取消任何 agent 都不影响它。
    #[tokio::test]
    async fn cancel_agent_tasks_never_touches_root_tasks() {
        let manager = Arc::new(BackgroundManager::new());
        manager
            .spawn_for_session(
                "echo root",
                30,
                EffectiveMode::Yolo,
                None,
                Some("session-a".to_string()),
                None,
            )
            .await
            .expect("spawn root task");

        assert_eq!(manager.cancel_agent_tasks("child-1"), 0);
        let result = wait_for_result(&manager).await;
        assert_eq!(result.agent_id, None);
    }

    /// 完成的 agent 任务会自行移除跟踪条目（不会留下已完成句柄）。
    #[tokio::test]
    async fn finished_agent_task_releases_its_tracking_entry() {
        let manager = Arc::new(BackgroundManager::new());
        manager
            .spawn_for_session(
                "echo done",
                30,
                EffectiveMode::Yolo,
                None,
                Some("session-a".to_string()),
                Some("child-1".to_string()),
            )
            .await
            .expect("spawn");

        let result = wait_for_result(&manager).await;
        assert_eq!(result.agent_id.as_deref(), Some("child-1"));
        assert_eq!(
            manager.cancel_agent_tasks("child-1"),
            0,
            "已完成的任务不应再被跟踪"
        );
    }
```

- [x] **Step 2: 运行测试确认失败（cancel_agent_tasks RED）**

Run: `cargo test --lib tools::execution::background::tests::cancel_agent_tasks -- --nocapture`
Expected: 编译失败 —— 无 `cancel_agent_tasks`。

- [x] **Step 3: 实现任务跟踪与取消**

3a. 新增结构（放在 `ResultHook` 类型别名之后）：

```rust
/// 一个运行中的 background 任务：归属 agent 与 abort 句柄。
///
/// 只有 subagent 归属的任务（`agent_id = Some(_)`）才登记：root 任务永远不会
/// 被取消，无需跟踪。每个 subagent 退出时都会调用 `cancel_agent_tasks`，因此
/// 极端情况下残留的已完成条目也一定会被回收。
struct AgentTaskHandle {
    agent_id: String,
    abort: tokio::task::AbortHandle,
}
```

3b. `BackgroundManager` 增加字段并在 `new()` 初始化：

```rust
    /// 运行中的 subagent 归属任务：task_id -> (agent, abort handle)。
    /// std::sync::Mutex：仅在登记/取消/自清理时短暂持有，不跨 `.await`。
    running_tasks: Arc<std::sync::Mutex<HashMap<String, AgentTaskHandle>>>,
```

```rust
            running_tasks: Arc::new(std::sync::Mutex::new(HashMap::new())),
```

（顶部 import 补 `use std::collections::HashMap;`。）

3c. `spawn_for_session`：`tokio::spawn` 前准备跟踪用的 clone 与 map 句柄：

```rust
        let running_tasks = self.running_tasks.clone();
        let task_id_for_cleanup = task_id.clone();
        let tracked_agent_id = agent_id.clone();
```

`tokio::spawn` 改为接收其返回的 `JoinHandle`（原来直接 `tokio::spawn(async move { ... });`，现改为 `let handle = tokio::spawn(async move { ... });`），并把任务体的最后两步改成「先自清理跟踪条目，再投递结果」（顺序关键：结果一旦可见，跟踪条目必须已清理）。任务体结尾改为：

```rust
            // 自清理：先移除跟踪条目，再投递结果，这样结果可见时条目一定已消失。
            if tracked_agent_id.is_some() {
                running_tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&task_id_for_cleanup);
            }
            Self::deliver_result(&results, &result_hook, final_result).await;
        });  // ← 这一行即 `let handle = tokio::spawn(async move { ... });` 的收尾

        // 登记到 agent 跟踪表：只有 subagent 归属的任务会被取消。已结束的任务
        // 不登记（其结果路径已越过自清理）。
        if let Some(agent_id) = agent_id {
            let abort = handle.abort_handle();
            let mut tasks = self
                .running_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !abort.is_finished() {
                tasks.insert(task_id.clone(), AgentTaskHandle { agent_id, abort });
            }
        }

        Ok(task_id)
```

> 注意：`task_id` 必须先 `clone()` 再 move 进 `tasks.insert(...)`（上面已写 `task_id.clone()`），否则最后的 `Ok(task_id)` 无法使用。`agent_id` 在登记处按值 move（此前已用 `agent_id.clone()` 生成 `tracked_agent_id`），循环内不再使用。

3d. 新增 `cancel_agent_tasks`（放在 `push_subagent_result` 之前或 `drain_results` 附近）：

```rust
    /// 终止 `agent_id` 名下仍在运行的 background 任务，返回被 abort 的任务数。
    ///
    /// 已完成（`is_finished`）的条目只回收不计数；它们的 future 已经越过
    /// 提交结果的路径，abort 不再有意义。abort 掉的 future 不会走到
    /// `deliver_result`，因此不会产生结果。
    pub fn cancel_agent_tasks(&self, agent_id: &str) -> usize {
        let mut aborted = 0;
        let mut tasks = self
            .running_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let owned: Vec<String> = tasks
            .iter()
            .filter(|(_, handle)| handle.agent_id == agent_id)
            .map(|(task_id, _)| task_id.clone())
            .collect();
        for task_id in owned {
            if let Some(handle) = tasks.remove(&task_id) {
                if handle.abort.is_finished() {
                    continue;
                }
                handle.abort.abort();
                aborted += 1;
            }
        }
        aborted
    }
```

3e. 无需改动 `src/daemon/state.rs`：`DaemonAgentBackgroundResults::cancel_tasks` 会在 Task 4 Step 6 直接委托给本任务的 `cancel_agent_tasks`（Task 3 先落地，委托一写即通）。
3f. **进程组级终止（人类裁决扩展范围）**：`abort()` 只取消 tokio 任务并 drop `Child`，`kill_on_drop` 的 `Child::kill` 只对直接子进程（`sh` / 沙箱包装进程）发 SIGKILL，真正的命令是孙进程，会被 reparent 到 PID 1 继续运行。必须在 Unix 上把每个 background 任务放进自己的进程组，取消时对整组 kill：

- 直连路径（`src/tools/execution/background.rs` 的 `shell_command_captured(&cmd_inner)` 之后）：
  ```rust
  #[cfg(unix)]
  cmd.process_group(0);
  ```
  `process_group(0)` 使 `sh` 成为新进程组组长（PGID = 子进程 PID），其派生的所有孙进程继承同一 PGID。
- 沙箱后端 spawn（`src/sandbox/backends/{macos,linux,none}.rs` 的 `cmd.spawn()` 之前，以及 `backends/windows.rs` 的 `#[cfg(not(windows))]` 分支）：同样加 `#[cfg(unix)] cmd.process_group(0);`。不要在 `shell_command_captured` 里统一加——那会改变所有 shell 调用（含 run_shell_command / session_manager）的进程组语义，超出本任务范围。只在 background 直连路径 + 沙箱 spawn 这些 background 会用到的路径加。
  - 但直连路径 `background.rs:292` 使用 `shell_command_captured` 返回的 Command；在调用处 `#[cfg(unix)] cmd.process_group(0);` 即可，无需改 `shell_command_captured`。
- 记录 PGID：`AgentTaskHandle` 增加字段 `pgid: Option<i32>`（Unix 上为 spawn 时取到的 `child_pid`，即 PGID；其他平台 `None`）。由于 `tokio::spawn` 之后 task 内部才 spawn 子进程，PGID 在任务体内部捕获，因此需要与外部共享：用 `Arc<std::sync::Mutex<Option<i32>>>` 或把 `AgentTaskHandle` 拆成外层注册 + 内层更新。最小方案：给 `spawn_for_session` 的 task 体传入一个 `Arc<std::sync::Mutex<Option<i32>>>`（`pgid_slot`），在子进程 spawn 成功后写入 `child.id() as i32`；`AgentTaskHandle` 持有这个 `Arc`，`cancel_agent_tasks` 读取它。
  - 沙箱路径 `SandboxManager::execute` 内部 `spawn` 后丢弃了 `SandboxedChild`；为拿到 PID 需给 `SandboxManager`/`SandboxedChild` 增加可访问的 pid 或在 `execute` 期间回调/返回。**最小侵入**：给 `SandboxManager::spawn` 已有返回 `SandboxedChild { child }`，`execute()` 内部 `child.child.id()` 可直接拿到；在 `SandboxManager::execute` 中把 pid 通过一个可选 `on_spawn: Option<&(dyn Fn(u32) + Send + Sync)>` 回调传出，或新增 `execute_with_pid`。选择改动面最小的方式，但不得改变 `execute` 既有调用点的签名行为（可用新方法 `execute_with_pid`，`execute` 委托它传 `None`）。
  - Windows：不实现进程组（Job Object 已有 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，但仅在 WindowsBackend 使用且 background 直连路径无 Job）；`cancel_agent_tasks` 在 Windows 保持现有 `abort()` 行为（`pgid = None`），注释说明限制。
- `cancel_agent_tasks` 取消时：先 `abort.abort()`，再对已记录的 PGID 发 `libc::kill(-pgid, libc::SIGKILL)`（Unix，`#[cfg(unix)]`，且 `pgid > 0`，`pgid != 自身进程组`，避免误杀父进程组）。也保留 `Child::kill` 由 `kill_on_drop` 兜底。
  - 注意安全：PGID 可能已被系统复用（进程已退出且 pid 被复用）。只在任务尚未 `is_finished()` 时 kill 组；若任务已结束只回收条目不 kill。记录 pgid 时同时记录 `abort.is_finished()` 检查，减少窗口。
- 更新注释：`cancel_agent_tasks` 文档说明 Unix 上终止整个进程组、Windows 上依赖直接子进程 kill（已知限制）。

- [x] **Step 4: 运行测试确认通过（cancel_agent_tasks GREEN）**

Run: `cargo test --lib tools::execution::background::tests -- --nocapture`
Expected: PASS（新增 3 个 + 既有用例）。

Run: `cargo test --lib tools::execution`
Expected: 全 PASS。

- [x] **Step 5: Commit**

```bash
git add src/tools/execution/background.rs
git commit -m "feat(background): abort a subagent's running background tasks on exit"
```

archived-with: 2026-12-21-fix-background-result-routing
---

### Task 4: subagent 接收自身的 background 结果并在退出时清理

**Files:**
- Create: `src/teams/agent_background_results.rs`
- Modify: `src/teams/mod.rs`（模块声明 + `pub use`）
- Modify: `src/teams/subagent_loop.rs`（`MailboxInbox` ~L1225 附近新增 `SubagentInbox`；`run_subagent_loop_with_permissions` 签名 ~L1417；inbox 装配 ~L1573-1601；测试模块 ~L1753+）
- Modify: `src/tools/meta/task.rs`（结构体字段 ~L110-135、`new` ~L137、builder ~L180-240、两处调用 432 / 1050）
- Modify: `src/tools/meta/run_script.rs:182,241`、`src/tools/meta/rlm/pipeline.rs:368,450,734`（补 `None`）
- Modify: `src/daemon/state.rs`（`DaemonState::new`，新增 `DaemonAgentBackgroundResults` 并注入 `TaskTool`）

**Interfaces:**
- Consumes: `BackgroundResult`、`BackgroundManager::format_notification(&[BackgroundResult]) -> Option<String>`（均为 Task 1/2 之后既有）、`BackgroundManager::cancel_agent_tasks(&self, agent_id: &str) -> usize`（Task 3）、`DaemonState::background_result_inbox`（Task 2 后的 agent 分区）
- Produces:
  - `pub trait AgentBackgroundResults: Send + Sync { async fn claim(&self, session_id: &str, agent_id: &str) -> Vec<BackgroundResult>; async fn cancel_tasks(&self, agent_id: &str); async fn discard(&self, session_id: &str, agent_id: &str); }`（`crate::teams::AgentBackgroundResults`）
  - `struct SubagentInbox { mailbox: Option<MailboxInbox>, background: Option<Arc<dyn AgentBackgroundResults>>, session_id: String, agent_id: String }`（`impl InboxPort`）
  - `run_subagent_loop_with_permissions(..., origin_turn_id: Option<String>, background_result_source: Option<Arc<dyn crate::teams::AgentBackgroundResults>>)`（**17 参**，新增末尾参数）
  - `pub(crate) struct DaemonAgentBackgroundResults`（实现 `AgentBackgroundResults`；`cancel_tasks` 委托 Task 3 的 `cancel_agent_tasks`）
  - `TaskTool::with_agent_background_results(mut self, source: Arc<dyn AgentBackgroundResults>) -> Self`
  - `async fn cleanup_agent_background(source: Option<Arc<dyn AgentBackgroundResults>>, session_id: &str, agent_id: &str)`（模块私有）

- [x] **Step 1: 创建 trait 文件**

`src/teams/agent_background_results.rs`：

```rust
//! Subagent 归属的 background 结果来源（daemon 注入的 seam）。
//!
//! subagent loop 每轮顶部通过 `InboxPort` 领取自己的结果，退出时取消自己的
//! 后台任务并丢弃未消费结果。daemon 注入基于 `DaemonState` agent 分区的实现；
//! headless CLI / 测试不注入（`None`），loop 退回仅 mailbox 的既有行为。

use crate::tools::execution::background::BackgroundResult;
use async_trait::async_trait;

/// 单个 subagent 的 background 结果读写与清理入口。
#[async_trait]
pub trait AgentBackgroundResults: Send + Sync {
    /// 认领并移除 `(session_id, agent_id)` 名下的待处理结果（最早优先）。
    async fn claim(&self, session_id: &str, agent_id: &str) -> Vec<BackgroundResult>;

    /// 终止 `agent_id` 名下仍在运行的 background 任务。
    async fn cancel_tasks(&self, agent_id: &str);

    /// 丢弃 `(session_id, agent_id)` 未消费的结果，并阻断其迟到结果。
    async fn discard(&self, session_id: &str, agent_id: &str);
}
```

`src/teams/mod.rs`：模块列表加 `pub mod agent_background_results;`，导出区加

```rust
pub use agent_background_results::AgentBackgroundResults;
```

- [x] **Step 2: 写失败测试（SubagentInbox + 退出清理）**

在 `src/teams/subagent_loop.rs` 的 `mod tests` 内追加（`use super::*;` 已存在）：

```rust
    /// 记录型 `AgentBackgroundResults` 替身：固定结果表 + 调用顺序日志。
    #[derive(Default)]
    struct RecordingBackgroundResults {
        results: Mutex<HashMap<(String, String), Vec<BackgroundResult>>>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl crate::teams::AgentBackgroundResults for RecordingBackgroundResults {
        async fn claim(&self, session_id: &str, agent_id: &str) -> Vec<BackgroundResult> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(format!("claim:{session_id}:{agent_id}"));
            self.results
                .lock()
                .expect("results lock")
                .get(&(session_id.to_string(), agent_id.to_string()))
                .cloned()
                .unwrap_or_default()
        }

        async fn cancel_tasks(&self, agent_id: &str) {
            self.calls
                .lock()
                .expect("calls lock")
                .push(format!("cancel:{agent_id}"));
        }

        async fn discard(&self, session_id: &str, agent_id: &str) {
            self.calls
                .lock()
                .expect("calls lock")
                .push(format!("discard:{session_id}:{agent_id}"));
        }
    }

    fn bg_result(task_id: &str, agent_id: Option<&str>) -> BackgroundResult {
        BackgroundResult {
            task_id: task_id.to_string(),
            session_id: Some("session-a".to_string()),
            agent_id: agent_id.map(str::to_string),
            result_type: "command".to_string(),
            command: "sleep 1".to_string(),
            stdout: format!("output of {task_id}"),
            stderr: String::new(),
            exit_code: Some(0),
            success: true,
            duration_ms: None,
            sandbox_bypassed: false,
            permission_mode: None,
            sandbox_level: None,
        }
    }

    /// subagent 的 inbox 只注入自己的 background 结果，兄弟 agent 拿不到。
    #[tokio::test]
    async fn subagent_inbox_injects_only_its_own_background_results() {
        let source = Arc::new(RecordingBackgroundResults::default());
        source.results.lock().expect("results lock").insert(
            ("session-a".to_string(), "child-1".to_string()),
            vec![bg_result("bg_1", Some("child-1"))],
        );

        let own = SubagentInbox {
            mailbox: None,
            background: Some(source.clone()),
            session_id: "session-a".to_string(),
            agent_id: "child-1".to_string(),
        };
        let messages = own.drain().await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
        let body = messages[0].content.clone().expect("background note content");
        assert!(body.contains("bg_1"), "note must name the task: {body}");

        let sibling = SubagentInbox {
            mailbox: None,
            background: Some(source.clone()),
            session_id: "session-a".to_string(),
            agent_id: "child-2".to_string(),
        };
        assert!(
            sibling.drain().await.is_empty(),
            "同 session 的兄弟 agent 不得看到 child-1 的结果"
        );
        assert_eq!(
            source.calls.lock().expect("calls lock").as_slice(),
            &[
                "claim:session-a:child-1".to_string(),
                "claim:session-a:child-2".to_string()
            ]
        );
    }

    /// 没有 mailbox 也没有结果时不注入任何消息（不污染 history）。
    #[tokio::test]
    async fn subagent_inbox_is_silent_without_mailbox_and_results() {
        let source = Arc::new(RecordingBackgroundResults::default());
        let inbox = SubagentInbox {
            mailbox: None,
            background: Some(source),
            session_id: "session-a".to_string(),
            agent_id: "child-1".to_string(),
        };
        assert!(inbox.drain().await.is_empty());
    }

    /// mailbox 消息先注入，background 结果随后（顺序稳定且都来自组合 inbox）。
    #[tokio::test]
    async fn subagent_inbox_returns_mailbox_messages_before_background_results() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("child-1.jsonl");
        Mailbox::new(path.clone())
            .send(&TeamMessage::Message {
                from: "peer".to_string(),
                to: "child-1".to_string(),
                content: "ping".to_string(),
                timestamp: chrono::Utc::now().to_rfc3339(),
            })
            .await
            .expect("seed mailbox");

        let source = Arc::new(RecordingBackgroundResults::default());
        source.results.lock().expect("results lock").insert(
            ("session-a".to_string(), "child-1".to_string()),
            vec![bg_result("bg_7", Some("child-1"))],
        );

        let inbox = SubagentInbox {
            mailbox: Some(MailboxInbox::for_test(path)),
            background: Some(source),
            session_id: "session-a".to_string(),
            agent_id: "child-1".to_string(),
        };
        let messages = inbox.drain().await;
        assert_eq!(messages.len(), 2);
        assert!(messages[0]
            .content
            .as_deref()
            .expect("mailbox note")
            .contains("team-inbox"));
        assert!(messages[1].content.as_deref().expect("bg note").contains("bg_7"));
    }

    /// 退出清理：先取消该 agent 的运行中任务，再丢弃未消费结果（顺序敏感）。
    #[tokio::test]
    async fn exit_cleanup_cancels_then_discards_agent_background_state() {
        let source = Arc::new(RecordingBackgroundResults::default());
        cleanup_agent_background(
            Some(source.clone() as Arc<dyn crate::teams::AgentBackgroundResults>),
            "session-a",
            "child-1",
        )
        .await;
        assert_eq!(
            source.calls.lock().expect("calls lock").as_slice(),
            &[
                "cancel:child-1".to_string(),
                "discard:session-a:child-1".to_string()
            ]
        );
    }

    /// 未注入来源（headless / 测试）时清理是空操作，不得 panic 或改名任何参数。
    #[tokio::test]
    async fn exit_cleanup_is_a_noop_without_injected_source() {
        cleanup_agent_background(None, "session-a", "child-1").await;
    }
```

- [x] **Step 3: 运行测试确认失败（subagent inbox RED）**

Run: `cargo test --lib teams::subagent_loop::tests::subagent_inbox -- --nocapture`
Expected: 编译失败 —— 无 `SubagentInbox`、`MailboxInbox::for_test`、`cleanup_agent_background`。

- [x] **Step 4: 实现 SubagentInbox / cleanup / 装配**

4a. 顶部 import 追加（`BackgroundResult` 仅在测试模块用到，放测试模块内以免 non-test 构建出现 unused import 触发 `clippy -D warnings`）：

```rust
use crate::teams::agent_background_results::AgentBackgroundResults;
use crate::tools::execution::background::BackgroundManager;
```

并在 `mod tests` 的 `use` 区补 `use crate::tools::execution::background::BackgroundResult;`。

4b. 在 `impl InboxPort for MailboxInbox` 之后新增：

```rust
/// subagent loop 的组合 inbox：先 drain 同级 mailbox，再认领该 agent 自己的
/// background 结果（`BackgroundManager::format_notification` 格式化）。
///
/// 与 root 侧的 background continuation 注入同构（`user` 角色消息），但严格
/// 限定在 `(session_id, agent_id)` 分区内，兄弟 agent 与 root 都看不到。
struct SubagentInbox {
    mailbox: Option<MailboxInbox>,
    background: Option<Arc<dyn AgentBackgroundResults>>,
    session_id: String,
    agent_id: String,
}

#[async_trait]
impl InboxPort for SubagentInbox {
    async fn drain(&self) -> Vec<crate::api::ChatMessage> {
        let mut out = match &self.mailbox {
            Some(mailbox) => mailbox.drain().await,
            None => Vec::new(),
        };
        if let Some(source) = &self.background {
            let results = source.claim(&self.session_id, &self.agent_id).await;
            if let Some(note) = BackgroundManager::format_notification(&results) {
                out.push(crate::api::ChatMessage::user(note));
            }
        }
        out
    }
}

/// subagent 退出（正常结束 / 取消 / 超时 / 失败）时清理它的 background 足迹：
/// 终止仍在运行的后台任务，再丢弃未消费结果（先取消再丢弃，避免取消前
/// 落地的新结果被留下）。未注入来源时为空操作。
async fn cleanup_agent_background(
    source: Option<Arc<dyn AgentBackgroundResults>>,
    session_id: &str,
    agent_id: &str,
) {
    let Some(source) = source else {
        return;
    };
    source.cancel_tasks(agent_id).await;
    source.discard(session_id, agent_id).await;
}
```

4c. 测试专用构造器（放在 `impl MailboxInbox` 之后，与 `#[cfg(test)] impl NullEventSink` 风格一致）：

```rust
#[cfg(test)]
impl MailboxInbox {
    /// 仅测试用：在显式路径上打开 mailbox，避免触碰进程 cwd 下的 `.team/inbox`。
    fn for_test(path: std::path::PathBuf) -> Self {
        Self {
            mailbox: Mailbox::new(path),
            name: "test".to_string(),
            cancellation: tokio_util::sync::CancellationToken::new(),
            pending_approvals: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}
```

4d. `run_subagent_loop_with_permissions` 签名末尾追加参数：

```rust
    transcript_store: Option<Arc<crate::transcript::SubagentTranscriptStore>>,
    origin_turn_id: Option<String>,
    background_result_source: Option<Arc<dyn crate::teams::AgentBackgroundResults>>,
) -> Result<String, SubagentError> {
```

4e. inbox 装配处（~L1573）改为组合 inbox：

```rust
    let mailbox = MailboxInbox::for_agent(
        context.agent_id.as_str(),
        context.cancellation.clone(),
        pending_approvals.clone(),
    );
    let inbox = SubagentInbox {
        mailbox,
        background: background_result_source.clone(),
        session_id: context.session_id.as_str().to_string(),
        agent_id: context.agent_id.as_str().to_string(),
    };
    let mut state = LoopTurnState::default();
    let mut stuck = StuckDetector::new();

    let loop_future = run_agent_loop(RunLoopArgs {
        // …（其余字段不变）
        hooks: LoopHooks {
            // …（其余字段不变）
            inbox: Some(&inbox as &dyn InboxPort),
            session: None,
        },
        system_messages: &system_messages,
    });
```

4f. 退出清理：在 `tokio::select!` 得到 `result` 之后、`if let Some(sink) = trace_sink` 之前插入：

```rust
    // subagent 终止（正常/取消/超时/失败）：清理它的 background 足迹，
    // 未消费结果一律丢弃，绝不泄漏到父 session 的后续 turn。
    cleanup_agent_background(
        background_result_source,
        context.session_id.as_str(),
        context.agent_id.as_str(),
    )
    .await;
```

4g. `src/tools/meta/task.rs`：`TaskTool` 增加字段与 builder，两处 `run_subagent_loop_with_permissions` 调用末尾补 `self.agent_background_results.clone()`：

```rust
    /// daemon 注入的 subagent background 结果来源（`None` = 未注入，退回仅 mailbox）。
    agent_background_results: Option<Arc<dyn crate::teams::AgentBackgroundResults>>,
```

```rust
        Self {
            // …既有字段
            agent_background_results: None,
        }
```

```rust
    /// 注入 daemon 的 subagent background 结果来源（agent 分区认领 + 退出清理）。
    pub fn with_agent_background_results(
        mut self,
        source: Arc<dyn crate::teams::AgentBackgroundResults>,
    ) -> Self {
        self.agent_background_results = Some(source);
        self
    }
```

在 `execute_fallback_sync`（~L432）与 spawn 闭包（~L1050）两处调用中，闭包需先 `let agent_background_results_bg = self.agent_background_results.clone();`，然后把 `agent_background_results_bg,` 追加到参数表末尾。

4h. 其余调用点各补一个末尾参数 `None`：
- `src/tools/meta/run_script.rs:182`、`:241`
- `src/tools/meta/rlm/pipeline.rs:368`、`:450`、`:734`
- `src/teams/subagent_loop.rs:854`（interception-2 模型回退的 ghost leaf：`None`——ghost 有自己的 agent_id，不继承父 agent 的结果归属）

- [x] **Step 5: 运行测试确认通过（subagent inbox GREEN）**

Run: `cargo test --lib teams::subagent_loop::tests -- --nocapture`
Expected: PASS（新增 5 个 + 既有用例）。

Run: `cargo build --all-targets`
Expected: 编译通过（`None` 已补齐）。

- [x] **Step 6: 写 daemon 注入实现 + 失败测试**

6a. 先写测试。**必须**追加到 `src/daemon/state.rs` 的 `mod background_inbox_lifecycle_tests`（该模块已提供 `result_for_agent` / `result_for_session` 辅助函数与 `use super::*`）：

```rust
    /// daemon 注入实现：按 (session, agent) 认领/丢弃，且 root 快照看不到。
    #[tokio::test]
    #[serial_test::serial]
    async fn daemon_agent_background_results_claim_is_scoped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.keep();
        let state = DaemonState::new(AppState::new(settings)).await;
        let source = DaemonAgentBackgroundResults {
            inbox: state.background_result_inbox.clone(),
            background_manager: state.background_manager.clone(),
        };

        state
            .record_background_result(result_for_agent("bg_child", "session-a", "child-1"))
            .await;

        use crate::teams::AgentBackgroundResults as _;
        let claimed = source.claim("session-a", "child-1").await;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].task_id, "bg_child");
        assert!(source.claim("session-a", "child-2").await.is_empty());
        assert!(state
            .background_results_snapshot_for_session("session-a")
            .await
            .is_empty());
    }
```

Run: `cargo test --lib daemon::state::daemon_agent_background_results_claim_is_scoped -- --nocapture`
Expected: 编译失败 —— 无 `DaemonAgentBackgroundResults`。

6b. 实现（放在 `retain_and_broadcast_background_result` 上方或下方同一文件内）：

```rust
/// daemon 侧的 [`AgentBackgroundResults`](crate::teams::AgentBackgroundResults)
/// 实现：认领/丢弃 daemon inbox 的 agent 分区，并终止该 agent 的后台任务。
///
/// 直接持有 inbox 与 `BackgroundManager`（而不是 `DaemonState`），这样在
/// `DaemonState::new` 构造工具注册表时（`DaemonState` 尚未成形）即可注入。
pub(crate) struct DaemonAgentBackgroundResults {
    inbox: Arc<RwLock<BackgroundResultInbox>>,
    background_manager: Arc<BackgroundManager>,
}

#[async_trait::async_trait]
impl crate::teams::AgentBackgroundResults for DaemonAgentBackgroundResults {
    async fn claim(&self, session_id: &str, agent_id: &str) -> Vec<BackgroundResult> {
        self.inbox
            .write()
            .await
            .claim_agent_background_results(session_id, agent_id)
    }

    async fn cancel_tasks(&self, agent_id: &str) {
        self.background_manager.cancel_agent_tasks(agent_id);
    }

    async fn discard(&self, session_id: &str, agent_id: &str) {
        self.inbox
            .write()
            .await
            .discard_agent_background_results(session_id, agent_id);
    }
}
```

> `cancel_agent_tasks` 已在 Task 3 实现（`BackgroundManager::cancel_agent_tasks` 返回 `usize`，此处忽略返回值），因此本步骤直接编译通过、无占位。

6c. `DaemonState::new` 中注入（在 `background_result_inbox` 创建之后、`Arc::new_cyclic` 之前）：

```rust
        // daemon → subagent loop 的 background 结果来源（`TaskTool` 持有并透传）。
        let agent_background_results: Arc<dyn crate::teams::AgentBackgroundResults> =
            Arc::new(DaemonAgentBackgroundResults {
                inbox: background_result_inbox.clone(),
                background_manager: bg_manager.clone(),
            });
```

在 `TaskTool::new(...)` 的 builder 链末尾追加：

```rust
            .with_agent_background_results(agent_background_results.clone())
```

- [x] **Step 7: 运行测试确认通过（GREEN）**

Run: `cargo test --lib daemon::state::daemon_agent_background_results_claim_is_scoped -- --nocapture`
Expected: PASS。

Run: `cargo test --lib teams daemon`
Expected: 全 PASS。

- [x] **Step 8: Commit**

```bash
git add src/teams/agent_background_results.rs src/teams/mod.rs src/teams/subagent_loop.rs \
        src/tools/meta/task.rs src/tools/meta/run_script.rs src/tools/meta/rlm/pipeline.rs \
        src/daemon/state.rs
git commit -m "feat(teams): deliver a subagent's own background results to its loop"
```

archived-with: 2026-12-21-fix-background-result-routing
---

### Task 5: 收尾（校验 + 全量回归 + 文档）

**Files:**
- Modify: `openspec/changes/fix-background-result-routing/tasks.md`（勾选 1.1-5.2）
- Modify: `CHANGELOG.md`（`## Unreleased` 下的 `### Fixed (Subagent 结果回传)` 段）

**Interfaces:**
- Consumes: Task 1-4 的全部实现与测试
- Produces: 通过 strict 校验的 change、CI 级别的全量绿灯

- [x] **Step 1: openspec strict 校验**

Run: `openspec validate fix-background-result-routing --strict`
Expected: 通过（无 error；若报 delta spec 结构问题，按提示逐条修 `openspec/changes/fix-background-result-routing/specs/**/spec.md`，**不要**改动 requirement 语义）。

- [x] **Step 2: 勾选 tasks.md 并补 CHANGELOG**

把 `openspec/changes/fix-background-result-routing/tasks.md` 的 1.1 / 1.2 / 1.3 / 2.1 / 2.2 / 2.3 / 3.1 / 3.2 / 4.1 / 4.2 / 4.3 / 5.1 / 5.2 全部从 `- [ ]` 改为 `- [x]`。

在 `CHANGELOG.md` 的 `## Unreleased` → `### Fixed (Subagent 结果回传)` 段追加一条：

```markdown
- **subagent 的后台命令结果泄漏到主 agent**：`background` 工具在 subagent
  上下文里只带父 session、不带发起者身份，结果被注入父 session 的主 loop，
  subagent 自己永远看不到，且 subagent 结束后其后台任务仍在跑。现 `BackgroundResult`
  增加可选 `agent_id`（root 为 `None`，旧记录向后兼容），daemon 按
  `(session_id, agent_id)` 分区并只对 root 结果触发 continuation；subagent 在
  每轮顶部的组合 inbox 中认领自己的结果（`format_notification` 格式化注入），
  退出时 `cancel_agent_tasks` 终止其运行中任务并丢弃未消费结果。
```

- [x] **Step 3: 全量回归（CI 同款）**

Run: `cargo fmt -- --check`
Expected: 无输出（若 diff，先 `cargo fmt` 再复核）。

Run: `cargo clippy --all-targets -- -D warnings`
Expected: 零 warning。

Run: `cargo test --lib`
Expected: 全 PASS。

Run: `cargo test --all`
Expected: 全 PASS（含 `tests/integration` 的 daemon 用例；`daemon_background_continuation`、`daemon_global_events` 必须保持绿）。

- [x] **Step 4: Commit**

```bash
git add openspec/changes/fix-background-result-routing/tasks.md CHANGELOG.md
git commit -m "docs(fix-background-result-routing): complete tasks and record changelog"
```

archived-with: 2026-12-21-fix-background-result-routing
---

## Self-Review 记录

**1. Spec 覆盖核对：**

| delta spec 的 requirement / scenario | 覆盖任务 |
| --- | --- |
| `background-result-agent-routing` / background 结果携带发起 agent 身份（subagent → Some） | Task 1：`initiating_agent_id` + `subagent_context_result_carries_initiating_agent_id` |
| 同 requirement（root → None，行为一致） | Task 1：`root_context_result_has_no_agent_id` + `legacy_serialized_result_without_agent_id_is_root_owned`（旧记录视为 root） |
| background 结果按 agent 路由（不注入主 agent） | Task 2：`agent_owned_result_is_invisible_to_root_claims`、`retain_reports_route_by_agent_ownership`、`subagent_owned_result_never_starts_root_continuation` |
| 同 requirement（subagent 能收到自己的结果，精确匹配） | Task 4：`subagent_inbox_injects_only_its_own_background_results`、`subagent_inbox_returns_mailbox_messages_before_background_results`、`subagent_inbox_is_silent_without_mailbox_and_results`；Task 2：`agent_partitions_are_isolated_by_session_and_agent`；Task 4 Step 6：`daemon_agent_background_results_claim_is_scoped` |
| 同 requirement（root 行为不变） | Task 2：`root_and_subagent_results_route_independently` + 既有 root continuation 用例保持未改 |
| subagent 终止时清理其 background 任务（无泄漏） | Task 3：`cancel_agent_tasks_aborts_only_that_agents_tasks`、`cancel_agent_tasks_never_touches_root_tasks`、`finished_agent_task_releases_its_tracking_entry`；Task 4：`exit_cleanup_cancels_then_discards_agent_background_state`、`exit_cleanup_is_a_noop_without_injected_source`；Task 2：`discard_agent_partition_drops_unconsumed_and_late_results`（迟到结果丢弃） |
| `subagent-result-delivery`：后台命令结果不污染父 agent（不作为父 agent 的 subagent 结果/background continuation） | Task 1（归属）+ Task 2（不进 `by_session`，不进 `snapshot_for_session`，不发 `ResultReady`）+ Task 4（不在父 loop 的 inbox 中出现） |
| tasks.md 5.1 / 5.2 | Task 5 Step 1 / Step 3 |

**2. Placeholder 扫描：** 无 `TBD/TODO/实现细节待定`；每个代码步骤都给出了可直接粘贴的代码块与预期输出。任务顺序已调整为「Task 3 先落 `cancel_agent_tasks`，Task 4 再写委托」，因此没有任何步骤以「待后续任务实现」的空实现收尾。

**3. 类型一致性核对：**
- `spawn_for_session` 6 参（末位 `agent_id: Option<String>`）在 Task 1 Step 3c/3f/4、Task 3 Step 1 的测试调用中完全一致。
- `BackgroundResultInbox::claim_agent_background_results` / `discard_agent_background_results`（`&mut self`，同步）在 Task 2 Step 4d、`DaemonState` 封装（async，Task 2 Step 5e）、`DaemonAgentBackgroundResults`（async，Task 4 Step 6）三层同名。
- `ResultRoute::{Root, Agent}` 与 `retain_and_broadcast_background_result -> Option<ResultRoute>` 在 Task 2 Step 4e/5a/5b/5c/5d 与测试断言中一致。
- `AgentBackgroundResults::{claim, cancel_tasks, discard}` 在 Task 4 的测试 stub、`SubagentInbox::drain`、`cleanup_agent_background`、`DaemonAgentBackgroundResults` 中签名一致（全部 `&self` + `&str`）。
- `run_subagent_loop_with_permissions` 的 17 参在 Task 4 Step 4d、`task.rs` 两处、`run_script.rs` 两处、`rlm/pipeline.rs` 三处、`subagent_loop.rs:854` 一处全部补齐末尾参数。
- `cancel_agent_tasks(&self, agent_id: &str) -> usize` 在 Task 3 的实现与测试断言（1 / 0）、Task 4 `DaemonAgentBackgroundResults::cancel_tasks` 的忽略返回值调用中一致。
