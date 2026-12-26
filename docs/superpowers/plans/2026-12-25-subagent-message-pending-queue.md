---
change: subagent-message-pending-queue
design-doc: docs/superpowers/specs/2026-12-25-subagent-message-pending-queue-design.md
base-ref: 9fa77f4e409f79c990d0baf974482fca86383ae3
archived-with: 2026-12-26-subagent-message-pending-queue
---

# subagent-message-pending-queue Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让用户发给子代理的消息有身份、有回执、可删除：发送响应返回 `message_id`，子代理在轮边界消费后把 id 集合沿现有 progress 链透出，Web 与 TUI 各自维护按 `message_id` 键控的待投递队列并据此移出；两端都支持删除（daemon 真正从 inbox 移除该行）。

**Architecture:** daemon 为每条用户消息生成 uuid 并持久化到 inbox jsonl；`MailboxInbox::drain` 把本轮消费的 user 消息 id 写入与 `SubagentObserver` 共享的 `Arc<Mutex<Vec<String>>>`，observer 每次 `emit` 都 `clone()` 进 `SubagentProgress.consumed_message_ids`（整轮携带、下一轮覆盖）。该字段经 `TraceEvent`（WS/SSE）与 `DirectChildResponse` / `SelfAgentResponse` / `AgentDirectoryEntry`（轮询）到达客户端。队列状态完全归客户端；删除经新增 `DELETE /api/v1/agents/children/:capability/message/:message_id` 由 `Mailbox::remove` 原子重写 jsonl。

**Tech Stack:** Rust（tokio、axum、serde、ratatui + tui-textarea、crossterm）；Web TypeScript + React + zustand + vitest。无新 crate（`uuid` 已是依赖）。

**设计文档：** `docs/superpowers/specs/2026-12-25-subagent-message-pending-queue-design.md`（canonical spec：`openspec/changes/subagent-message-pending-queue/specs/`；任务边界：`openspec/changes/subagent-message-pending-queue/tasks.md`）

## Global Constraints

- 包名 `wgenty_code`；Rust 单测用 `cargo test -p wgenty_code <filter>`。
- 新增 serde 字段一律 `#[serde(default)]`；`consumed_message_ids`（`SubagentProgress` / `TraceEvent` / 三个 view DTO）额外加 `skip_serializing_if = "Vec::is_empty"`。**不要**给 `SubagentProgress` 加 `Default` derive——保持现有风格，让编译器把每个漏改的字面量逐处报出来。
- `SubagentProgress { .. }` 构造点实测 27 处 / 14 文件（含 `progress.rs` 的 2 处测试），以 `cargo build` 报错清单为准，不要手数。`TraceEvent` 的构造点是 `trace_sink.rs` 内 4 处 `Self {`（`from_progress` / `permission` / question / rate_limit）。
- `Mailbox::lock` 是 `tokio::sync::Mutex`（`mailbox.rs` 文件头注释）；`SubagentObserver` / `MailboxInbox` 上的 `Mutex` 是 `std::sync::Mutex`（`.lock().expect("lock poisoned: …")` 风格）。消费回执缓冲用 **std** `Mutex`，锁内不得 `.await`。
- 整轮携带（D-A）：`drain` 负责清空并记录；`emit` 只 `lock().clone()`，**绝不** `take()` / `clear()`。
- 不新增 trace 事件类型；回执只沿 `SubagentProgress.consumed_message_ids` → `TraceEvent` → 轮询 view 透出。
- DELETE 端点语义：`204` 成功；`404` = id 已不在 inbox（已被消费）→ 客户端提示「已被读取」并移出；`409` = 子代理终态 → 客户端报错不移出；`400` = 缺 `session_id`。
- Web 编辑触发 = 子代理队列 textarea **失焦**且文本变化（D-C）；该 textarea 内 Enter 为换行。
- TUI `d` 删队首是必做（D-B）；终态提示 = focus view transient 行（≤5s）+ `SystemNotice`（D-D）；输入模式下 Esc 只退输入、不关 focus view。
- 与 `subagent-model-visibility-provider-affinity` 改同一批 `SubagentProgress` 字面量 → 串行合入、后合入者 rebase。
- 提交信息用英文 conventional commit（`feat(subagent): …` / `test(subagent): …`），代码注释可中文。
- 每个 Task 结束运行其验证命令并 commit。最终门槛：`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test -p wgenty_code`、`cd web && npm test && npm run lint`。手动验证单列为 Task 18，不阻塞自动门槛。

## File Structure

| 文件 | 职责 | 操作 |
|---|---|---|
| `src/teams/mailbox.rs` | `TeamMessage::Message.id`；`Mailbox::remove(id)`；新增测试模块 | Modify |
| `src/progress.rs` | `SubagentProgress.consumed_message_ids` + serde 测试 | Modify |
| `src/teams/subagent_loop.rs` | `MailboxInbox.consumed_user_ids`、`drain` 记录、`SubagentObserver` 持同一 Arc、`emit` 写入、3 处构造点、2 个新测试 | Modify |
| `src/daemon/models.rs` | `SendChildMessageResponse.message_id`；`DirectChildResponse` / `SelfAgentResponse` / `AgentDirectoryEntry` 加 `consumed_message_ids` | Modify |
| `src/daemon/handlers/agents.rs` | `send_child_message` 生成 id；新增 `remove_child_message`；`assemble_local_view` / `to_directory_entry` cross-fill | Modify |
| `src/daemon/routes.rs` | 注册 DELETE 路由 | Modify |
| `src/daemon/handlers/tests.rs` | 共享 e2e 夹具 + send / remove / view 测试 | Modify |
| `src/teams/trace_sink.rs` | `TraceEvent.consumed_message_ids`；`from_progress` 透传；其余 3 处 `Self {` 补空 | Modify |
| `src/tools/meta/team_message.rs`、`tests/integration/multiagent_collab.rs` | `TeamMessage::Message` 字面量补 `id: None` | Modify |
| `src/tools/meta/task.rs`、`src/tools/meta/rlm/pipeline.rs`、`src/tools/meta/rlm/mod.rs`、`src/daemon/run_loop.rs`、`src/daemon/restore.rs`、`src/tui/components/subagent_tree.rs`、`src/tui/components/subagent_focus_view.rs`、`src/tui/components/subagent_status_bar.rs`、`tests/integration/daemon_ws_push.rs` | `SubagentProgress {` 字面量补 `consumed_message_ids: Vec::new()` | Modify |
| `src/tui/client.rs` | `send_child_message` / `remove_child_message` | Modify |
| `src/tui/components/input.rs` | `pub fn is_submit_key` | Modify |
| `src/tui/app/types.rs` | `PendingChildMessage`；`AppEvent` 新变体 | Modify |
| `src/tui/app/mod.rs` | `App.pending_child_messages`、`App.focus_input` | Modify |
| `src/tui/app/event_key.rs` | 输入模式分层、`i` / `d`；主输入框改用 `is_submit_key` | Modify |
| `src/tui/app/event.rs` | 发送 / 删除事件处理；trace upsert 后移出；终态清空 + notice | Modify |
| `src/tui/app/server_side.rs` | `trace_event_to_progress` 透传 | Modify |
| `src/tui/components/subagent_focus_view.rs` | 队列行、输入框渲染、transient notice、help 文案 | Modify |
| `web/src/api/types.ts` | `SendChildMessageResponse`；三个 view 类型加字段 | Modify |
| `web/src/api/client.ts` | `sendChildMessage` 返回类型；`removeChildMessage` | Modify |
| `web/src/state/subagentComposerStore.ts` | 队列 store（含 `agentId`）+ 纯函数 | Modify |
| `web/src/state/subagentComposerStore.test.ts` | store 测试 | Modify |
| `web/src/App.tsx` | 入队替代 `toast.success` | Modify |
| `web/src/features/chat/Composer.tsx` | 子代理 tab 队列 UI（无 Send now、✕ 删除、失焦重发） | Modify |
| `web/src/features/chat/Composer.test.tsx` | 队列 UI 测试 | Modify |
| `web/src/features/panels/SubagentDetailPanel.tsx` | 消费移出 / 终态清空 / 发布 `agentId` | Modify |
| `web/src/features/panels/SubagentDetailPanel.test.tsx` | 消费移出 / 终态清空测试 | Modify |
| `CHANGELOG.md` | `feat(subagent)` 条目 | Modify |

archived-with: 2026-12-26-subagent-message-pending-queue
---

## Part A · 数据层（Rust，无 UI）

### Task 1: `TeamMessage::Message.id` + `Mailbox::remove`

**Files:**
- Modify: `src/teams/mailbox.rs`（enum `Message` 变体约 :20；`impl Mailbox` 的 `receive_all` 之后；文件末尾新增测试模块）
- Modify: `src/tools/meta/team_message.rs:124`、`:260`；`tests/integration/multiagent_collab.rs:27`（字面量补 `id: None`）
- Test: `src/teams/mailbox.rs`（`#[cfg(test)] mod mailbox_tests`）

**Interfaces:**
- Produces: `TeamMessage::Message { id: Option<String>, from, to, content, timestamp }`；`pub async fn remove(&self, id: &str) -> std::io::Result<bool>`（`true` = 删掉一行，`false` = 未命中）。

- [x] **Step 1: 写失败测试**

在 `src/teams/mailbox.rs` 末尾追加：

```rust
#[cfg(test)]
mod mailbox_tests {
    use super::*;

    fn temp_mailbox() -> (Mailbox, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("wgenty_mailbox_{}", uuid::Uuid::new_v4()));
        let path = dir.join("inbox.jsonl");
        (Mailbox::new(path.clone()), path)
    }

    fn user_msg(id: &str, content: &str) -> TeamMessage {
        TeamMessage::Message {
            id: Some(id.to_string()),
            from: "user".to_string(),
            to: "agent-1".to_string(),
            content: content.to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[tokio::test]
    async fn remove_deletes_only_the_matching_id() {
        let (mailbox, path) = temp_mailbox();
        mailbox.send(&user_msg("a", "first")).await.unwrap();
        mailbox.send(&user_msg("b", "second")).await.unwrap();
        mailbox.send(&user_msg("c", "third")).await.unwrap();

        assert!(mailbox.remove("b").await.unwrap(), "b must be removed");
        let left = mailbox.receive_all().await.unwrap();
        let ids: Vec<&str> = left
            .iter()
            .map(|m| match m {
                TeamMessage::Message { id, .. } => id.as_deref().unwrap_or(""),
                _ => "",
            })
            .collect();
        assert_eq!(ids, vec!["a", "c"], "order preserved, b gone");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn remove_missing_id_returns_false_and_keeps_file() {
        let (mailbox, path) = temp_mailbox();
        mailbox.send(&user_msg("a", "first")).await.unwrap();

        assert!(!mailbox.remove("zzz").await.unwrap(), "no hit -> false");
        assert!(path.exists(), "file must not vanish on a miss");
        let left = mailbox.receive_all().await.unwrap();
        assert_eq!(left.len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn remove_skips_records_without_id_and_other_variants() {
        let (mailbox, path) = temp_mailbox();
        // 升级前的记录：无 id 字段。
        mailbox
            .send(&TeamMessage::Message {
                id: None,
                from: "user".to_string(),
                to: "agent-1".to_string(),
                content: "legacy".to_string(),
                timestamp: "2026-01-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        mailbox
            .send(&TeamMessage::Broadcast {
                from: "root".to_string(),
                content: "hello all".to_string(),
                timestamp: "2026-01-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        mailbox.send(&user_msg("x", "target")).await.unwrap();

        assert!(mailbox.remove("x").await.unwrap());
        let left = mailbox.receive_all().await.unwrap();
        assert_eq!(left.len(), 2, "legacy + broadcast untouched");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn legacy_json_without_id_still_deserializes() {
        let line = r#"{"type":"message","from":"user","to":"a","content":"old","timestamp":"t"}"#;
        let msg: TeamMessage = serde_json::from_str(line).expect("legacy record must parse");
        assert!(matches!(
            msg,
            TeamMessage::Message { id: None, .. }
        ));
    }

    #[tokio::test]
    async fn remove_racing_with_send_never_loses_the_new_message() {
        let (mailbox, path) = temp_mailbox();
        mailbox.send(&user_msg("a", "first")).await.unwrap();
        // 并发：删除 a 的同时追加 b。二者共用同一把 tokio 锁，串行化后
        // 无论谁先拿锁，b 都必须存活。
        let (removed, _) = tokio::join!(mailbox.remove("a"), mailbox.send(&user_msg("b", "late")));
        assert!(removed.unwrap());
        let left = mailbox.receive_all().await.unwrap();
        assert_eq!(left.len(), 1, "exactly the late message survives");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code teams::mailbox::mailbox_tests`
Expected: 编译错误 —— `no field `id``、`no method named `remove``。

- [x] **Step 3: 实现**

enum 变体加字段：

```rust
    Message {
        /// 发送方为用户消息分配的标识（daemon `send_child_message` 生成 uuid）。
        /// `None` = agent 间消息或升级前的记录；不参与待投递队列。
        #[serde(default)]
        id: Option<String>,
        from: String,
        to: String,
        content: String,
        timestamp: String,
    },
```

`impl Mailbox` 内、`receive_all` 之后加方法（与 `receive_all` 同一把锁、同样的全量读；写临时文件再 rename 保证原子）：

```rust
    /// Remove the single `Message` whose `id` equals `id`. Returns `true` if a
    /// line was removed, `false` if no record matched (already drained, legacy
    /// record without id, or unknown id). Atomic: the rewritten file replaces
    /// the old one via rename, so a concurrent reader never sees a half file.
    pub async fn remove(&self, id: &str) -> std::io::Result<bool> {
        let _guard = self.lock.lock().await;

        if !self.path.exists() {
            return Ok(false);
        }

        let file = fs::File::open(&self.path).await?;
        let reader = BufReader::new(file);
        let mut lines = reader.lines();

        let mut kept: Vec<String> = Vec::new();
        let mut removed = false;
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let is_target = serde_json::from_str::<TeamMessage>(&line).ok().map_or(false, |m| {
                matches!(m, TeamMessage::Message { id: Some(ref x), .. } if x == id)
            });
            if is_target {
                removed = true;
            } else {
                kept.push(line);
            }
        }

        if !removed {
            return Ok(false);
        }

        let tmp = self.path.with_extension("jsonl.tmp");
        let mut out = fs::File::create(&tmp).await?;
        out.write_all((kept.join("\n") + "\n").as_bytes()).await?;
        out.flush().await?;
        drop(out);
        fs::rename(&tmp, &self.path).await?;
        Ok(true)
    }
```

三个非用户构造点补 `id: None`（`mailbox.rs:286` 的 `TeamManager::send_message` 也是 agent 间消息，同样写 `None`；字段顺序 `id` 放最前）：

```rust
        let msg = TeamMessage::Message {
            id: None,
            from: from.to_string(),
            to: to.to_string(),
            content: content.to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
        };
```

`subagent_loop.rs:3132`、`:3237` 两个测试字面量先加 `id: None,` 让编译通过（Task 3 会把 `:3237` 改成 `Some(...)`）。`handlers/agents.rs:555` 由 Task 4 处理，此时先写 `id: None,` 占位。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code teams::mailbox`
Expected: 5 passed（含新测试）。

- [x] **Step 5: Commit**

```bash
git add src/teams/mailbox.rs src/tools/meta/team_message.rs tests/integration/multiagent_collab.rs src/teams/subagent_loop.rs src/daemon/handlers/agents.rs
git commit -m "feat(subagent): add message id to team messages and Mailbox::remove"
```

### Task 2: `SubagentProgress.consumed_message_ids`

**Files:**
- Modify: `src/progress.rs`（struct 约 :146–190 的 `messages` 字段之后；`mod tests` 内追加）
- Modify: 其余 25 处字面量（见 Global Constraints 文件清单；`trace_sink.rs` 与 `server_side.rs` 在 Task 6 / Task 11 透传真实值，本任务先填 `Vec::new()`）

**Interfaces:**
- Produces: `pub consumed_message_ids: Vec<String>`（`#[serde(default, skip_serializing_if = "Vec::is_empty")]`）。

- [x] **Step 1: 写失败测试**

`src/progress.rs` 的 `mod tests` 内追加：

```rust
    #[test]
    fn consumed_message_ids_serializes_and_omits_when_empty() {
        let mut p = SubagentProgress {
            consumed_message_ids: vec!["m-1".to_string(), "m-2".to_string()],
            node_id: "n".to_string(),
            parent_id: None,
            label: String::new(),
            status: SubagentStatus::Running,
            round: None,
            max_rounds: None,
            current_tool: None,
            current_params: None,
            action_log: vec![],
            text_snapshot: None,
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            started_at: 0,
            elapsed_ms: 0,
            metadata: None,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error_details: None,
            events: vec![],
            messages: vec![],
        };
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(
            json["consumed_message_ids"],
            serde_json::json!(["m-1", "m-2"])
        );

        p.consumed_message_ids.clear();
        let json = serde_json::to_value(&p).unwrap();
        assert!(json.get("consumed_message_ids").is_none(), "empty -> omitted");

        let legacy = serde_json::to_value(&p).unwrap();
        let back: SubagentProgress = serde_json::from_value(legacy).unwrap();
        assert!(back.consumed_message_ids.is_empty(), "missing -> default");
    }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code progress::tests::consumed_message_ids`
Expected: 编译错误 `no field `consumed_message_ids``。

- [x] **Step 3: 实现**

`SubagentProgress` 的 `messages` 字段之后追加：

```rust
    /// 本轮被该 subagent 消费的用户消息 id（非累计）。由 `MailboxInbox::drain`
    /// 在轮边界写入、`SubagentObserver::emit` 每帧 clone 进来：整个 round 期间
    /// 持续携带同一集合，下一次 drain 覆盖。客户端据此把待投递队列项移出。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_message_ids: Vec<String>,
```

然后以编译器为清单逐处补 `consumed_message_ids: Vec::new(),`：

Run: `cargo build -p wgenty_code --all-targets 2>&1 | grep -E '^error\[E0063\]' -A3 | grep -- '-->' | sort -u`

Expected: 列出全部缺失字面量所在文件:行。每处在该字面量的 `messages: …,` 之后补一行 `consumed_message_ids: Vec::new(),`。重复运行直到 `cargo build -p wgenty_code --all-targets` 零错误。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code progress::tests::consumed_message_ids`
Expected: PASS。

- [x] **Step 5: Commit**

```bash
git add -A src tests
git commit -m "feat(subagent): add consumed_message_ids to SubagentProgress"
```

### Task 3: 消费回执共享缓冲（`MailboxInbox` ↔ `SubagentObserver`）

**Files:**
- Modify: `src/teams/subagent_loop.rs`（`MailboxInbox` struct :1500、`for_agent` :1509、`for_test` :1528、`InboxPort::drain` :1541、`SubagentObserver` struct :1127、`emit` :1189、构造点 :1851、调用点 :1920；测试模块末尾追加）
- Test: `src/teams/subagent_loop.rs`（`tests` 模块；现有 `mailbox_inbox_delivers_user_message_as_user_role` :3229 是模板）

**Interfaces:**
- Consumes: `TeamMessage::Message.id`（Task 1）、`SubagentProgress.consumed_message_ids`（Task 2）。
- Produces: `MailboxInbox { consumed_user_ids: Arc<Mutex<Vec<String>>>, … }`；`MailboxInbox::for_agent(agent_id, cancellation, pending_approvals, consumed_user_ids: Arc<Mutex<Vec<String>>>)`；`SubagentObserver { consumed_user_ids: Arc<Mutex<Vec<String>>>, … }`。两个字段都是 `std::sync::Mutex`。

- [x] **Step 1: 写失败测试**

在 `subagent_loop.rs` 测试模块末尾（现有 `mailbox_inbox_delivers_user_message_as_user_role` 之后）追加：

```rust
    /// 构造一个与 observer 共享同一 consumed_user_ids 缓冲的 inbox。
    fn inbox_with_shared_buffer(
        path: std::path::PathBuf,
        consumed: &Arc<Mutex<Vec<String>>>,
    ) -> MailboxInbox {
        MailboxInbox {
            mailbox: Mailbox::new(path),
            name: "agent-1".to_string(),
            cancellation: tokio_util::sync::CancellationToken::new(),
            pending_approvals: Arc::new(Mutex::new(HashMap::new())),
            consumed_user_ids: Arc::clone(consumed),
        }
    }

    #[tokio::test]
    async fn drain_records_consumed_user_ids_and_overwrites_next_round() {
        use crate::teams::mailbox::{Mailbox, TeamMessage};
        let dir =
            std::env::temp_dir().join(format!("wgenty_consumed_test_{}", uuid::Uuid::new_v4()));
        let path = dir.join("agent-1.jsonl");
        let mailbox = Mailbox::new(path.clone());
        let user = |id: Option<&str>, content: &str| TeamMessage::Message {
            id: id.map(str::to_string),
            from: "user".to_string(),
            to: "agent-1".to_string(),
            content: content.to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
        };
        // 第 1 轮：两条带 id 的用户消息 + 一条无 id 的旧记录 + 一条 agent 间消息。
        mailbox.send(&user(Some("m-1"), "one")).await.unwrap();
        mailbox.send(&user(Some("m-2"), "two")).await.unwrap();
        mailbox.send(&user(None, "legacy")).await.unwrap();
        mailbox
            .send(&TeamMessage::Message {
                id: Some("m-agent").to_string(),
                from: "peer".to_string(),
                to: "agent-1".to_string(),
                content: "not user".to_string(),
                timestamp: "t".to_string(),
            })
            .await
            .unwrap();

        let consumed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let inbox = inbox_with_shared_buffer(path.clone(), &consumed);
        let drained = inbox.drain().await;
        assert_eq!(drained.len(), 4);
        assert_eq!(
            *consumed.lock().unwrap(),
            vec!["m-1".to_string(), "m-2".to_string()],
            "only from==user && id.is_some(), in file order"
        );

        // 第 2 轮：只消费一条新的；集合被覆盖而不是累加。
        mailbox.send(&user(Some("m-3"), "three")).await.unwrap();
        inbox.drain().await;
        assert_eq!(
            *consumed.lock().unwrap(),
            vec!["m-3".to_string()],
            "next drain overwrites the previous round's set"
        );

        // 第 3 轮：没有消息 → 集合清空（上一轮回执不再携带）。
        inbox.drain().await;
        assert!(consumed.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn observer_emit_carries_consumed_ids_on_every_frame() {
        let consumed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(vec!["m-1".into(), "m-2".into()]));
        let captured: Arc<Mutex<Vec<SubagentProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_cb = Arc::clone(&captured);
        let observer = SubagentObserver {
            on_progress: Some(Arc::new(move |p: SubagentProgress| {
                captured_cb.lock().expect("lock poisoned: captured").push(p);
            })),
            trace_id: 1,
            max_rounds: 3,
            start: Instant::now(),
            started_at_ms: 0,
            token_budget_k: None,
            context_char_limit: 1000,
            action_log: Mutex::new(Vec::new()),
            text_snapshot: Mutex::new(None),
            current_params: Mutex::new(None),
            cumulative_tokens: Mutex::new(0),
            llm_phase: Mutex::new(None),
            current_round: AtomicUsize::new(0),
            messages: Mutex::new(Vec::new()),
            permission_events: Arc::new(Mutex::new(Vec::new())),
            consumed_user_ids: Arc::clone(&consumed),
        };
        // 同一轮内连发三帧（running → tool → terminal）。
        observer.emit(SubagentStatus::Running, Some(1), None, None, None, None);
        observer.emit(SubagentStatus::Running, Some(1), Some("file_read".into()), None, None, None);
        observer.emit(SubagentStatus::Completed, Some(1), None, None, None, None);
        {
            let frames = captured.lock().unwrap();
            assert_eq!(frames.len(), 3);
            for f in frames.iter() {
                assert_eq!(f.consumed_message_ids, vec!["m-1", "m-2"], "every frame carries the set");
            }
        }
        // 缓冲必须没被 emit 清空（整轮携带；清空只发生在下一次 drain）。
        assert_eq!(*consumed.lock().unwrap(), vec!["m-1", "m-2"]);
    }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code teams::subagent_loop::tests::drain_records_consumed_user_ids`
Expected: 编译错误 —— `no field `consumed_user_ids``。

- [x] **Step 3: 实现**

(a) `MailboxInbox` struct 加字段 + `for_agent` / `for_test` 带上：

```rust
struct MailboxInbox {
    mailbox: Mailbox,
    name: String,
    cancellation: tokio_util::sync::CancellationToken,
    /// request_id -> pending approval waiter. Shared so the `request_approval`
    /// tool can register a waiter and this drain can resolve it.
    pending_approvals: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>,
    /// 本轮消费的用户消息 id。与 `SubagentObserver` 共享：drain 写（clear + push），
    /// observer 每帧只读 clone。std Mutex，锁内不 await。
    consumed_user_ids: Arc<Mutex<Vec<String>>>,
}
```

```rust
    fn for_agent(
        agent_id: &str,
        cancellation: tokio_util::sync::CancellationToken,
        pending_approvals: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>,
        consumed_user_ids: Arc<Mutex<Vec<String>>>,
    ) -> Option<Self> {
        let path = crate::teams::mailbox::agent_inbox_path(agent_id)?;
        Some(Self {
            mailbox: Mailbox::new(path),
            name: agent_id.to_string(),
            cancellation,
            pending_approvals,
            consumed_user_ids,
        })
    }
```

`for_test` 里加 `consumed_user_ids: Arc::new(Mutex::new(Vec::new()))`。

(b) `InboxPort for MailboxInbox` 的 `drain` 开头（`let messages = match self.mailbox.receive_all().await {` 之前）加：

```rust
        // 新一轮开始：上一轮的消费回执作废（整轮携带、下一轮覆盖）。
        // 先清再读：即便 receive_all 失败，也不会继续携带陈旧 id。
        self.consumed_user_ids
            .lock()
            .expect("lock poisoned: consumed_user_ids")
            .clear();
```

`drain` 内 match 的用户分支改为绑定 `id` 并记录：

```rust
                TeamMessage::Message { id, from, content, .. } => {
                    if from == "user" {
                        // A human message from the UI: deliver as a user-role
                        // turn so OpenAI-compatible providers reliably surface
                        // it mid-conversation (system notes can be ignored).
                        user_messages.push(content.clone());
                        if let Some(id) = id {
                            // 消费回执：只记录带 id 的用户消息（旧记录无回执）。
                            self.consumed_user_ids
                                .lock()
                                .expect("lock poisoned: consumed_user_ids")
                                .push(id.clone());
                        }
                    } else {
                        body.push(format!("[from {from}] {content}"));
                    }
                }
```

(c) `SubagentObserver` struct 末尾加字段；`emit` 的 `cb(SubagentProgress { … })` 字面量里 `messages: self.cached_messages(),` 之后加：

```rust
            consumed_message_ids: self
                .consumed_user_ids
                .lock()
                .expect("lock poisoned: consumed_user_ids")
                .clone(),
```

(d) `run_subagent_loop_with_permissions` 内、`let observer = SubagentObserver {` 之前声明缓冲，observer 字面量加 `consumed_user_ids: Arc::clone(&consumed_user_ids),`，`for_agent` 调用多传 `consumed_user_ids.clone()`（observer 字面量 :1851 位于 for_agent :1920 之前，所以缓冲必须在 observer 之前声明）：

```rust
    // 消费回执缓冲：MailboxInbox::drain 写、SubagentObserver::emit 读。
    let consumed_user_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
```

```rust
    let mailbox = MailboxInbox::for_agent(
        context.agent_id.as_str(),
        context.cancellation.clone(),
        pending_approvals.clone(),
        consumed_user_ids.clone(),
    );
```

(e) 测试模块内其余 `SubagentObserver {` / `MailboxInbox {` 字面量（:3148 附近、:3197 附近、:3229 现有 drain 测试）各补 `consumed_user_ids: Arc::new(Mutex::new(Vec::new())),`。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code teams::subagent_loop::tests`
Expected: 全部 PASS（含新测试 2 个与既有 `mailbox_inbox_delivers_user_message_as_user_role`）。

- [x] **Step 5: Commit**

```bash
git add src/teams/subagent_loop.rs
git commit -m "feat(subagent): record consumed user message ids on drain and carry them on every progress frame"
```

archived-with: 2026-12-26-subagent-message-pending-queue
---

## Part B · daemon API

### Task 4: `send_child_message` 返回 `message_id` + `DELETE …/message/:message_id`

**Files:**
- Modify: `src/daemon/models.rs`（`SendChildMessageResponse` :577）
- Modify: `src/daemon/handlers/agents.rs`（`send_child_message` :501；其后新增 `remove_child_message`）
- Modify: `src/daemon/routes.rs`（`:50` 的 message 路由之后）

**Interfaces:**
- Consumes: `TeamMessage::Message.id`、`Mailbox::remove`（Task 1）；`resolve_navigation_context`、terminal 409 检查（既有）。
- Produces: `SendChildMessageResponse { queued: bool, message_id: Option<String> }`；`pub async fn remove_child_message(State, Path<(String, String)>, Query, HeaderMap) -> Result<StatusCode, (StatusCode, String)>`；路由 `DELETE /api/v1/agents/children/:capability/message/:message_id?session_id=`。

- [x] **Step 1: 写失败测试**

`src/daemon/handlers/tests.rs` 末尾追加共享夹具 + 两个测试（克隆自 `transcript_and_cancel_endpoints_work_via_navigation_capability` 的启动流程）：

```rust
/// 启动一个带单个已预留子节点的 daemon，返回 (client, base_url, viewer,
/// capability, inbox 路径)。供 send / remove / view 三组端点测试共用。
async fn child_message_fixture()
-> (reqwest::Client, String, String, String, std::path::PathBuf) {
    use crate::agent::SpawnChildRequest;
    use crate::config::Settings;
    use crate::daemon::models::CreateViewerResponse;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let root = state.root_context("session").await.unwrap();
    assert_eq!(
        state.coordinator.advance_generation(&root.session_id).await,
        1
    );
    let child = state
        .coordinator
        .reserve_child(&root, SpawnChildRequest::new("child"))
        .await
        .unwrap()
        .context;
    let inbox = crate::teams::mailbox::agent_inbox_path(child.agent_id.as_str()).unwrap();

    let app = crate::daemon::routes::agent_routes().with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::new();
    let viewer = client
        .post(format!("{base_url}/api/v1/ui/viewers"))
        .send()
        .await
        .unwrap()
        .json::<CreateViewerResponse>()
        .await
        .unwrap()
        .viewer_token;
    let root_view = client
        .get(format!("{base_url}/api/v1/agents/self?session_id=session"))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap()
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    let capability = root_view.children[0].navigation_capability.clone();
    // Keep the tempdir alive for the caller by leaking it: tests are short-lived.
    std::mem::forget(temp);
    (client, base_url, viewer, capability, inbox)
}

#[tokio::test]
async fn send_child_message_returns_id_and_persists_it() {
    use crate::daemon::models::{SendChildMessageRequest, SendChildMessageResponse};
    let (client, base_url, viewer, capability, inbox) = child_message_fixture().await;

    let sent = client
        .post(format!(
            "{base_url}/api/v1/agents/children/{capability}/message?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .json(&SendChildMessageRequest { content: "hello child".to_string() })
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), StatusCode::OK);
    let body: SendChildMessageResponse = sent.json().await.unwrap();
    assert!(body.queued);
    let id = body.message_id.expect("send response must carry message_id");
    assert!(!id.is_empty());

    let line = tokio::fs::read_to_string(&inbox).await.unwrap();
    assert!(line.contains(&format!("\"id\":\"{id}\"")), "id persisted in inbox: {line}");
    assert!(line.contains("\"from\":\"user\""));
}

#[tokio::test]
async fn remove_child_message_deletes_persists_then_404() {
    use crate::daemon::models::{SendChildMessageRequest, SendChildMessageResponse};
    let (client, base_url, viewer, capability, inbox) = child_message_fixture().await;

    let send = |content: &str| {
        let client = client.clone();
        let url = format!(
            "{base_url}/api/v1/agents/children/{capability}/message?session_id=session"
        );
        let viewer = viewer.clone();
        async move {
            client
                .post(url)
                .header(VIEWER_TOKEN_HEADER, &viewer)
                .json(&SendChildMessageRequest { content: content.to_string() })
                .send()
                .await
                .unwrap()
                .json::<SendChildMessageResponse>()
                .await
                .unwrap()
                .message_id
                .unwrap()
        }
    };
    let keep = send("keep me").await;
    let drop = send("delete me").await;

    let remove = |id: &str, session: &str| {
        let client = client.clone();
        let url = format!(
            "{base_url}/api/v1/agents/children/{capability}/message/{id}?session_id={session}"
        );
        let viewer = viewer.clone();
        let id = id.to_string();
        async move {
            client
                .delete(url)
                .header(VIEWER_TOKEN_HEADER, &viewer)
                .send()
                .await
                .unwrap()
        }
    };

    assert_eq!(remove(&drop, "session").await.status(), StatusCode::NO_CONTENT);
    let left = tokio::fs::read_to_string(&inbox).await.unwrap();
    assert!(left.contains(&keep), "other message untouched");
    assert!(!left.contains(&drop), "removed id gone from inbox");

    // 再删一次：已不在 inbox（与"已被消费"同一路径）→ 404。
    assert_eq!(remove(&drop, "session").await.status(), StatusCode::NOT_FOUND);
    // 缺 session_id → 400。
    assert_eq!(remove(&keep, "").await.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn remove_child_message_on_terminal_child_is_409() {
    use crate::daemon::models::{SendChildMessageRequest, SendChildMessageResponse};
    let (client, base_url, viewer, capability, _inbox) = child_message_fixture().await;
    let id = client
        .post(format!(
            "{base_url}/api/v1/agents/children/{capability}/message?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .json(&SendChildMessageRequest { content: "later".to_string() })
        .send()
        .await
        .unwrap()
        .json::<SendChildMessageResponse>()
        .await
        .unwrap()
        .message_id
        .unwrap();
    let state = { /* 由 fixture 外部无法拿到 state，这里通过全局 progress 注入 */ };
    let _ = state;
    // 注入终态 progress：复用 directory_progress 夹具的写法。
    // （fixture 内 state 已 move 进 router；改为在 fixture 返回 state 更直接——见 Step 3 备注。）
    let _ = id;
}
```

> 第三个测试的 progress 注入需要 `state` 句柄。实现步骤里把 `child_message_fixture` 的返回值再加一个 `Arc<DaemonState>`，并据此把上面的占位改成真实断言（Step 3 给出完整版本）。

- [x] **Step 2: 运行确认失败**

Run: `cargo build -p wgenty_code --all-targets`
Expected: 编译错误 —— `Path<(String, String)>` 形参的 handler 不存在、`message_id` 字段不存在、`use super::*` 无法解析 `remove_child_message`（测试里还没引用，主要是前两者）。

- [x] **Step 3: 实现**

(a) `models.rs`：

```rust
pub struct SendChildMessageResponse {
    pub queued: bool,
    /// 服务端分配的消息标识；客户端以此作为待投递队列项的键。
    #[serde(default)]
    pub message_id: Option<String>,
}
```

(b) `send_child_message` 的消息构造与响应改为：

```rust
    // 服务端分配消息 id：客户端用它在"已发送"与"已消费"回执之间对账。
    let message_id = uuid::Uuid::new_v4().to_string();
    let message = crate::teams::mailbox::TeamMessage::Message {
        id: Some(message_id.clone()),
        from: "user".to_string(),
        to: target_context.agent_id.as_str().to_string(),
        content: content.to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
    };
    mailbox.send(&message).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to write inbox: {e}"),
        )
    })?;
    Ok(Json(SendChildMessageResponse {
        queued: true,
        message_id: Some(message_id),
    }))
```

(c) 紧接着新增 handler（viewer / session / capability / terminal 四段校验与 `send_child_message` 完全同构，抽成一个小 helper 避免重复）：

```rust
/// `DELETE /api/v1/agents/children/:capability/message/:message_id?session_id=`
///
/// Removes a still-undelivered user message from the child's inbox.
/// `204` removed · `404` no such id (already drained / legacy) ·
/// `409` child is terminal · `400` missing session_id.
pub async fn remove_child_message(
    State(state): State<Arc<DaemonState>>,
    Path((capability, message_id)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, String)> {
    let target_context =
        resolve_messaging_target(&state, &capability, &params, &headers).await?;
    let path =
        crate::teams::mailbox::agent_inbox_path(target_context.agent_id.as_str()).ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot resolve inbox path".to_string(),
        ))?;
    let mailbox = crate::teams::mailbox::Mailbox::new(path);
    let removed = mailbox.remove(&message_id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to rewrite inbox: {e}"),
        )
    })?;
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err((
            StatusCode::NOT_FOUND,
            "message not found (already consumed or unknown id)".to_string(),
        ))
    }
}

/// Shared gate for the child-messaging endpoints: viewer → session_id →
/// navigation capability → terminal rejection.
async fn resolve_messaging_target(
    state: &DaemonState,
    capability: &str,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
) -> Result<crate::agent::AgentExecutionContext, (StatusCode, String)> {
    let viewer = resolve_viewer_from_headers(state, headers)
        .await
        .ok_or((StatusCode::NOT_FOUND, "viewer not found".to_string()))?;
    let session_id = params.get("session_id").map(|s| s.as_str()).ok_or((
        StatusCode::BAD_REQUEST,
        "session_id is required".to_string(),
    ))?;
    let target_context = resolve_navigation_context(
        &state.coordinator,
        &state.capability_service,
        capability,
        &viewer,
        session_id,
    )
    .await
    .map_err(|_| (StatusCode::NOT_FOUND, "capability not found".to_string()))?;

    // A finished child has no loop left to consume (or acknowledge) messages.
    let status = {
        let progress_store = state.subagent_progress.read().await;
        progress_store
            .get(session_id)
            .and_then(|nodes| nodes.get(target_context.agent_id.as_str()))
            .map(|p| p.status.clone())
    };
    if let Some(status) = status {
        if status.is_terminal() {
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "subagent {} is {status:?} — no longer accepting messages",
                    target_context.agent_id
                ),
            ));
        }
    }
    Ok(target_context)
}
```

并把 `send_child_message` 的前半段（viewer … terminal 检查）替换为 `let target_context = resolve_messaging_target(&state, &capability, &params, &headers).await?;`。

(d) `routes.rs` 在 message POST 路由之后加：

```rust
        .route(
            "/api/v1/agents/children/:capability/message/:message_id",
            delete(handlers::remove_child_message),
        )
```

(e) 夹具返回 `Arc<DaemonState>`：签名改为 `-> (reqwest::Client, String, String, String, std::path::PathBuf, Arc<DaemonState>)`，`let app = …with_state(state.clone())`，末尾返回 `state`。第三个测试用 `directory_progress` 注入终态后断言 409：

```rust
#[tokio::test]
async fn remove_child_message_on_terminal_child_is_409() {
    use crate::daemon::models::{SendChildMessageRequest, SendChildMessageResponse};
    let (client, base_url, viewer, capability, _inbox, state) = child_message_fixture().await;
    let id = client
        .post(format!(
            "{base_url}/api/v1/agents/children/{capability}/message?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .json(&SendChildMessageRequest { content: "later".to_string() })
        .send()
        .await
        .unwrap()
        .json::<SendChildMessageResponse>()
        .await
        .unwrap()
        .message_id
        .unwrap();
    let child_id = {
        let root_view = client
            .get(format!("{base_url}/api/v1/agents/self?session_id=session"))
            .header(VIEWER_TOKEN_HEADER, &viewer)
            .send()
            .await
            .unwrap()
            .json::<LocalAgentViewResponse>()
            .await
            .unwrap();
        root_view.children[0].agent_id.clone()
    };
    state
        .subagent_progress
        .write()
        .await
        .entry("session".to_string())
        .or_default()
        .insert(
            child_id,
            directory_progress(&child_id, crate::agent::SubagentStatus::Completed, 1, 1, 0, Some(1), Some(1)),
        );

    let resp = client
        .delete(format!(
            "{base_url}/api/v1/agents/children/{capability}/message/{id}?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}
```

> `directory_progress(&child_id, …)` 的第一参数按其签名（`agent_id: &str`）传入即可；若其返回类型字段与当前 `SubagentProgress` 不一致，先在 Task 2 补齐。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code daemon::handlers::tests:: -- send_child_message remove_child_message`
Expected: 3 个新测试 + 既有 `send_child_message_without_session_id_is_rejected` 全 PASS。

- [x] **Step 5: Commit**

```bash
git add src/daemon/models.rs src/daemon/handlers/agents.rs src/daemon/routes.rs src/daemon/handlers/tests.rs
git commit -m "feat(subagent): return message_id from send and add DELETE endpoint for queued child messages"
```

### Task 5: 轮询 view 透出 `consumed_message_ids`

**Files:**
- Modify: `src/daemon/models.rs`（`DirectChildResponse`、`SelfAgentResponse`、`AgentDirectoryEntry`）
- Modify: `src/daemon/handlers/agents.rs`（`assemble_local_view` :165、`to_directory_entry` :300）
- Test: `src/daemon/handlers/tests.rs`（复用 `child_message_fixture`）

**Interfaces:**
- Consumes: `SubagentProgress.consumed_message_ids`（Task 2）。
- Produces: 三个 DTO 各加 `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub consumed_message_ids: Vec<String>`。

- [x] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn local_view_carries_consumed_message_ids_from_progress() {
    let (client, base_url, viewer, capability, _inbox, state) = child_message_fixture().await;
    let root_view = client
        .get(format!("{base_url}/api/v1/agents/self?session_id=session"))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap()
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    let child_id = root_view.children[0].agent_id.clone();
    assert!(
        root_view.children[0].consumed_message_ids.is_empty(),
        "no progress yet -> empty"
    );

    let mut p = directory_progress(&child_id, crate::agent::SubagentStatus::Running, 1, 1, 0, None, None);
    p.consumed_message_ids = vec!["m-1".into()];
    state
        .subagent_progress
        .write()
        .await
        .entry("session".to_string())
        .or_default()
        .insert(child_id.clone(), p);

    let scoped = client
        .get(format!(
            "{base_url}/api/v1/agents/children/{capability}?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap()
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    assert_eq!(scoped.self_view.consumed_message_ids, vec!["m-1".to_string()]);
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code local_view_carries_consumed`
Expected: 编译错误 `no field `consumed_message_ids``（三个 DTO）。

- [x] **Step 3: 实现**

三个 DTO 的 `messages` 字段（`AgentDirectoryEntry` 则在 `depth` 之后）加：

```rust
    /// 本轮已消费的用户消息 id（非累计）。Web 轮询兜底用；与 trace 事件同源。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_message_ids: Vec<String>,
```

`assemble_local_view` 的 `children.push(DirectChildResponse { … })` 加 `consumed_message_ids: node.map(|p| p.consumed_message_ids.clone()).unwrap_or_default(),`；`self_view: SelfAgentResponse { … }` 加 `consumed_message_ids: self_node.map(|progress| progress.consumed_message_ids.clone()).unwrap_or_default(),`。

`to_directory_entry` 加 `consumed_message_ids: node.map(|p| p.consumed_message_ids.clone()).unwrap_or_default(),`。`cargo build` 报出的其它 `DirectChildResponse {` / `SelfAgentResponse {` / `AgentDirectoryEntry {` 字面量（主要在 `handlers/tests.rs`）补 `consumed_message_ids: Vec::new(),`。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code daemon::handlers::tests`
Expected: 全 PASS。

- [x] **Step 5: Commit**

```bash
git add src/daemon/models.rs src/daemon/handlers/agents.rs src/daemon/handlers/tests.rs
git commit -m "feat(subagent): expose consumed_message_ids on local view and directory DTOs"
```

### Task 6: `TraceEvent.consumed_message_ids` 透传

**Files:**
- Modify: `src/teams/trace_sink.rs`（`TraceEvent` struct :81 的 `question` 字段之后；`from_progress` :198 的 `Self {`；`permission` :255、question :294、rate_limit :337 三处 `Self {`）
- Test: `src/teams/trace_sink.rs`（`mod tests` :671）

**Interfaces:**
- Consumes: `SubagentProgress.consumed_message_ids`（Task 2）。
- Produces: `TraceEvent.consumed_message_ids: Vec<String>`（`#[serde(default, skip_serializing_if = "Vec::is_empty")]`）；`from_progress` 原样 clone。

- [x] **Step 1: 写失败测试**

在 `trace_sink.rs` 的 `mod tests` 内追加（夹具构造以本文件既有测试为准——若已有构造 `SubagentProgress` 的 helper 就复用，没有就按 Task 2 测试里的字面量写一个）：

```rust
    #[test]
    fn trace_event_carries_consumed_ids_and_omits_empty() {
        let mut p = sample_progress(SubagentStatus::Running);
        p.consumed_message_ids = vec!["m-1".into(), "m-2".into()];
        let ev = TraceEvent::from_progress(&p, "sess");
        assert_eq!(ev.consumed_message_ids, vec!["m-1", "m-2"]);
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["consumed_message_ids"], serde_json::json!(["m-1", "m-2"]));

        // Terminal frame carries the set just the same (receipt rides every frame).
        let mut done = sample_progress(SubagentStatus::Completed);
        done.consumed_message_ids = vec!["m-3".into()];
        assert_eq!(TraceEvent::from_progress(&done, "sess").consumed_message_ids, vec!["m-3"]);

        // Empty -> field omitted on the wire.
        p.consumed_message_ids.clear();
        let json = serde_json::to_value(TraceEvent::from_progress(&p, "sess")).unwrap();
        assert!(json.get("consumed_message_ids").is_none());

        // Legacy JSONL line without the field still parses.
        let legacy = r#"{"ts":1,"session_id":"s","node_id":"n","parent_id":null,"label":"","status":"Running","round":null,"current_tool":null,"current_params":null,"elapsed_ms":0,"progress_delta":null,"token_budget_k":null,"cumulative_tokens":0,"error":null,"kind":"progress"}"#;
        let back: TraceEvent = serde_json::from_str(legacy).unwrap();
        assert!(back.consumed_message_ids.is_empty());
    }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code trace_event_carries_consumed`
Expected: 编译错误 `no field `consumed_message_ids``。

- [x] **Step 3: 实现**

struct 加字段（放在 `question` 之后、`rate_limit` 之前）：

```rust
    /// 本轮已被该 subagent 消费的用户消息 id（非累计，整轮每帧携带）。
    /// 让 SSE / WS 订阅方（Web、TUI server-side）无需轮询即可移出待投递队列项。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_message_ids: Vec<String>,
```

`from_progress` 的 `Self {` 里 `question: None,` 之后加 `consumed_message_ids: p.consumed_message_ids.clone(),`；`permission` / question / rate_limit 三处 `Self {` 加 `consumed_message_ids: Vec::new(),`。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code teams::trace_sink`
Expected: 全 PASS。

- [x] **Step 5: Commit**

```bash
git add src/teams/trace_sink.rs src/tui/app/server_side.rs
git commit -m "feat(subagent): carry consumed_message_ids on trace events"
```

archived-with: 2026-12-26-subagent-message-pending-queue
---

## Part C · Web 待投递队列

### Task 7: 类型 + client + store

**Files:**
- Modify: `web/src/api/types.ts`（:319 `SelfAgentResponse`、:335 `DirectChildResponse`、:359 `AgentDirectoryEntry`；新增 `SendChildMessageResponse`）
- Modify: `web/src/api/client.ts`（`sendChildMessage` :708；`cancelChild` :692 之后加 `removeChildMessage`）
- Modify: `web/src/state/subagentComposerStore.ts`（整体重写）
- Test: `web/src/state/subagentComposerStore.test.ts`

**Interfaces:**
- Produces (ts): `SendChildMessageResponse { queued: boolean; message_id: string }`；`DaemonClient.sendChildMessage(...): Promise<SendChildMessageResponse>`；`DaemonClient.removeChildMessage(sessionId, capability, messageId): Promise<"removed" | "not_found">`（409 抛 `DaemonError`）；store 字段与方法见 Step 3。

- [x] **Step 1: 写失败测试**

`web/src/state/subagentComposerStore.test.ts` 末尾追加：

```ts
import { setChildMessagesForTest } from "./subagentComposerStore";

describe("pendingChildMessages", () => {
  beforeEach(() => {
    useSubagentComposerStore.getState().clear();
    useSubagentComposerStore.getState().clearAllQueues();
  });

  it("enqueue 按发送顺序追加且按 agentId 隔离", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "first");
    s.enqueueChildMessage("A", "m-2", "second");
    s.enqueueChildMessage("B", "m-3", "other");
    const q = useSubagentComposerStore.getState().pendingChildMessages;
    expect(q.A.map((m) => m.messageId)).toEqual(["m-1", "m-2"]);
    expect(q.B.map((m) => m.messageId)).toEqual(["m-3"]);
  });

  it("enqueue 不重复同一 messageId", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "first");
    s.enqueueChildMessage("A", "m-1", "dup");
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toHaveLength(1);
  });

  it("markChildMessagesConsumed 移出匹配项并返回数量；未知 agentId 返回 0", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "a");
    s.enqueueChildMessage("A", "m-2", "b");
    s.enqueueChildMessage("A", "m-3", "c");
    expect(s.markChildMessagesConsumed("A", ["m-1", "m-3"])).toBe(2);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A.map((m) => m.messageId)).toEqual(["m-2"]);
    expect(useSubagentComposerStore.getState().markChildMessagesConsumed("ZZ", ["m-1"])).toBe(0);
  });

  it("removeChildMessage 本地移出并返回是否命中", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "a");
    expect(s.removeChildMessage("A", "m-1")).toBe(true);
    expect(s.removeChildMessage("A", "m-1")).toBe(false);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toEqual([]);
  });

  it("clearChildMessages 清空并返回被丢弃的数量", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "a");
    s.enqueueChildMessage("A", "m-2", "b");
    s.enqueueChildMessage("B", "m-3", "c");
    expect(s.clearChildMessages("A")).toBe(2);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toBeUndefined();
    expect(useSubagentComposerStore.getState().pendingChildMessages.B).toHaveLength(1);
  });

  it("setTarget 记录 agentId；clear 清空 agentId 但保留队列", () => {
    useSubagentComposerStore.getState().setTarget("cap", "sess", false, "A");
    expect(useSubagentComposerStore.getState().agentId).toBe("A");
    useSubagentComposerStore.getState().enqueueChildMessage("A", "m-1", "a");
    useSubagentComposerStore.getState().clear();
    expect(useSubagentComposerStore.getState().agentId).toBeNull();
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toHaveLength(1);
  });

  it("oldestChildMessage 返回队首，空队列返回 null", () => {
    const s = useSubagentComposerStore.getState();
    expect(s.oldestChildMessage("A")).toBeNull();
    s.enqueueChildMessage("A", "m-1", "first");
    s.enqueueChildMessage("A", "m-2", "second");
    expect(s.oldestChildMessage("A")?.messageId).toBe("m-1");
  });
});

describe("setChildMessagesForTest", () => {
  it("直接设置某 agent 的队列（测试夹具）", () => {
    setChildMessagesForTest("A", [{ messageId: "x", text: "t", sentAt: 1 }]);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toHaveLength(1);
  });
});
```

- [x] **Step 2: 运行确认失败**

Run: `cd web && npx vitest run src/state/subagentComposerStore.test.ts`
Expected: FAIL —— `enqueueChildMessage is not a function` / `clearAllQueues` 不存在。

- [x] **Step 3: 实现**

`types.ts` 三个 view 类型的 `messages` 字段之后（`AgentDirectoryEntry` 放 `depth` 之前）加：

```ts
  /** 本轮已消费的用户消息 id（非累计）。用于把待投递队列项移出。 */
  consumed_message_ids?: string[];
```

`types.ts` 新增（放在 `LocalAgentViewResponse` 之前）：

```ts
/** `POST /agents/children/:cap/message` 的响应。Mirrors `SendChildMessageResponse`. */
export interface SendChildMessageResponse {
  queued: boolean;
  message_id: string;
}
```

`client.ts`：

```ts
  async sendChildMessage(
    sessionId: string,
    capability: string,
    content: string,
  ): Promise<SendChildMessageResponse> {
    return jsonOrThrow(
      await this.scopedFetch(
        `${this.base}/agents/children/${encodeURIComponent(capability)}/message?session_id=${encodeURIComponent(sessionId)}`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ content }),
        },
      ),
    );
  }

  /** 删除一条尚未被消费的子代理消息。`not_found` = 已被消费（与 404 同义）。 */
  async removeChildMessage(
    sessionId: string,
    capability: string,
    messageId: string,
  ): Promise<"removed" | "not_found"> {
    const res = await this.scopedFetch(
      `${this.base}/agents/children/${encodeURIComponent(capability)}/message/${encodeURIComponent(messageId)}?session_id=${encodeURIComponent(sessionId)}`,
      { method: "DELETE" },
    );
    if (res.status === 404) return "not_found";
    if (!res.ok) {
      throw new DaemonError(
        (await res.text().catch(() => "")) || `${res.status} ${res.statusText}`,
        res.status,
      );
    }
    return "removed";
  }
```

（`client.ts` 顶部的 `import type { … }` 把 `SendChildMessageResponse` 加进去。）

`subagentComposerStore.ts` 整体替换为：

```ts
/**
 * Bridge between SubagentDetailPanel (which resolves the scoped navigation
 * capability via polling) and the App-level Composer (which owns send/stop).
 * The panel publishes its target on mount/poll; the App routes Composer
 * callbacks to the child inbox while a subagent tab is active.
 *
 * Also owns the per-subagent pending-message queue. The queue is client
 * state keyed by the server-issued `message_id`: items enter on a successful
 * send and leave when a progress view / trace frame reports the id in
 * `consumed_message_ids`, when the user deletes them, or when the subagent
 * reaches a terminal state.
 */
import { create } from "zustand";

export interface PendingChildMessage {
  messageId: string;
  text: string;
  sentAt: number;
}

export interface SubagentComposerTarget {
  targetCap: string | null;
  rootSessionId: string | null;
  /** Agent id of the subagent the active tab points at (queue key). */
  agentId: string | null;
  terminal: boolean;
  /** Queued messages per agent id; survives tab switches (spec: 队列按 subagent 隔离). */
  pendingChildMessages: Record<string, PendingChildMessage[]>;
  setTarget: (
    cap: string | null,
    rootSessionId: string | null,
    terminal: boolean,
    agentId?: string | null,
  ) => void;
  clear: () => void;
  /** Remove every queue (tests / session reset). */
  clearAllQueues: () => void;
  enqueueChildMessage: (agentId: string, messageId: string, text: string) => void;
  /** Drop the matching items for `agentId`; returns how many were removed. */
  markChildMessagesConsumed: (agentId: string, messageIds: string[]) => number;
  removeChildMessage: (agentId: string, messageId: string) => boolean;
  /** Drop the whole queue for `agentId`; returns how many were discarded. */
  clearChildMessages: (agentId: string) => number;
}

export const useSubagentComposerStore = create<SubagentComposerTarget>((set, get) => ({
  targetCap: null,
  rootSessionId: null,
  agentId: null,
  terminal: false,
  pendingChildMessages: {},
  setTarget: (targetCap, rootSessionId, terminal, agentId = null) =>
    set({ targetCap, rootSessionId, terminal, agentId }),
  // Only the routing target is cleared on unmount — queued messages belong
  // to the agent, not to the tab, and must survive switching away and back.
  clear: () => set({ targetCap: null, rootSessionId: null, agentId: null, terminal: false }),
  clearAllQueues: () => set({ pendingChildMessages: {} }),

  enqueueChildMessage: (agentId, messageId, text) => {
    const queue = get().pendingChildMessages[agentId] ?? [];
    if (queue.some((m) => m.messageId === messageId)) return;
    set({
      pendingChildMessages: {
        ...get().pendingChildMessages,
        [agentId]: [...queue, { messageId, text, sentAt: Date.now() }],
      },
    });
  },

  markChildMessagesConsumed: (agentId, messageIds) => {
    const queue = get().pendingChildMessages[agentId];
    if (!queue || queue.length === 0 || messageIds.length === 0) return 0;
    const consumed = new Set(messageIds);
    const kept = queue.filter((m) => !consumed.has(m.messageId));
    const removed = queue.length - kept.length;
    if (removed === 0) return 0;
    set({
      pendingChildMessages: { ...get().pendingChildMessages, [agentId]: kept },
    });
    return removed;
  },

  removeChildMessage: (agentId, messageId) => {
    const queue = get().pendingChildMessages[agentId];
    if (!queue || !queue.some((m) => m.messageId === messageId)) return false;
    set({
      pendingChildMessages: {
        ...get().pendingChildMessages,
        [agentId]: queue.filter((m) => m.messageId !== messageId),
      },
    });
    return true;
  },

  clearChildMessages: (agentId) => {
    const queue = get().pendingChildMessages[agentId];
    if (!queue || queue.length === 0) return 0;
    const next = { ...get().pendingChildMessages };
    delete next[agentId];
    set({ pendingChildMessages: next });
    return queue.length;
  },
}));

/** Oldest queued message for `agentId` (queue head) or `null`. Read helper for
 *  components; not part of the store to keep the zustand surface small. */
export function oldestChildMessage(
  agentId: string,
): PendingChildMessage | null {
  return useSubagentComposerStore.getState().pendingChildMessages[agentId]?.[0] ?? null;
}

/** Test-only: replace one agent's queue wholesale. */
export function setChildMessagesForTest(
  agentId: string,
  messages: PendingChildMessage[],
): void {
  useSubagentComposerStore.setState((s) => ({
    pendingChildMessages: { ...s.pendingChildMessages, [agentId]: messages },
  }));
}

/** Pure routing decision for the App-level Composer (unit-testable). */
export type ComposerRoute =
  | { kind: "child"; sessionId: string; cap: string; agentId: string }
  | { kind: "main" };

export function resolveComposerTarget(
  activeTabId: string | null,
  target: Pick<SubagentComposerTarget, "targetCap" | "rootSessionId" | "terminal" | "agentId">,
): ComposerRoute {
  if (
    activeTabId?.startsWith("subagent:") &&
    target.targetCap &&
    target.rootSessionId &&
    !target.terminal
  ) {
    return {
      kind: "child",
      sessionId: target.rootSessionId,
      cap: target.targetCap,
      agentId: target.agentId ?? activeTabId.slice("subagent:".length).split(":").pop() ?? "",
    };
  }
  return { kind: "main" };
}
```

更新既有 `resolveComposerTarget` 测试里的 `toEqual({ kind: "child", sessionId: "sess-1", cap: "cap-1" })` 为包含 `agentId`（tab id `subagent:sess-1:n1` → `"n1"`），并给三条 `falls back` 用例的 `Pick` 补 `agentId: null`。

- [x] **Step 4: 运行确认通过**

Run: `cd web && npx vitest run src/state/subagentComposerStore.test.ts && npx tsc --noEmit`
Expected: 全 PASS，tsc 零错误（`Composer.tsx` / `SubagentDetailPanel.tsx` 若因 `setTarget` 签名报错，Task 9/10 处理；此处只要求类型文件本身通过——若 tsc 报错来自 `setTarget` 调用处，先把那两处调用的第 4 参数补 `null`）。

- [x] **Step 5: Commit**

```bash
git add web/src/api/types.ts web/src/api/client.ts web/src/state/subagentComposerStore.ts web/src/state/subagentComposerStore.test.ts
git commit -m "feat(web): add per-subagent pending message queue store and removeChildMessage client"
```

### Task 8: `App.tsx` 发送成功后入队（替代 `toast.success`）

**Files:**
- Modify: `web/src/App.tsx:517-523`（子代理路由分支）

**Interfaces:**
- Consumes: `resolveComposerTarget` 返回的 `agentId`（Task 7）；`enqueueChildMessage`。

- [x] **Step 1: 写失败测试**

`web/src/App.test.tsx` 若不存在则新建（若 App 组件在 vitest 下难以挂载，改为把该分支抽成纯函数 `handleChildSend` 放在 `subagentComposerStore.ts` 并直接测试——推荐后者，App 不再内联逻辑）：

```ts
// web/src/state/subagentComposerStore.test.ts 追加
describe("sendChildMessageOrReport", () => {
  it("成功时以响应 message_id 入队且不弹 toast", async () => {
    const toastSpy = vi.spyOn(toast, "success");
    const send = vi.fn(async () => ({ queued: true, message_id: "srv-1" }));
    await sendChildMessageOrReport({ sessionId: "s", cap: "c", agentId: "A" }, "hello", send);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toEqual([
      { messageId: "srv-1", text: "hello", sentAt: expect.any(Number) },
    ]);
    expect(toastSpy).not.toHaveBeenCalled();
  });

  it("409 时提示且不入队", async () => {
    const errorSpy = vi.spyOn(toast, "error");
    const send = vi.fn(async () => {
      throw new DaemonError("subagent A is Completed — no longer accepting messages", 409);
    });
    await sendChildMessageOrReport({ sessionId: "s", cap: "c", agentId: "A" }, "hello", send);
    expect(errorSpy).toHaveBeenCalledWith(expect.stringContaining("已结束"));
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toBeUndefined();
  });

  it("响应缺 message_id 视为失败并提示", async () => {
    const errorSpy = vi.spyOn(toast, "error");
    const send = vi.fn(async () => ({ queued: true, message_id: "" }));
    await sendChildMessageOrReport({ sessionId: "s", cap: "c", agentId: "A" }, "hello", send);
    expect(errorSpy).toHaveBeenCalled();
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toBeUndefined();
  });
});
```

- [x] **Step 2: 运行确认失败**

Run: `cd web && npx vitest run src/state/subagentComposerStore.test.ts`
Expected: FAIL —— `sendChildMessageOrReport` 未导出。

- [x] **Step 3: 实现**

`subagentComposerStore.ts` 追加：

```ts
import { toast } from "sonner";
import { DaemonError } from "../api/client";

export interface ChildSendTarget {
  sessionId: string;
  cap: string;
  agentId: string;
}

type SendFn = (
  sessionId: string,
  cap: string,
  content: string,
) => Promise<{ queued: boolean; message_id: string }>;

/**
 * Send a message to a subagent inbox and enqueue it on success.
 * Feedback is the queue itself (spec: 发送 SHALL NOT 以 toast 作为唯一反馈);
 * toasts are reserved for failures and the terminal-409 case.
 */
export async function sendChildMessageOrReport(
  target: ChildSendTarget,
  text: string,
  send: SendFn,
): Promise<void> {
  try {
    const res = await send(target.sessionId, target.cap, text);
    if (!res.message_id) {
      toast.error("发送失败：daemon 未返回消息标识");
      return;
    }
    useSubagentComposerStore.getState().enqueueChildMessage(target.agentId, res.message_id, text);
  } catch (e) {
    if (e instanceof DaemonError && e.status === 409) {
      toast.error("该子代理已结束，无法继续对话。");
      return;
    }
    toast.error(`发送失败：${e instanceof Error ? e.message : String(e)}`);
  }
}
```

`App.tsx` 子代理分支改为：

```tsx
                      if (route.kind === "child") {
                        void sendChildMessageOrReport(
                          route,
                          text,
                          client.sendChildMessage.bind(client),
                        );
                        return;
                      }
```

并删除原分支的 `toast.success("消息已发送，…")`。import 处加 `sendChildMessageOrReport`。

- [x] **Step 4: 运行确认通过**

Run: `cd web && npx vitest run src/state/subagentComposerStore.test.ts && npx tsc --noEmit && npm run lint`
Expected: 全 PASS。

- [x] **Step 5: Commit**

```bash
git add web/src/App.tsx web/src/state/subagentComposerStore.ts web/src/state/subagentComposerStore.test.ts
git commit -m "feat(web): enqueue child messages on send instead of toast"
```

### Task 9: `Composer.tsx` 子代理 tab 队列 UI

**Files:**
- Modify: `web/src/features/chat/Composer.tsx`（import 区 :1-12；pending 块 :138-175）
- Test: `web/src/features/chat/Composer.test.tsx`

**Interfaces:**
- Consumes: `useSubagentComposerStore.pendingChildMessages / removeChildMessage / enqueueChildMessage`；`resolveComposerTarget` + `useUiStore.activeTabId` 判定子代理 tab；`DaemonClient` 实例经 prop 传入（Composer 目前不持 client）。
- Produces: `ComposerProps.onRemoveChildMessage(messageId): Promise<"removed" | "not_found">`、`ComposerProps.onResendChildMessage(oldId, newText): Promise<void>`（App 注入，避免 Composer 依赖 client 单例）。

- [x] **Step 1: 写失败测试**

`Composer.test.tsx` 的 `renderComposer` 增加两个可选 prop，并追加：

```tsx
function renderComposerWithChildQueue(
  onSend: (t: string) => void,
  queue: { messageId: string; text: string; sentAt: number }[],
  overrides: Partial<Parameters<typeof Composer>[0]> = {},
) {
  useUiStore.setState({ activeTabId: "subagent:sess-1:n1" });
  useSubagentComposerStore.getState().setTarget("cap-1", "sess-1", false, "n1");
  useSubagentComposerStore.getState().clearAllQueues();
  setChildMessagesForTest("n1", queue);
  return render(
    <SessionStoreContext.Provider value={createSessionStore()}>
      <Composer onSend={onSend} onCommand={() => {}} onStop={() => {}} onSteer={() => {}} {...overrides} />
    </SessionStoreContext.Provider>,
  );
}

describe("Composer child queue", () => {
  beforeEach(() => {
    useUiStore.setState({ activeTabId: null });
    useSubagentComposerStore.getState().clearAllQueues();
    useSubagentComposerStore.getState().clear();
  });

  it("子代理 tab 显示子代理队列，文案为『下一轮读取』且无 Send now", () => {
    renderComposerWithChildQueue(() => {}, [{ messageId: "m-1", text: "check tests", sentAt: 1 }]);
    expect(screen.getByText(/1 queued — 子代理下一轮读取/)).toBeInTheDocument();
    expect(screen.getByLabelText("Queued child message 1")).toHaveValue("check tests");
    expect(screen.queryByLabelText(/Send queued message \d+ now/)).not.toBeInTheDocument();
    expect(screen.queryByText(/sends when the current turn finishes/)).not.toBeInTheDocument();
  });

  it("主 tab 行为不变：仍显示主会话 pendingInputs 与 Send now", () => {
    useUiStore.setState({ activeTabId: "chat" });
    const store = createSessionStore();
    act(() => {
      store.getState().enqueueInput("main pending");
    });
    renderComposer(() => {}, store);
    expect(screen.getByText(/sends when the current turn finishes/)).toBeInTheDocument();
    expect(screen.getByLabelText("Send queued message 1 now")).toBeInTheDocument();
  });

  it("✕ 调 onRemoveChildMessage；not_found 也移出", async () => {
    const onRemoveChildMessage = vi.fn(async () => "not_found" as const);
    renderComposerWithChildQueue(() => {}, [{ messageId: "m-1", text: "x", sentAt: 1 }], { onRemoveChildMessage });
    await userEvent.setup().click(screen.getByLabelText("Remove queued child message"));
    expect(onRemoveChildMessage).toHaveBeenCalledWith("m-1");
    await waitFor(() =>
      expect(useSubagentComposerStore.getState().pendingChildMessages.n1 ?? []).toHaveLength(0),
    );
  });

  it("✕ 在 removed 时同样移出；409 时保留并提示", async () => {
    const onRemoveChildMessage = vi
      .fn()
      .mockResolvedValueOnce("removed")
      .mockRejectedValueOnce(new DaemonError("terminal", 409));
    renderComposerWithChildQueue(
      () => {},
      [
        { messageId: "m-1", text: "a", sentAt: 1 },
        { messageId: "m-2", text: "b", sentAt: 1 },
      ],
      { onRemoveChildMessage },
    );
    const user = userEvent.setup();
    await user.click(screen.getAllByLabelText("Remove queued child message")[0]);
    expect(useSubagentComposerStore.getState().pendingChildMessages.n1.map((m) => m.messageId)).toEqual(["m-2"]);
    await user.click(screen.getAllByLabelText("Remove queued child message")[0]);
    expect(useSubagentComposerStore.getState().pendingChildMessages.n1.map((m) => m.messageId)).toEqual(["m-2"]);
  });

  it("编辑后失焦触发删除+重发（文本未变不触发）", async () => {
    const onResendChildMessage = vi.fn(async () => {});
    const onRemoveChildMessage = vi.fn(async () => "removed" as const);
    renderComposerWithChildQueue(() => {}, [{ messageId: "m-1", text: "old", sentAt: 1 }], {
      onResendChildMessage,
      onRemoveChildMessage,
    });
    const ta = screen.getByLabelText("Queued child message 1");
    const user = userEvent.setup();
    await user.click(ta);
    await user.keyboard(" more");
    await user.tab(); // blur
    expect(onResendChildMessage).toHaveBeenCalledWith("m-1", "old more");

    onResendChildMessage.mockClear();
    const ta2 = screen.getByLabelText("Queued child message 1");
    await user.click(ta2);
    await user.tab();
    expect(onResendChildMessage).not.toHaveBeenCalled();
  });

  it("子代理队列 textarea 内 Enter 为换行，不发送", async () => {
    const onSend = vi.fn();
    renderComposerWithChildQueue(onSend, [{ messageId: "m-1", text: "x", sentAt: 1 }]);
    const ta = screen.getByLabelText("Queued child message 1");
    await userEvent.setup().click(ta);
    await userEvent.setup().keyboard("{Enter}");
    expect(onSend).not.toHaveBeenCalled();
  });
});
```

- [x] **Step 2: 运行确认失败**

Run: `cd web && npx vitest run src/features/chat/Composer.test.tsx`
Expected: FAIL —— 找不到 `1 queued — 子代理下一轮读取`、`Queued child message 1`。

- [x] **Step 3: 实现**

`ComposerProps` 追加：

```tsx
  /** Delete a queued child message on the daemon. `not_found` = already consumed. */
  onRemoveChildMessage?: (messageId: string) => Promise<"removed" | "not_found">;
  /** Edit = delete the old message and re-send `newText` (spec: 不做原地修改). */
  onResendChildMessage?: (oldMessageId: string, newText: string) => Promise<void>;
```

组件顶部取子代理 tab 状态：

```tsx
  const activeTabId = useUiStore((s) => s.activeTabId);
  const composerTarget = useSubagentComposerStore();
  const route = resolveComposerTarget(activeTabId, composerTarget);
  const childQueue = route.kind === "child" ? (composerTarget.pendingChildMessages[route.agentId] ?? []) : [];
```

（import：`useUiStore` from `../../state/uiStore`；`resolveComposerTarget, useSubagentComposerStore` from `../../state/subagentComposerStore`。）

pending 块整体替换为：

```tsx
      {route.kind === "main" && pendingInputs.length > 0 && (
        /* 原主会话 pendingInputs 块原样保留（含 Send now） */
      )}
      {route.kind === "child" && childQueue.length > 0 && (
        <div className="mb-2 space-y-1.5" data-testid="child-queue">
          <div className="flex items-center gap-1.5 px-0.5 text-[11px] text-muted-foreground">
            <Clock size={12} />
            <span>{childQueue.length} queued — 子代理下一轮读取</span>
          </div>
          {childQueue.map((m, i) => (
            <ChildQueueItem
              key={m.messageId}
              index={i}
              message={m}
              onRemove={onRemoveChildMessage}
              onResend={onResendChildMessage}
            />
          ))}
        </div>
      )}
```

`Composer.tsx` 文件底部新增子组件：

```tsx
function ChildQueueItem({
  index,
  message,
  onRemove,
  onResend,
}: {
  index: number;
  message: PendingChildMessage;
  onRemove?: (messageId: string) => Promise<"removed" | "not_found">;
  onResend?: (oldMessageId: string, newText: string) => Promise<void>;
}) {
  const [draft, setDraft] = useState(message.text);
  const removeLocal = useSubagentComposerStore((s) => s.removeChildMessage);
  const enqueue = useSubagentComposerStore((s) => s.enqueueChildMessage);

  // Edit commit happens on blur only (spec decision D-C); Enter is a newline.
  const onBlur = async () => {
    const next = draft.trim();
    if (next === message.text || next === "") {
      setDraft(message.text);
      return;
    }
    if (onResend) {
      await onResend(message.messageId, next);
    }
  };

  const onRemoveClick = async () => {
    if (!onRemove) {
      removeLocal("unknown", message.messageId);
      return;
    }
    try {
      const outcome = await onRemove(message.messageId);
      // Both outcomes drop the local item: `not_found` means the subagent
      // already read it, which the user intended to prevent — inform, don't error.
      removeLocal(message.agentId ?? "", message.messageId);
      if (outcome === "not_found") toast.info("消息已被子代理读取，无法撤回。");
    } catch (e) {
      toast.error(`删除失败：${e instanceof Error ? e.message : String(e)}`);
    }
  };

  return (
    <div className="flex items-start gap-2 rounded-md border border-dashed border-border bg-muted/40 px-2 py-1.5">
      <textarea
        className="max-h-32 min-h-[18px] flex-1 resize-none bg-transparent text-[13px] leading-relaxed outline-none"
        value={draft}
        onChange={(e) => setDraft(e.target.value)}
        onBlur={() => void onBlur()}
        rows={1}
        aria-label={`Queued child message ${index + 1}`}
      />
      <button
        type="button"
        className="mt-0.5 shrink-0 text-muted-foreground hover:text-destructive"
        onClick={() => void onRemoveClick()}
        aria-label="Remove queued child message"
      >
        <X size={14} />
      </button>
    </div>
  );
}
```

> `PendingChildMessage` 没有 `agentId`，`removeLocal` 需要 agentId —— 在 `ChildQueueItem` 的 props 里加 `agentId: string`（Composer 从 `route.agentId` 传入），`onRemoveClick` 用它调用 `removeLocal(agentId, message.messageId)`。`enqueue` 未用则删掉该行。import `toast` from `"sonner"`、`type PendingChildMessage` from store。

`App.tsx` 的 `<Composer …/>` 加两个 prop：

```tsx
                    onRemoveChildMessage={(id) => client.removeChildMessage(rootSessionIdForRoute, capForRoute, id)}
                    onResendChildMessage={async (oldId, newText) => {
                      const t = useSubagentComposerStore.getState();
                      if (!t.targetCap || !t.rootSessionId || !t.agentId) return;
                      await client.removeChildMessage(t.rootSessionId, t.targetCap, oldId).catch(() => {});
                      useSubagentComposerStore.getState().removeChildMessage(t.agentId, oldId);
                      await sendChildMessageOrReport(
                        { sessionId: t.rootSessionId, cap: t.targetCap, agentId: t.agentId },
                        newText,
                        client.sendChildMessage.bind(client),
                      );
                    }}
```

`onRemoveChildMessage` 同样从 `useSubagentComposerStore.getState()` 取 cap / session（写成与 `onResendChildMessage` 同样风格的闭包）。

- [x] **Step 4: 运行确认通过**

Run: `cd web && npx vitest run src/features/chat/Composer.test.tsx && npx tsc --noEmit && npm run lint`
Expected: 全 PASS（既有 Composer 用例不变）。

- [x] **Step 5: Commit**

```bash
git add web/src/features/chat/Composer.tsx web/src/features/chat/Composer.test.tsx web/src/App.tsx
git commit -m "feat(web): render per-subagent pending queue in Composer with delete and blur-edit"
```

### Task 10: `SubagentDetailPanel` 消费移出 + 终态清空 + 发布 `agentId`

**Files:**
- Modify: `web/src/features/panels/SubagentDetailPanel.tsx`（import 区加 `toast`；`load` :96-130 的 `setView(v)` 之后；`setTarget` effect :180-184）
- Test: `web/src/features/panels/SubagentDetailPanel.test.tsx`（`stubFetchRich` 的 `self_view` 夹具 + `composer handoff` describe 之后新增 describe）

**Interfaces:**
- Consumes: `self_view.consumed_message_ids`（Task 5/7）；store 的 `markChildMessagesConsumed / clearChildMessages`（Task 7）。
- Produces: `setTarget(cap, rootSessionId, terminal, agentId=nodeId)`；终态时 `toast.info("子代理已结束，N 条消息未送达")`。

- [x] **Step 1: 写失败测试**

`SubagentDetailPanel.test.tsx` 追加（`stubFetchRich` 需多接受一个可选 `selfViewExtra` 参数合并进 `self_view`——Step 3 一并改）：

```tsx
describe("SubagentDetailPanel pending queue receipts", () => {
  beforeEach(resetStores);
  afterEach(() => vi.unstubAllGlobals());

  it("轮询到 consumed_message_ids 后移出对应队列项", async () => {
    vi.stubGlobal(
      "fetch",
      stubFetchRich(
        { status: "Running", messages: [{ role: "user", content: "initial" }] },
        { consumed_message_ids: ["m-1"] },
      ),
    );
    seedDirectory("Running");
    useSubagentComposerStore.getState().clearAllQueues();
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-1", "a");
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-2", "b");

    renderPanel();

    await waitFor(() =>
      expect(
        useSubagentComposerStore.getState().pendingChildMessages[NODE_ID].map((m) => m.messageId),
      ).toEqual(["m-2"]),
    );
    expect(useSubagentComposerStore.getState().agentId).toBe(NODE_ID);
  });

  it("终态且队列非空时清空并提示未送达数量", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => "");
    vi.stubGlobal(
      "fetch",
      stubFetchRich({ status: "Completed", messages: [{ role: "assistant", content: "done" }] }),
    );
    seedDirectory("Completed");
    useSubagentComposerStore.getState().clearAllQueues();
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-1", "a");
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-2", "b");

    renderPanel();

    await waitFor(() => {
      expect(useSubagentComposerStore.getState().pendingChildMessages[NODE_ID]).toBeUndefined();
    });
    expect(infoSpy).toHaveBeenCalledWith("子代理已结束，2 条消息未送达");
  });

  it("终态但队列为空时不提示", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => "");
    vi.stubGlobal(
      "fetch",
      stubFetchRich({ status: "Completed", messages: [{ role: "assistant", content: "done" }] }),
    );
    seedDirectory("Completed");
    useSubagentComposerStore.getState().clearAllQueues();

    renderPanel();
    await screen.findByText("done");

    expect(infoSpy).not.toHaveBeenCalled();
  });
});
```

import 处加 `import { toast } from "sonner";`。

- [x] **Step 2: 运行确认失败**

Run: `cd web && npx vitest run src/features/panels/SubagentDetailPanel.test.tsx -t "pending queue receipts"`
Expected: 前两个 FAIL（队列未移出 / 未清空），第三个可能 PASS。

- [x] **Step 3: 实现**

`load` 内 `setView(v);` 之前处理回执（`v.self_view.consumed_message_ids`）与终态：

```tsx
      setView(v);
      // 消费回执：按 id 移出待投递队列项（整轮每帧携带同一集合，重复调用幂等）。
      const ids = v.self_view.consumed_message_ids ?? [];
      if (ids.length > 0) {
        useSubagentComposerStore.getState().markChildMessagesConsumed(nodeId, ids);
      }
      // 终态：剩余消息不会再被消费，清空并提示数量。
      if (isTerminal(v.self_view.status)) {
        const discarded = useSubagentComposerStore.getState().clearChildMessages(nodeId);
        if (discarded > 0) {
          toast.info(`子代理已结束，${discarded} 条消息未送达`);
        }
      }
```

`setTarget` effect 改为传 `nodeId`：

```tsx
  useEffect(() => {
    useSubagentComposerStore.getState().setTarget(targetCap, rootSessionId, terminalNow, nodeId);
    return () => useSubagentComposerStore.getState().clear();
  }, [targetCap, rootSessionId, terminalNow, nodeId]);
```

测试文件 `stubFetchRich` 增加第二参数并合并：

```tsx
function stubFetchRich(
  opts: { status: string; messages: ChatMessage[] },
  selfViewExtra: Record<string, unknown> = {},
) {
  // …在返回 /api/v1/agents/children/nav-1 与 /api/v1/agents/self 的 self_view 对象里展开：
  //   self_view: { ...原字段, ...selfViewExtra },
```

既有 `composer handoff` 用例断言 `terminal` 等不变；新增断言 `agentId` 已在第一个用例覆盖。

- [x] **Step 4: 运行确认通过**

Run: `cd web && npx vitest run src/features/panels/SubagentDetailPanel.test.tsx && npx tsc --noEmit && npm run lint`
Expected: 全 PASS。

- [x] **Step 5: Commit**

```bash
git add web/src/features/panels/SubagentDetailPanel.tsx web/src/features/panels/SubagentDetailPanel.test.tsx
git commit -m "feat(web): drop consumed child messages from the queue and clear on terminal"
```

archived-with: 2026-12-26-subagent-message-pending-queue
---

## Part D · TUI 输入模式与队列

### Task 11: `DaemonClient` 两个方法 + `is_submit_key` + 类型与 App 字段

**Files:**
- Modify: `src/tui/client.rs`（`cancel_child` :373 之后）
- Modify: `src/tui/components/input.rs`（`completion_insert_text` :343 之前加自由函数）
- Modify: `src/tui/app/types.rs`（`AppEvent` 枚举；`PendingChildMessage` 结构）
- Modify: `src/tui/app/mod.rs`（`App` struct :90 区；`App::new` 字面量 :427/:485 附近）
- Test: `src/tui/components/input.rs`（新增测试模块）；`src/tui/app/event_key.rs`（Task 12 用）

**Interfaces:**
- Produces:
  - `pub async fn send_child_message(&self, session_id: &str, capability: &str, content: &str) -> anyhow::Result<String>`（返回 `message_id`）
  - `pub async fn remove_child_message(&self, session_id: &str, capability: &str, message_id: &str) -> anyhow::Result<RemoveChildMessageOutcome>`；`#[derive(Debug, PartialEq)] pub enum RemoveChildMessageOutcome { Removed, NotFound }`（409 → `Err`，文案含 `409`）
  - `pub fn is_submit_key(key: KeyEvent) -> bool`
  - `pub struct PendingChildMessage { pub message_id: String, pub text: String }`
  - `AppEvent::SendChildMessageRequested { capability: String, text: String }`、`AppEvent::RemoveHeadChildMessageRequested`、`AppEvent::ChildMessagesUndelivered { node_id: String, count: usize }`
  - `App.pending_child_messages: HashMap<String, Vec<PendingChildMessage>>`、`App.focus_input: Option<InputBox>`

- [x] **Step 1: 写失败测试**

`src/tui/components/input.rs` 末尾新增：

```rust
#[cfg(test)]
mod submit_key_tests {
    use super::is_submit_key;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn plain_enter_submits() {
        assert!(is_submit_key(key(KeyCode::Enter, KeyModifiers::empty())));
        assert!(is_submit_key(key(KeyCode::Enter, KeyModifiers::SHIFT)));
    }

    #[test]
    fn ctrl_j_is_newline_not_submit() {
        assert!(!is_submit_key(key(
            KeyCode::Char('j'),
            KeyModifiers::CONTROL
        )));
    }

    #[test]
    fn other_keys_never_submit() {
        assert!(!is_submit_key(key(KeyCode::Char('a'), KeyModifiers::empty())));
        assert!(!is_submit_key(key(KeyCode::Esc, KeyModifiers::empty())));
        assert!(!is_submit_key(key(
            KeyCode::Enter,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )));
    }
}
```

> **注意**：上面第一条断言 `Shift+Enter` 为 submit 与主输入框现有行为（Shift+Enter = 换行）矛盾——这是刻意写错的「红灯」版本吗？不是。正确语义：**Shift+Enter / Ctrl+J = 换行，不 submit**。把 `plain_enter_submits` 里的第二条改为 `assert!(!is_submit_key(key(KeyCode::Enter, KeyModifiers::SHIFT)));`，并把测试名改为 `plain_enter_submits_shift_enter_does_not`。

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code tui::components::input::submit_key_tests`
Expected: 编译错误 `cannot find function is_submit_key`。

- [x] **Step 3: 实现**

`input.rs`：

```rust
/// Whether `key` should submit the input (vs. insert a newline).
///
/// Mirrors the main input box: unmodified `Enter` submits; `Shift+Enter` and
/// `Ctrl+J` insert a newline (Ctrl+J arrives as `Char('j') + CONTROL` in raw
/// mode). Anything else is not a submit key. Shared by the main input and the
/// focus view's child-message input so the two never drift.
pub fn is_submit_key(key: crossterm::event::KeyEvent) -> bool {
    key.code == KeyCode::Enter
        && !key.modifiers.contains(KeyModifiers::SHIFT)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
}
```

（若 `KeyCode` / `KeyModifiers` 未在该文件顶部 import，补 `use crossterm::event::{KeyCode, KeyModifiers};`。）

`client.rs`：

```rust
/// POST a user message to a child's inbox; returns the server-issued
/// `message_id` the caller uses as the pending-queue key.
pub async fn send_child_message(
    &self,
    session_id: &str,
    capability: &str,
    content: &str,
) -> anyhow::Result<String> {
    let url = format!(
        "{}/api/v1/agents/children/{}/message?session_id={}",
        self.base_url,
        urlencoding::encode(capability),
        urlencoding::encode(session_id)
    );
    let resp = self
        .send_scoped_request(
            Method::POST,
            &url,
        )
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("send_child_message ({})", resp.status());
    }
    #[derive(serde::Deserialize)]
    struct Body {
        #[serde(default)]
        message_id: Option<String>,
    }
    let body: Body = resp.json().await.context("decode send_child_message body")?;
    body.message_id
        .context("daemon returned no message_id")
}

/// Outcome of `DELETE …/message/:id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveChildMessageOutcome {
    /// The message was still queued and is now gone.
    Removed,
    /// No such id in the inbox — it was already consumed (or never existed).
    NotFound,
}

pub async fn remove_child_message(
    &self,
    session_id: &str,
    capability: &str,
    message_id: &str,
) -> anyhow::Result<RemoveChildMessageOutcome> {
    let url = format!(
        "{}/api/v1/agents/children/{}/message/{}?session_id={}",
        self.base_url,
        urlencoding::encode(capability),
        urlencoding::encode(message_id),
        urlencoding::encode(session_id)
    );
    let resp = self.send_scoped_request(Method::DELETE, &url).await?;
    match resp.status() {
        s if s.is_success() => Ok(RemoveChildMessageOutcome::Removed),
        reqwest::StatusCode::NOT_FOUND => Ok(RemoveChildMessageOutcome::NotFound),
        s => anyhow::bail!("remove_child_message ({s})"),
    }
}
```

（`send_scoped_request` 目前只接 `method, url` 且不带 body——在它旁边加一个 `send_scoped_request_with_body(method, url, json: &serde_json::Value)` 变体，内部与原函数相同只是 `.json(json)`；或者把原函数改成接受 `Option<&serde_json::Value>`。二选一，保留 `cancel_child` 调用方式不变。`urlencoding` 若不在依赖里，用 `reqwest::Url::parse` 构造或手写百分号编码；先 `grep -n '^urlencoding' Cargo.toml` 确认。）

`types.rs`：

```rust
/// One user message queued for a subagent, keyed by the server-issued id.
#[derive(Debug, Clone)]
pub struct PendingChildMessage {
    pub message_id: String,
    pub text: String,
}
```

`AppEvent` 追加：

```rust
    /// Focus view input mode: send `text` to the displayed subagent.
    SendChildMessageRequested {
        capability: String,
        text: String,
    },
    /// Focus view `d`: delete the head of the displayed subagent's queue.
    RemoveHeadChildMessageRequested,
    /// A terminal subagent left queued messages undelivered (focus-view notice).
    ChildMessagesUndelivered {
        node_id: String,
        count: usize,
    },
```

`mod.rs`：`App` struct 加

```rust
    /// Pending (sent, not yet consumed) messages per subagent node id.
    pub pending_child_messages: HashMap<String, Vec<PendingChildMessage>>,
    /// Active child-message input inside the focus view (`i` to enter).
    pub focus_input: Option<InputBox>,
```

`App::new` 字面量加 `pending_child_messages: HashMap::new(),` 与 `focus_input: None,`。`server_side.rs::trace_event_to_progress` 的字面量把 Task 2 填的 `consumed_message_ids: Vec::new()` 改为 `consumed_message_ids: ev.consumed_message_ids.clone(),`（Task 6 已让 `TraceEvent` 带字段）。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code tui::components::input && cargo build -p wgenty_code`
Expected: 测试 PASS，构建零错误。

- [x] **Step 5: Commit**

```bash
git add src/tui/client.rs src/tui/components/input.rs src/tui/app/types.rs src/tui/app/mod.rs src/tui/app/server_side.rs
git commit -m "feat(tui): add child-message client calls, is_submit_key and pending queue state"
```

### Task 12: `event_key.rs` 输入模式分层 + `i` / `d` + 主输入框复用 `is_submit_key`

**Files:**
- Modify: `src/tui/app/event_key.rs`（focus view 分支 :19-94；主输入框 Enter 判定 :627-640）
- Test: `src/tui/app/event_key.rs`（`tests` 模块 :754 起；用 `build_app()` + `SubagentTree::upsert` 种节点 + `FocusViewState::build`）

**Interfaces:**
- Consumes: `is_submit_key`、`App.focus_input`、`App.pending_child_messages`、三个新 `AppEvent`（Task 11）。
- Produces: 行为——输入模式下 `Esc` 退输入、`is_submit_key` 发 `SendChildMessageRequested`、`Ctrl+P`/`Ctrl+L` passthrough、其余进 textarea；非输入模式 `i`（非终态）进入、`d`（队列非空）发 `RemoveHeadChildMessageRequested`。

- [x] **Step 1: 写失败测试**

`event_key.rs` 的 `tests` 模块追加：

```rust
    fn seed_running_node(app: &mut App, node_id: &str) {
        app.subagent_tree.upsert(crate::progress::SubagentProgress {
            node_id: node_id.to_string(),
            parent_id: None,
            label: "task: explore".to_string(),
            status: crate::progress::SubagentStatus::Running,
            round: Some(1),
            max_rounds: Some(5),
            current_tool: None,
            current_params: None,
            action_log: vec![],
            text_snapshot: None,
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            started_at: 1,
            elapsed_ms: 1,
            metadata: None,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error_details: None,
            events: vec![],
            messages: vec![],
            consumed_message_ids: vec![],
        });
        let state = FocusViewState::build(node_id, &app.subagent_tree).expect("node seeded");
        app.subagent_focus = Some(state);
    }

    fn enter_input_mode(app: &mut App) {
        app.handle_key_event(KeyCode::Char('i').into());
        assert!(app.focus_input.is_some(), "i must enter input mode");
    }

    #[tokio::test]
    async fn input_mode_arrows_do_not_move_selector_and_esc_keeps_focus_open() {
        let mut app = build_app();
        seed_running_node(&mut app, "n1");
        enter_input_mode(&mut app);
        let before = app.subagent_focus.as_ref().unwrap().selector_index;

        app.handle_key_event(KeyCode::Down.into());
        assert_eq!(app.subagent_focus.as_ref().unwrap().selector_index, before, "↑↓ suspended in input mode");

        app.handle_key_event(KeyCode::Esc.into());
        assert!(app.focus_input.is_none(), "Esc leaves input mode");
        assert!(app.subagent_focus.is_some(), "Esc must NOT close the focus view");
    }

    #[tokio::test]
    async fn input_mode_runes_go_to_textarea_and_enter_sends() {
        let mut app = build_app();
        seed_running_node(&mut app, "n1");
        enter_input_mode(&mut app);
        app.handle_key_event(KeyCode::Char('h').into());
        app.handle_key_event(KeyCode::Char('i').into());
        assert_eq!(app.focus_input.as_ref().unwrap().text(), "hi");

        app.handle_key_event(KeyCode::Enter.into());
        assert!(app.focus_input.is_none(), "Enter sends and exits input mode");
        // 事件经 event_tx 发出；这里只断言已离开输入模式且草稿被取走。
    }

    #[tokio::test]
    async fn shift_enter_inserts_newline_in_input_mode() {
        let mut app = build_app();
        seed_running_node(&mut app, "n1");
        enter_input_mode(&mut app);
        app.handle_key_event(crossterm::event::KeyEvent::new(
            KeyCode::Enter,
            crossterm::event::KeyModifiers::SHIFT,
        ));
        assert!(app.focus_input.is_some(), "Shift+Enter is a newline, not send");
    }

    #[tokio::test]
    async fn i_is_noop_on_terminal_node() {
        let mut app = build_app();
        let mut p = crate::progress::SubagentProgress {
            node_id: "n1".into(),
            parent_id: None,
            label: String::new(),
            status: crate::progress::SubagentStatus::Completed,
            round: None, max_rounds: None, current_tool: None, current_params: None,
            action_log: vec![], text_snapshot: None, text_delta: None, reasoning_delta: None,
            llm_phase: None, started_at: 1, elapsed_ms: 1, metadata: None, progress_delta: None,
            token_budget_k: None, cumulative_tokens: 0, error_details: None, events: vec![],
            messages: vec![], consumed_message_ids: vec![],
        };
        app.subagent_tree.upsert(p.clone());
        p.status = crate::progress::SubagentStatus::Completed;
        app.subagent_tree.upsert(p);
        app.subagent_focus = Some(FocusViewState::build("n1", &app.subagent_tree).unwrap());
        app.handle_key_event(KeyCode::Char('i').into());
        assert!(app.focus_input.is_none(), "terminal node: i does nothing");
    }

    #[tokio::test]
    async fn d_removes_queue_head_and_is_noop_when_empty() {
        let mut app = build_app();
        seed_running_node(&mut app, "n1");
        app.pending_child_messages.insert(
            "n1".to_string(),
            vec![
                crate::tui::app::types::PendingChildMessage { message_id: "m-1".into(), text: "a".into() },
                crate::tui::app::types::PendingChildMessage { message_id: "m-2".into(), text: "b".into() },
            ],
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.event_tx = tx; // 若 event_tx 不是 pub，改用 App::new 内部 channel 的接收端（见 Step 3 备注）

        app.handle_key_event(KeyCode::Char('d').into());
        assert!(matches!(
            rx.try_recv(),
            Ok(AppEvent::RemoveHeadChildMessageRequested)
        ), "d with a non-empty queue requests a head removal");

        app.pending_child_messages.clear();
        app.handle_key_event(KeyCode::Char('d').into());
        assert!(rx.try_recv().is_err(), "empty queue: d is a no-op");
    }

    #[tokio::test]
    async fn ctrl_p_and_ctrl_l_pass_through_in_input_mode() {
        let mut app = build_app();
        seed_running_node(&mut app, "n1");
        enter_input_mode(&mut app);
        app.handle_key_event(crossterm::event::KeyEvent::new(
            KeyCode::Char('p'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        assert!(app.focus_input.is_some(), "Ctrl+P is not swallowed by the textarea");
    }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code tui::app::event_key::tests::input_mode`
Expected: 编译错误 `no field `focus_input`` / 断言失败（`i` 当前被 `_ => return` 吞掉）。

- [x] **Step 3: 实现**

focus view 分支开头（`let mut exit_focus = false; if let Some(ref mut focus) = self.subagent_focus {` 之后、`match key.code {` 之前）插入输入模式层：

```rust
            // ── Input mode (`i`): everything but Esc / Ctrl+P / Ctrl+L / submit
            //    goes to the textarea; navigation and fold shortcuts are suspended.
            if let Some(input) = self.focus_input.as_mut() {
                if key.code == KeyCode::Esc {
                    self.focus_input = None; // leave input mode; focus view stays open
                    return;
                }
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let is_passthrough = ctrl && matches!(key.code, KeyCode::Char('p') | KeyCode::Char('l'));
                if !is_passthrough {
                    if is_submit_key(key) {
                        let text = input.take_text().trim().to_string();
                        self.focus_input = None;
                        if !text.is_empty() {
                            if let Some(cap) = self.subagent_tree.capability_for_child(&focus.node_id) {
                                let _ = self.event_tx.send(AppEvent::SendChildMessageRequested { capability: cap, text });
                            } else {
                                let _ = self.event_tx.send(AppEvent::SystemNotice(
                                    "无法寻址该子代理：它不在当前 local view 的直接子节点中。".to_string(),
                                ));
                            }
                        }
                        return;
                    }
                    // Ctrl+J arrives as Char('j')+CONTROL in raw mode: textarea
                    // inserts a newline for it (same as the main input box).
                    input.textarea.input(key);
                    input.update_style();
                    return;
                }
                // passthrough falls through to the global handlers below.
            }
```

非输入模式：在 `KeyCode::Char('t') => {` 分支之前加两个分支：

```rust
                // `i`: enter input mode on a non-terminal node (spec: terminal → no-op).
                KeyCode::Char('i') if key.modifiers.is_empty() => {
                    if !focus.status.is_terminal() {
                        self.focus_input = Some(crate::tui::components::input::InputBox::new());
                    }
                    return;
                }
                // `d`: delete the head of the displayed subagent's pending queue.
                KeyCode::Char('d') if key.modifiers.is_empty() => {
                    if self
                        .pending_child_messages
                        .get(focus.node_id.as_str())
                        .is_some_and(|q| !q.is_empty())
                    {
                        let _ = self.event_tx.send(AppEvent::RemoveHeadChildMessageRequested);
                    }
                    return;
                }
```

（`InputBox` 若已通过 `use crate::tui::components::input::InputBox` 引入则直接用；`is_submit_key` 同理 from `crate::tui::components::input`。）

主输入框 :627-640 改为复用：

```rust
        if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT) {
            self.input_box.textarea.insert_char('\n');
            self.input_box.update_style();
            return;
        }
        if is_submit_key(key) {
            if !self.input_box.is_empty() {
                let text = self.input_box.take_text();
                let _ = self.event_tx.send(AppEvent::Submit(text));
            }
            return;
        }
        if key.code == KeyCode::Char('j') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.input_box.textarea.insert_char('\n');
            self.input_box.update_style();
            return;
        }
```

> 原逻辑 Ctrl+J 分支在 Enter 之后、且注释说明 raw mode 下 Ctrl+J 不会进 Enter 分支；保持顺序：Shift+Enter → submit → Ctrl+J。测试里 `app.event_tx = tx` 若因私有性不可行，改为在 `build_app()` 之后用 `App::new` 返回的 receiver（若 `App` 暴露 `event_rx`）或在测试里只断言队列状态变化（`d` 分支改为**同时**本地弹出队首并由 `event.rs` 负责远端调用——见 Task 13 的实现选择 A/B，二选一后保持测试一致）。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code tui::app::event_key`
Expected: 新测试 + 既有全部 PASS。

- [x] **Step 5: Commit**

```bash
git add src/tui/app/event_key.rs
git commit -m "feat(tui): focus view input mode (i), delete head (d), shared is_submit_key"
```

### Task 13: `event.rs` 发送 / 删除 / 消费回执 / 终态处理

**Files:**
- Modify: `src/tui/app/event.rs`（`SubagentTraceProgress` 分支 :670-685；新增三个 `AppEvent` 分支）
- Test: `src/tui/app/event.rs` 测试模块（若无则新建；用 `DaemonClient::new("http://localhost:0")` 构造 `App`，直接调用 `app.handle_event(ev)` 或等价的同步处理函数——先确认事件处理入口名）

**Interfaces:**
- Consumes: `DaemonClient::send_child_message / remove_child_message`（Task 11）；`AppEvent` 三变体。
- Produces: 行为——发送成功入队（key = `focus.node_id`）；失败 `SystemNotice` 且**保留**输入与草稿；删除 `Removed`/`NotFound` 都移出，`NotFound` 加提示「已被读取」；trace upsert 后按 `consumed_message_ids` 移出；终态且队列非空 → 清空 + `ChildMessagesUndelivered`。

- [x] **Step 1: 写失败测试**

```rust
    fn running_progress(node: &str, consumed: &[&str], status: crate::progress::SubagentStatus) -> crate::progress::SubagentProgress {
        crate::progress::SubagentProgress {
            node_id: node.into(), parent_id: None, label: String::new(), status,
            round: None, max_rounds: None, current_tool: None, current_params: None,
            action_log: vec![], text_snapshot: None, text_delta: None, reasoning_delta: None,
            llm_phase: None, started_at: 1, elapsed_ms: 1, metadata: None, progress_delta: None,
            token_budget_k: None, cumulative_tokens: 0, error_details: None, events: vec![],
            messages: vec![], consumed_message_ids: consumed.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[tokio::test]
    async fn trace_progress_drops_consumed_messages_from_queue() {
        let mut app = build_app_for_events();
        app.server_side_loop = true;
        app.pending_child_messages.insert("n1".into(), vec![
            PendingChildMessage { message_id: "m-1".into(), text: "a".into() },
            PendingChildMessage { message_id: "m-2".into(), text: "b".into() },
        ]);
        app.handle_event(AppEvent::SubagentTraceProgress(Box::new(running_progress("n1", &["m-1"], SubagentStatus::Running)))).await;
        let q = app.pending_child_messages.get("n1").unwrap();
        assert_eq!(q.iter().map(|m| m.message_id.as_str()).collect::<Vec<_>>(), vec!["m-2"]);
    }

    #[tokio::test]
    async fn terminal_progress_clears_queue_and_notifies() {
        let mut app = build_app_for_events();
        app.server_side_loop = true;
        app.pending_child_messages.insert("n1".into(), vec![
            PendingChildMessage { message_id: "m-1".into(), text: "a".into() },
            PendingChildMessage { message_id: "m-2".into(), text: "b".into() },
        ]);
        app.handle_event(AppEvent::SubagentTraceProgress(Box::new(running_progress("n1", &[], SubagentStatus::Completed)))).await;
        assert!(app.pending_child_messages.get("n1").map_or(true, |q| q.is_empty()));
        let (_, mut sys_rx) = ((), app.system_notice_rx()); // 若无此 API，改为断言 focus.undelivered_notice 已设置（Task 14）
        let _ = &mut sys_rx;
    }

    #[tokio::test]
    async fn terminal_progress_with_empty_queue_does_not_notify() {
        let mut app = build_app_for_events();
        app.server_side_loop = true;
        app.handle_event(AppEvent::SubagentTraceProgress(Box::new(running_progress("n1", &[], SubagentStatus::Completed)))).await;
        assert!(app.pending_child_messages.get("n1").is_none());
    }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code tui::app::event::tests::trace_progress_drops`
Expected: FAIL —— 队列仍含 `m-1`。

- [x] **Step 3: 实现**

`SubagentTraceProgress` 分支在 `self.subagent_tree.upsert(progress);` 之前（progress 被 move 前）加：

```rust
                let progress = *progress;
                // 消费回执：按 id 移出待投递队列（整轮每帧携带，幂等）。
                if !progress.consumed_message_ids.is_empty() {
                    if let Some(q) = self.pending_child_messages.get_mut(progress.node_id.as_str()) {
                        q.retain(|m| !progress.consumed_message_ids.contains(&m.message_id));
                    }
                }
                // 终态：剩余消息不会再被消费 → 清空并通知（spec 场景「Terminal subagent clears the queue」）。
                let undelivered = if progress.status.is_terminal() {
                    self.pending_child_messages
                        .remove(progress.node_id.as_str())
                        .map(|q| q.len())
                        .unwrap_or(0)
                } else {
                    0
                };
                if undelivered > 0 {
                    let node_id = progress.node_id.clone();
                    if let Some(ref mut focus) = self.subagent_focus {
                        focus.show_undelivered_notice(undelivered, std::time::Instant::now());
                    }
                    let _ = self.event_tx.send(AppEvent::ChildMessagesUndelivered { node_id, count: undelivered });
                }
```

新增三个分支：

```rust
            AppEvent::SendChildMessageRequested { capability, text } => {
                let node_id = self.subagent_focus.as_ref().map(|f| f.node_id.clone());
                let Some(node_id) = node_id else { return };
                // Keep the draft until the daemon acks: on failure the user's
                // text is restored into a fresh input box (spec: 失败保留草稿).
                let client = self.daemon_client.clone();
                let session_id = self.session_id.clone();
                let tx = self.event_tx.clone();
                let draft = text.clone();
                tokio::spawn(async move {
                    match client.send_child_message(&session_id, &capability, &text).await {
                        Ok(message_id) => {
                            let _ = tx.send(AppEvent::ChildMessageQueued { node_id, message_id, text });
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::ChildMessageSendFailed { node_id, draft, error: e.to_string() });
                        }
                    }
                });
            }
            AppEvent::ChildMessageQueued { node_id, message_id, text } => {
                self.pending_child_messages.entry(node_id).or_default().push(PendingChildMessage { message_id, text });
            }
            AppEvent::ChildMessageSendFailed { node_id, draft, error } => {
                if self.subagent_focus.as_ref().is_some_and(|f| f.node_id == node_id) {
                    let mut input = crate::tui::components::input::InputBox::new();
                    input.textarea.insert_str(&draft);
                    self.focus_input = Some(input);
                }
                let _ = self.event_tx.send(AppEvent::SystemNotice(format!("发送失败：{error}")));
            }
            AppEvent::RemoveHeadChildMessageRequested => {
                let Some(focus) = self.subagent_focus.as_ref() else { return };
                let node_id = focus.node_id.clone();
                let Some(cap) = self.subagent_tree.capability_for_child(&node_id) else {
                    let _ = self.event_tx.send(AppEvent::SystemNotice("无法寻址该子代理。".into()));
                    return;
                };
                let Some(head) = self.pending_child_messages.get(&node_id).and_then(|q| q.first().cloned()) else { return };
                let client = self.daemon_client.clone();
                let session_id = self.session_id.clone();
                let tx = self.event_tx.clone();
                tokio::spawn(async move {
                    match client.remove_child_message(&session_id, &cap, &head.message_id).await {
                        Ok(RemoveChildMessageOutcome::Removed) => {
                            let _ = tx.send(AppEvent::ChildMessageRemoved { node_id, message_id: head.message_id, already_read: false });
                        }
                        Ok(RemoveChildMessageOutcome::NotFound) => {
                            let _ = tx.send(AppEvent::ChildMessageRemoved { node_id, message_id: head.message_id, already_read: true });
                        }
                        Err(e) => {
                            let _ = tx.send(AppEvent::SystemNotice(format!("删除失败：{e}")));
                        }
                    }
                });
            }
            AppEvent::ChildMessageRemoved { node_id, message_id, already_read } => {
                if let Some(q) = self.pending_child_messages.get_mut(&node_id) {
                    q.retain(|m| m.message_id != message_id);
                }
                if already_read {
                    let _ = self.event_tx.send(AppEvent::SystemNotice("消息已被子代理读取，无法撤回。".into()));
                }
            }
            AppEvent::ChildMessagesUndelivered { count, .. } => {
                let _ = self.event_tx.send(AppEvent::SystemNotice(format!("子代理已结束，{count} 条消息未送达")));
            }
```

> 这需要 `AppEvent` 再加三个内部变体：`ChildMessageQueued { node_id, message_id, text }`、`ChildMessageSendFailed { node_id, draft, error }`、`ChildMessageRemoved { node_id, message_id, already_read }`（在 Task 11 的 types.rs 改动上追加）。`focus.show_undelivered_notice` 在 Task 14 实现。`self.session_id` 字段名以 `mod.rs:109 pub session_id: String` 为准。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code tui::app::event`
Expected: 新测试 PASS，既有 PASS。

- [x] **Step 5: Commit**

```bash
git add src/tui/app/event.rs src/tui/app/types.rs
git commit -m "feat(tui): handle child message send/remove, consumed receipts and terminal cleanup"
```

### Task 14: `FocusView` 渲染：队列行、输入框、transient notice、help

**Files:**
- Modify: `src/tui/components/subagent_focus_view.rs`（`FocusViewState` :184 加字段 + 方法；`render` :376 布局与 :515 help）
- Modify: `src/tui/app/render.rs:21-30`（`FocusView::render` 多传 `pending` 与 `focus_input`）
- Test: `subagent_focus_view.rs` `tests` 模块 :816（用 `TestBackend` 渲染到 `Buffer` 后断言文本，沿用现有渲染测试写法）

**Interfaces:**
- Consumes: `App.pending_child_messages`、`App.focus_input`。
- Produces: `FocusViewState.undelivered_notice: Option<(usize, Instant)>`；`pub fn show_undelivered_notice(&mut self, count: usize, now: Instant)`；`FocusView::render(f, area, state, tree, completed_at, now, spinner_frame, queue: &[PendingChildMessage], input: Option<&mut InputBox>)`。

- [x] **Step 1: 写失败测试**

```rust
    #[test]
    fn queue_row_renders_count_and_oldest_text_and_hides_when_empty() {
        let mut app_tree = SubagentTree::new();
        app_tree.upsert(running_progress_fixture("n1"));
        let state = FocusViewState::build("n1", &app_tree).unwrap();
        let queue = vec![PendingChildMessage { message_id: "m-1".into(), text: "check the tests".into() }];

        let mut buf_with = render_focus(&state, &app_tree, &queue, None);
        let text = buffer_to_string(&buf_with);
        assert!(text.contains("1 queued"), "queue row shows the count: {text}");
        assert!(text.contains("子代理下一轮读取"));
        assert!(text.contains("check the tests"));

        let buf_without = render_focus(&state, &app_tree, &[], None);
        assert!(!buffer_to_string(&buf_without).contains("queued"), "no row when the queue is empty");
    }

    #[test]
    fn help_mentions_i_and_d_only_for_non_terminal() {
        let mut tree = SubagentTree::new();
        tree.upsert(running_progress_fixture("n1"));
        let running = FocusViewState::build("n1", &tree).unwrap();
        assert!(buffer_to_string(&render_focus(&running, &tree, &[], None)).contains("i 发送消息"));
        assert!(buffer_to_string(&render_focus(&running, &tree, &[], None)).contains("d 删除队首"));

        let mut done_tree = SubagentTree::new();
        done_tree.upsert(completed_progress_fixture("n2"));
        let done = FocusViewState::build("n2", &done_tree).unwrap();
        let help = buffer_to_string(&render_focus(&done, &done_tree, &[], None));
        assert!(!help.contains("i 发送消息"), "terminal: no i hint");
    }

    #[test]
    fn undelivered_notice_replaces_queue_row_and_expires() {
        let mut tree = SubagentTree::new();
        tree.upsert(completed_progress_fixture("n2"));
        let mut state = FocusViewState::build("n2", &tree).unwrap();
        let t0 = Instant::now();
        state.show_undelivered_notice(2, t0);
        let text = buffer_to_string(&render_focus_at(&state, &tree, &[], None, t0 + Duration::from_secs(1)));
        assert!(text.contains("子代理已结束，2 条消息未送达"), "{text}");
        let later = buffer_to_string(&render_focus_at(&state, &tree, &[], None, t0 + Duration::from_secs(6)));
        assert!(!later.contains("未送达"), "notice gone after 5s");
    }
```

> `render_focus` / `render_focus_at` / `buffer_to_string` / `running_progress_fixture` / `completed_progress_fixture` 若该测试模块尚无，按模块内既有渲染测试的 helper 命名复用；没有则新建（`TestBackend::new(width, height)` → `FocusView::render(...)` → `backend.buffer()` → 逐行拼接 `cell.symbol()`）。

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code tui::components::subagent_focus_view::tests::queue_row`
Expected: 编译错误 —— `render_focus` 参数不匹配 / `show_undelivered_notice` 不存在。

- [x] **Step 3: 实现**

`FocusViewState` 加：

```rust
    /// 终态时未送达消息的 transient 提示（队列行位置，≤5s）。
    pub undelivered_notice: Option<(usize, Instant)>,
```

`FocusViewState::build` 的字面量加 `undelivered_notice: None,`（其它 `FocusViewState {` 字面量也补）。方法：

```rust
    /// Show "子代理已结束，N 条消息未送达" in the queue-row slot for ≤5s (spec).
    pub fn show_undelivered_notice(&mut self, count: usize, now: Instant) {
        self.undelivered_notice = Some((count, now));
    }

    fn active_notice(&self, now: Instant) -> Option<usize> {
        self.undelivered_notice
            .filter(|(_, at)| now.duration_since(*at) < std::time::Duration::from_secs(5))
            .map(|(count, _)| count)
    }
```

`render` 签名与布局：

```rust
    pub fn render(
        f: &mut Frame,
        area: Rect,
        state: &FocusViewState,
        tree: &SubagentTree,
        completed_at: &HashMap<String, Instant>,
        now: Instant,
        spinner_frame: u8,
        queue: &[crate::tui::app::types::PendingChildMessage],
        input: Option<&mut crate::tui::components::input::InputBox>,
    ) {
        let notice = state.active_notice(now);
        let queue_row_h = if notice.is_some() || !queue.is_empty() { 2u16 } else { 0 };
        let input_h = match input { Some(i) => i.preferred_height(area.width).max(3), None => 0 };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5),        // header
                Constraint::Length(queue_row_h), // ⏳ queue / transient notice
                Constraint::Length(input_h),  // input mode (i)
                Constraint::Min(5),           // timeline
                Constraint::Length(8),        // selector
                Constraint::Length(1),        // help
            ])
            .split(area);
```

队列行 / 提示（`chunks[1]` 高度 >0 时渲染）：

```rust
        if queue_row_h > 0 {
            let line = if let Some(count) = notice {
                Line::styled(
                    format!(" ⚠ 子代理已结束，{count} 条消息未送达"),
                    Style::default().fg(Color::Rgb(243, 139, 168)),
                )
            } else {
                let oldest: String = queue.first().map(|m| m.text.chars().take(80).collect()).unwrap_or_default();
                let ellipsized = if queue.first().map_or(0, |m| m.text.chars().count()) > 80 { format!("{oldest}…") } else { oldest };
                Line::from(vec![
                    Span::styled(format!(" ⏳ {} queued — 子代理下一轮读取", queue.len()), Style::default().fg(Color::Rgb(249, 226, 175))),
                    Span::styled(format!(" · {ellipsized}"), Style::default().fg(Color::Rgb(108, 112, 134))),
                ])
            };
            f.render_widget(Paragraph::new(line).wrap(Wrap { trim: false }), chunks[1]);
        }
```

输入框（`chunks[2]`）：`if let Some(input) = input { input.render(f, chunks[2], Some(Color::Rgb(249, 226, 175))); }`，并且 selector 边框在 `input.is_some()` 时用 `inactive_border`（把 `let selector_border = if input.is_some() { inactive_border } else { active_border };` 放在 selector 渲染处——注意 `input` 在此处已被 `Option<&mut>` 借用，先算 `let in_input = input.is_some();` 再渲染输入框）。

help（替换 :515 的 `format!`）：

```rust
        let mut help_text = format!(
            " \u{2191}\u{2193} navigate  Enter switch/exit  t fold  Esc back  wheel scroll timeline  {}",
            scroll_info
        );
        if !state.status.is_terminal() {
            help_text.push_str("  i 发送消息  d 删除队首");
        }
```

索引更新：原 `chunks[2]`（selector）→ `chunks[4]`，原 `chunks[3]`（help）→ `chunks[5]`，timeline 由 `chunks[1]` → `chunks[3]`。

`render.rs` 调用改为：

```rust
        if let Some(ref focus) = self.subagent_focus {
            let queue = self.pending_child_messages.get(focus.node_id.as_str()).cloned().unwrap_or_default();
            let mut focus_input = self.focus_input.take();
            components::subagent_focus_view::FocusView::render(
                f, area, focus, &self.subagent_tree, &self.completed_at,
                std::time::Instant::now(), self.spinner_frame, &queue, focus_input.as_mut(),
            );
            self.focus_input = focus_input;
            return;
        }
```

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code tui::components::subagent_focus_view`
Expected: 新测试 + 既有 PASS。

- [x] **Step 5: Commit**

```bash
git add src/tui/components/subagent_focus_view.rs src/tui/app/render.rs
git commit -m "feat(tui): render pending queue row, input box and transient undelivered notice in focus view"
```

archived-with: 2026-12-26-subagent-message-pending-queue
---

## Part E · 收尾

### Task 15: 全量自动门槛

**Files:** 无（只跑命令；失败则回到对应 Task 修复，不在此 Task 内改代码）

- [x] **Step 1:** Run: `cargo fmt -- --check`
  Expected: 无输出。若有差异：`cargo fmt` 后 `git add -A && git commit -m "style: cargo fmt"`。
- [x] **Step 2:** Run: `cargo clippy -p wgenty_code --all-targets -- -D warnings`
  Expected: 零 warning。常见命中：`is_some_and` 之外的 `map_or` clippy、未用 import（`PendingChildMessage` 路径）、`needless_borrow`。
- [x] **Step 3:** Run: `cargo test -p wgenty_code`
  Expected: 全绿。特别确认 `teams::subagent_loop::tests`、`teams::trace_sink::tests`、`daemon::handlers::tests`、`tui::app::event_key::tests` 既有用例继续通过。
- [x] **Step 4:** Run: `cd web && npm test && npm run lint && npx tsc --noEmit`
  Expected: vitest 全绿，eslint 零错误，tsc 零错误。
- [x] **Step 5:** Run: `git status --short`
  Expected: 干净（若有 fmt 改动已在 Step 1 提交）。

### Task 16: CHANGELOG

**Files:**
- Modify: `CHANGELOG.md`（`## Unreleased` 下新增 `### Added` 小节；若已有 `### Added` 则追加）

- [x] **Step 1:** 在 `## Unreleased` 下、`### Fixed` 之前插入：

```markdown
### Added

- **子代理消息待投递队列（Web + TUI）**：发给运行中子代理的消息现在立即进入 Composer（Web）/ focus view 队列行（TUI）上方的队列，显示排队数量与文本；子代理在下一轮边界消费后队列项自动移出。队列项可删除（`✕` / `d`，daemon 真正从 inbox 移除）；Web 端编辑 = 失焦后「删除 + 重发」。子代理结束时未送达的消息被清空并提示数量。TUI focus view 新增 `i` 输入模式（Enter 发送，Shift+Enter/Ctrl+J 换行，Esc 退出输入）。发送不再弹「消息已发送」toast。新增 `DELETE /api/v1/agents/children/:capability/message/:message_id`；`send_child_message` 响应新增 `message_id`；progress / trace / view 新增 `consumed_message_ids`。
```

- [x] **Step 2:** Run: `git add CHANGELOG.md && git commit -m "docs(changelog): subagent pending message queue"`

### Task 17: 手动验证（人工执行，不阻塞自动门槛）

**Files:** 无

- [x] **Web：** 子代理运行中发送 → Composer 上方出现 `1 queued — 子代理下一轮读取`，无 toast → 子代理下一轮消费 → 队列消失且面板显示该用户消息 → 发两条后点第一条 `✕` → 子代理下一轮只收到第二条 → 编辑第一条（失焦）→ 新消息排在队尾、旧 id 消失 → 子代理结束后队列清空 + `toast.info("子代理已结束，N 条消息未送达")` → 对终态子代理发送 → `toast.error`。  （**搁置**：自动门槛 fmt/clippy/全量 cargo test/Web vitest+tsc+lint 已全部通过；手动验证需真 daemon + 运行中子代理，由用户在合并前执行，结果回填此处）
- [x] **TUI：** 状态栏 Enter 进 focus view → `i` 出现输入框 → 输入 + Enter → 队列行 `⏳ 1 queued …` → 下一轮消费后队列行消失、timeline 出现用户消息 → `Esc` 退出输入不关 focus view → 终态节点按 `i` 无反应 → 有队列时 `d` 删队首；对已被消费的消息 `d` → 提示「已被读取」。  （**搁置**：自动门槛 fmt/clippy/全量 cargo test/Web vitest+tsc+lint 已全部通过；手动验证需真 daemon + 运行中子代理，由用户在合并前执行，结果回填此处）
- [x] **回归：** 主会话 `pendingInputs` 与「Send now」行为不变；`Ctrl+P` / `Ctrl+L` 在输入模式下仍触发全局处理。  （**搁置**：自动门槛 fmt/clippy/全量 cargo test/Web vitest+tsc+lint 已全部通过；手动验证需真 daemon + 运行中子代理，由用户在合并前执行，结果回填此处）
- [x] **记录：** 把验证结果（通过/失败项）写进 `openspec/changes/subagent-message-pending-queue/tasks.md` 5.3 / 5.4 的勾选说明。  （**搁置**：自动门槛 fmt/clippy/全量 cargo test/Web vitest+tsc+lint 已全部通过；手动验证需真 daemon + 运行中子代理，由用户在合并前执行，结果回填此处）

archived-with: 2026-12-26-subagent-message-pending-queue
---

## Self-Review 记录

- **Spec 覆盖**：`subagent-interaction-visibility`（入队/删除/编辑=删除+重发/消费移出/整轮携带/终态清空/409/隔离/旧格式无回执）→ Task 1–10；`subagent-focus-view`（`i` 输入模式、Esc、终态 `i` 无反应、`d` 删队首、队列行、transient ≤5s、per-subagent）→ Task 11–14。
- **类型一致性**：`message_id: Option<String>`（Rust）/ `message_id: string`（ts）；`RemoveChildMessageOutcome { Removed, NotFound }` ↔ ts `"removed" | "not_found"`；`consumed_message_ids: Vec<String>` ↔ `string[]`；store 方法名 `enqueueChildMessage / markChildMessagesConsumed / removeChildMessage / clearChildMessages / oldestChildMessage` 在 Task 7–10 一致；`PendingChildMessage.messageId`（ts）vs `message_id`（rs）按各自语言惯例。
- **已知实现期决策点**（执行者按代码现状二选一，并在 commit body 记录）：① `DaemonClient::send_scoped_request` 带 body 的方式；② TUI `d` 的本地弹出时机（Task 12 备注）；③ `child_message_fixture` 的 `state` 泄露方式（`mem::forget(temp)`）。

