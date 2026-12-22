---
change: fix-subagent-result-truncation
design-doc: docs/superpowers/specs/2026-12-22-fix-subagent-result-truncation-design.md
base-ref: 8bdf5bbcc25b3638b467dd8aa4515b9d4e57acb0
archived-with: 2026-12-22-fix-subagent-result-truncation
---

# fix-subagent-result-truncation Implementation Plan

> **Superseded note (final review + user decision)**: after the final whole-branch review, two changes were made beyond this plan's original text — (1) the model-fallback `ChildResult.summary` in `src/teams/subagent_loop.rs::attempt_model_fallback` (a 5th delivery site) now uses `tiered_summary`; (2) `sanitize_child_result`'s summary cap was raised from `MAX_INLINE_RESULT_LEN` (4000) to `MAX_FULL_INLINE_LEN` (8000) so the `Offloaded` (4000-8000) tier is not silently clipped. See `openspec/changes/fix-subagent-result-truncation/tasks.md` §4 and design doc D5. Where this plan's "4 个构造点" or "sanitize 阈值不改" wording conflicts, the later decision governs.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 子代理最终回复不再被 500 字符硬截断——4 个 `ChildTerminal` 构造点 + 模型回退构造点统一走 mailbox 三档分层（全量/全量+落盘/摘要+落盘路径），截断显式且可恢复。

**Architecture:** `SubagentResultMailbox` 新增 `tiered_summary` 方法（复用现有 `MAX_INLINE_RESULT_LEN=4000`/`MAX_FULL_INLINE_LEN=8000`/`SUMMARY_HEAD_LEN=1500` 常量与 `store()` JSONL 落盘），4 个构造点把 `chars().take(500)` 替换为该调用；`ChildResult` 契约不动，下游 sanitize 的 summary 上限在最终审查后提升至 8000（见上方 Superseded note）。

**Tech Stack:** Rust（tokio、serde、tracing）；测试 `cargo test`。

## Global Constraints

- `ChildResult` 契约字段集不变：`summary: String` 纯文本承载分层语义
- ~~`sanitize_child_result` 的 4000/8000 阈值不改~~ — superseded: summary 上限提升至 `MAX_FULL_INLINE_LEN` 8000（`src/agent/coordinator.rs:1114-1120`），partial_result 上限仍 8000
- 标记块格式（逐字）：`…[truncated at {content_len} chars — full result at {mailbox_path}; read with file_read]`
- 三档判定按字符数（`chars().count()`，与现有 `offload_if_large` 的 `content.len()` 字节数判定保持同族语义即可，但 `SUMMARY_HEAD_LEN` 截取用 `chars().take()`）
- 落盘失败降级：全量 inline + `tracing::warn!`，不 panic 不阻塞
- 每任务 TDD：先失败测试后实现；`cargo fmt` + `cargo clippy -- -D warnings` 零容忍
- 提交规范：Conventional Commits，英文

archived-with: 2026-12-22-fix-subagent-result-truncation
---

### Task 1: `tiered_summary` 方法与单测

**Files:**
- Modify: `src/teams/subagent_mailbox.rs`（在 `offload_if_large` 之后新增方法；测试追加到文件内 `mod tests`）
- Test: `src/teams/subagent_mailbox.rs`（内联 `mod tests`）

**Interfaces:**
- Consumes: `MAX_INLINE_RESULT_LEN`、`MAX_FULL_INLINE_LEN`、`SUMMARY_HEAD_LEN`（本文件既有常量）；`self.store(subagent_type, description, session_id, content) -> io::Result<PathBuf>`
- Produces: `pub fn tiered_summary(&self, subagent_type: &str, description: &str, session_id: &str, content: &str) -> String`——后续 4 个接线任务消费的稳定签名

- [x] **Step 1: 写失败测试（4 例）**

在 `mod tests` 追加（沿用现有测试的 `SubagentResultMailbox::new(std::env::temp_dir().join("…"))` 模式）：

```rust
#[test]
fn tiered_summary_inline_returns_full_content() {
    let mailbox = SubagentResultMailbox::new(std::env::temp_dir().join("wgenty_test_tiered_inline"));
    let content = "x".repeat(4000);
    let out = mailbox.tiered_summary("explore", "desc", "session1", &content);
    assert_eq!(out, content, "≤4000 must be verbatim inline, no marker");
}

#[test]
fn tiered_summary_offloaded_returns_full_plus_disk_copy() {
    let mailbox = SubagentResultMailbox::new(std::env::temp_dir().join("wgenty_test_tiered_offload"));
    let content = "y".repeat(6000);
    let out = mailbox.tiered_summary("explore", "desc", "session1", &content);
    assert_eq!(out, content, "4000-8000 must be verbatim inline");
    // 落盘副本存在且可读回全文
    let read_back = find_latest_mailbox_entry("wgenty_test_tiered_offload", "session1");
    assert!(read_back.is_some_and(|s| s == content));
}

#[test]
fn tiered_summary_summarized_has_head_marker_and_disk_copy() {
    let mailbox = SubagentResultMailbox::new(std::env::temp_dir().join("wgenty_test_tiered_summ"));
    let content = "z".repeat(9000);
    let out = mailbox.tiered_summary("explore", "desc", "session1", &content);
    assert!(out.starts_with(&"z".repeat(SUMMARY_HEAD_LEN)));
    assert!(out.contains("…[truncated at 9000 chars — full result at "));
    assert!(out.contains("; read with file_read]"));
    assert!(out.len() <= MAX_INLINE_RESULT_LEN, "invariant: ≤4000 so downstream sanitize never fires");
    let read_back = find_latest_mailbox_entry("wgenty_test_tiered_summ", "session1");
    assert!(read_back.is_some_and(|s| s == content));
}

#[test]
fn tiered_summary_disk_failure_degrades_to_full_inline() {
    // 用一个「被普通文件堵住的目录路径」让 store 失败（现有测试同款手法 :474）
    let blocker = std::env::temp_dir().join("wgenty_test_tiered_blocker");
    std::fs::write(&blocker, "not a dir").unwrap();
    let mailbox = SubagentResultMailbox::new(blocker);
    let content = "w".repeat(9000);
    let out = mailbox.tiered_summary("explore", "desc", "session1", &content);
    assert_eq!(out, content, "disk failure degrades to full inline, no truncation");
}
```

`find_latest_mailbox_entry` 是测试辅助：扫描 mailbox 根下 `{subagent_type}/` 目录最新 JSONL，读回 `StoredResult.content`。若现有 tests 模块已有等价辅助直接复用；没有则在 `mod tests` 内新增（约 15 行，用 `std::fs::read_dir` + `serde_json::from_str`）。

- [x] **Step 2: 跑测试确认失败**

Run: `cargo test -p wgenty-code --lib teams::subagent_mailbox::tests::tiered_ -- --nocapture`
Expected: 编译失败（`tiered_summary` 方法不存在）

- [x] **Step 3: 实现 `tiered_summary`**

```rust
/// Tier a terminal-summary string for the `<child-results>` channel.
///
/// Mirrors `offload_if_large`'s three thresholds but returns plain text for
/// the `ChildResult.summary` field (whose contract stays `String`):
/// - `content` ≤ `MAX_INLINE_RESULT_LEN`: verbatim, no marker.
/// - ≤ `MAX_FULL_INLINE_LEN`: verbatim + disk copy.
/// - beyond: `SUMMARY_HEAD_LEN` head + an explicit truncation marker naming
///   the disk path (`file_read`-recoverable). The marker block keeps the
///   total under `MAX_INLINE_RESULT_LEN` so downstream `sanitize_child_result`
///   never re-truncates.
/// On disk failure for any oversized content: full inline (integrity over
/// token control, logged) — same contract as `offload_if_large`.
pub fn tiered_summary(
    &self,
    subagent_type: &str,
    description: &str,
    session_id: &str,
    content: &str,
) -> String {
    let len = content.chars().count();
    if len <= MAX_INLINE_RESULT_LEN {
        return content.to_string();
    }
    match self.store(subagent_type, description, session_id, content) {
        Ok(path) => {
            if len <= MAX_FULL_INLINE_LEN {
                content.to_string()
            } else {
                let head: String = content.chars().take(SUMMARY_HEAD_LEN).collect();
                format!(
                    "{head}…[truncated at {len} chars — full result at {}; read with file_read]",
                    path.display()
                )
            }
        }
        Err(error) => {
            tracing::warn!(
                error = %error,
                "Failed to persist subagent summary; returning full inline (no recovery copy)"
            );
            content.to_string()
        }
    }
}
```

注意：若 `len > MAX_INLINE_RESULT_LEN` 但字节数判定与现有 `offload_if_large` 的 `content.len()`（字节）不一致，以本方法注释为准（chars 计数），两方法独立不共享判定。

- [x] **Step 4: 跑测试确认通过**

Run: `cargo test -p wgenty-code --lib teams::subagent_mailbox::tests::tiered_ -- --nocapture`
Expected: 4 PASS

- [x] **Step 5: fmt + clippy + 提交**

```bash
cargo fmt && cargo clippy -p wgenty-code -- -D warnings 2>&1 | tail -3
git add src/teams/subagent_mailbox.rs
git commit -m "feat(teams): tiered_summary mailbox channel for terminal summaries"
```

archived-with: 2026-12-22-fix-subagent-result-truncation
---

### Task 2: `task.rs` 主路径三处接线

**Files:**
- Modify: `src/tools/meta/task.rs:1177-1206`（terminal 构造 match；mailbox 实例 `mailbox_bg` 已在 :957 可用）

**Interfaces:**
- Consumes: Task 1 的 `tiered_summary(&self, subagent_type: &str, description: &str, session_id: &str, content: &str) -> String`；本任务上下文变量 `st_bg`（subagent type 字符串）、`desc_full_bg`、`sid_bg`（见 :1247 现有 `offload_if_large` 调用同款实参）

- [x] **Step 1: 写失败测试**

在 `task.rs` 现有 tests 模块（或 `task/tests.rs`）追加——若该构造点无直达单测入口，写一个直测 `tiered_summary` 在此路径被使用的集成断言不可行时，改为在 Task 1 单测 + 本步做「替换后编译 + 既有测试全绿」验证（此构造点位于后台 spawn 闭包内，单测需拉起完整 task 工具链，超出合理范围；TDD 证据由 Task 1 单测 + Task 5 端到端覆盖）。**本任务测试策略：既有全量回归无退化 + 手工 diff 复核。**

- [x] **Step 2: 替换三处 `take(500)`**

`Completed` 分支（:1179）：

```rust
let (terminal, content, error_message, summary) = match result {
    Ok(r) => {
        let summary: String = mailbox_bg
            .tiered_summary(&st_bg, &desc_full_bg, &sid_bg, &r);
        (
            ChildTerminal::Completed {
                summary: summary.clone(),
            },
            r,
            None,
            Some(summary),
        )
    }
    Err(e) => {
        let msg = e.full_message();
        let tiered_msg = mailbox_bg.tiered_summary(&st_bg, &desc_full_bg, &sid_bg, &msg);
        (
            ChildTerminal::Failed {
                code: e.code().to_string(),
                message: tiered_msg,
                partial_result: e
                    .partial_result
                    .as_ref()
                    .map(|p| mailbox_bg.tiered_summary(&st_bg, &desc_full_bg, &sid_bg, p)),
                progress: e.progress.clone(),
            },
            format!("Subagent error: {}", msg),
            Some(msg),
            None,
        )
    }
};
```

注意：`mailbox_bg` 是 :957 `self.mailbox.clone()` 的后台闭包捕获变量（`Arc` 或 `SubagentResultMailbox` Clone——按现有 :1246 用法同款）。`partial_result` 原逻辑是 500 截断，改 `tiered_summary` 后 Offloaded 档也全量——`ChildResult.partial_result` 下游 sanitize `MAX_FULL_INLINE_LEN(8000)` 有余量，安全。

- [x] **Step 3: 编译 + 既有测试回归**

Run: `cargo test -p wgenty-code --lib tools::meta::task 2>&1 | tail -5`
Expected: PASS（既有数量不减）

Run: `cargo test -p wgenty-code --lib 2>&1 | tail -3`
Expected: 0 failed

- [x] **Step 4: fmt + clippy + 提交**

```bash
cargo fmt && cargo clippy -p wgenty-code -- -D warnings 2>&1 | tail -3
git add src/tools/meta/task.rs
git commit -m "feat(task): tiered terminal summaries replace 500-char hard truncation"
```

archived-with: 2026-12-22-fix-subagent-result-truncation
---

### Task 3: `run_script.rs` 两处接线

**Files:**
- Modify: `src/tools/meta/run_script.rs:271-287`（terminal 构造；当前无 mailbox 实例）

**Interfaces:**
- Consumes: Task 1 的 `tiered_summary`；`SubagentResultMailbox::default_location()`（`src/teams/subagent_mailbox.rs:158`）
- Produces: 本文件后台闭包内可用的 mailbox 实例

- [x] **Step 1: 构造 mailbox 实例并替换**

在后台闭包内（结果 match 之前，:271 附近）：

```rust
let mailbox = crate::teams::subagent_mailbox::SubagentResultMailbox::default_location();
let (terminal, content) = match result {
    Ok(r) => (
        crate::agent::ChildTerminal::Completed {
            summary: mailbox.tiered_summary("run_script", &description, &session_id, &r),
        },
        r,
    ),
    Err(e) => (
        crate::agent::ChildTerminal::Failed {
            code: "subagent_failed".to_string(),
            message: mailbox.tiered_summary("run_script", &description, &session_id, &e.full_message()),
            partial_result: None,
            progress: None,
        },
        format!("[ERROR] {}", e),
    ),
};
```

`description` / `session_id` 变量名按闭包内既有实参调整（读上下文确认，可能是 `label`/`sid` 等）。`"run_script"` 作为 subagent_type 分目录名。

- [x] **Step 2: 编译 + 回归**

Run: `cargo test -p wgenty-code --lib tools::meta::run_script 2>&1 | tail -5`
Expected: PASS

- [x] **Step 3: fmt + clippy + 提交**

```bash
cargo fmt && cargo clippy -p wgenty-code -- -D warnings 2>&1 | tail -3
git add src/tools/meta/run_script.rs
git commit -m "feat(run_script): tiered terminal summaries with mailbox offload"
```

archived-with: 2026-12-22-fix-subagent-result-truncation
---

### Task 4: `rlm/pipeline.rs` Ok+Err 分支接线（Err 用真实错误内容）

**Files:**
- Modify: `src/tools/meta/rlm/pipeline.rs:505-520` 与 `:790-805`（两处同型 terminal 构造；当前 Err 分支是静态 `"sub-task failed"`）

**Interfaces:**
- Consumes: Task 1 的 `tiered_summary`；`SubagentResultMailbox::default_location()`

- [x] **Step 1: 两处替换**

每处（:511 与 :795 附近）：

```rust
let mailbox = crate::teams::subagent_mailbox::SubagentResultMailbox::default_location();
let terminal = match &result {
    Ok(r) => crate::agent::ChildTerminal::Completed {
        summary: mailbox.tiered_summary("rlm_pipeline", &description, &session_id, r),
    },
    Err(e) => crate::agent::ChildTerminal::Failed {
        code: "subagent_failed".to_string(),
        // 设计裁决：真实错误内容取代静态串——诊断明细不再被丢弃
        message: mailbox.tiered_summary("rlm_pipeline", &description, &session_id, &format!("{e}")),
        partial_result: None,
        progress: None,
    },
};
```

`&format!("{e}")` 处若 `e` 已是 `Display`（`anyhow::Error`/`String`）可直接 `&e.to_string()`——按实际类型调整，禁止 unwrap。变量名按闭包上下文实际命名调整。

- [x] **Step 2: 编译 + RLM 测试回归**

Run: `cargo test -p wgenty-code --lib tools::meta::rlm 2>&1 | tail -5`
Expected: PASS（注意：Err 分支 message 从静态串变真实内容，若有测试断言 `"sub-task failed"` 需同步更新断言——更新前先确认失败原因确属此变更）

- [x] **Step 3: fmt + clippy + 提交**

```bash
cargo fmt && cargo clippy -p wgenty-code -- -D warnings 2>&1 | tail -3
git add src/tools/meta/rlm/pipeline.rs
git commit -m "feat(rlm): pipeline sub-task terminals use tiered summaries with real error content"
```

archived-with: 2026-12-22-fix-subagent-result-truncation
---

### Task 5: `save_minimal_transcript` 接线

**Files:**
- Modify: `src/tools/meta/task/transcript.rs`（`save_minimal_transcript` 内 summary `chars().take(500)`）

**Interfaces:**
- Consumes: Task 1 的 `tiered_summary`；`SubagentResultMailbox::default_location()`

- [x] **Step 1: 替换 summary 截断**

`save_minimal_transcript` 的 `Ok(text)` 分支：

```rust
let mailbox = crate::teams::subagent_mailbox::SubagentResultMailbox::default_location();
let (status, error_message, summary, failure_diagnostics) = match result {
    Ok(text) => (
        TranscriptStatus::Completed,
        None,
        Some(mailbox.tiered_summary("minimal_transcript", description, session_id, text)),
        None,
    ),
    // Err 分支按既有结构保持，仅其 summary 若有 500 截断同样替换
    ...
};
```

保留既有 Err 分支结构，仅替换截断处。注意 `save_minimal_transcript` 是同步函数（`store()` 也是同步 `std::fs` 调用），无 async 障碍。

- [x] **Step 2: 编译 + transcript 测试回归**

Run: `cargo test -p wgenty-code --lib tools::meta::task::transcript 2>&1 | tail -5`
Expected: PASS

- [x] **Step 3: fmt + clippy + 提交**

```bash
cargo fmt && cargo clippy -p wgenty-code -- -D warnings 2>&1 | tail -3
git add src/tools/meta/task/transcript.rs
git commit -m "feat(transcript): minimal-transcript summaries use tiered mailbox channel"
```

archived-with: 2026-12-22-fix-subagent-result-truncation
---

### Task 6: 端到端验证与全量回归

**Files:**
- Modify: `src/agent/coordinator.rs`（tests 模块追加一个 sanitize 交互断言，可选但推荐）或 `tests/`（若集成测试目录更合适）
- Test: 覆盖「>500 且 ≤4000 全量送达」

**Interfaces:**
- Consumes: Task 1-5 全部产物

- [x] **Step 1: 端到端失败测试（可选，若 coordinator sanitize 直测更经济）**

```rust
#[test]
fn sanitize_child_result_preserves_tiered_summary_under_4000() {
    // 模拟 task.rs 产出的 Offloaded 档 summary（6000 字符全量）
    let summary = "e".repeat(6000);
    let result = AgentCoordinator::sanitize_child_result(
        AgentId::new(), ChildTerminalStatus::Completed,
        &summary, None, None,
    );
    // 下游 4000 截断在 Tiered 语义下依然存在（契约不变）——
    // 上游 Offloaded 档 6000 > 4000 会被截到 4000。
    // 这暴露一个设计事实：Offloaded 档全量 6000 仍会被 sanitize 砍到 4000。
    assert_eq!(result.summary.chars().count(), 4000);
}
```

**执行时注意**：若该测试证实 Offloaded 档（4000-8000 全量 inline）会被下游 `sanitize_child_result` 的 4000 截断砍掉——这是设计已知边界（Design Doc D5 依赖「上游分层后 sanitize 实际不触发」的假设仅对 Summarized 档成立）。处理方式：**更新 Design Doc D5 与 delta spec 措辞**（Offloaded 档 4000-8000 的全量靠落盘副本恢复，inline 部分容忍 4000 截断；标记块只在 Summarized 档出现），而不是改 sanitize 阈值（那是更大的契约变更）。把该裁决写进本任务 commit message。

- [x] **Step 2: 全量回归**

```bash
cargo test -p wgenty-code 2>&1 | tail -3
cargo clippy -p wgenty-code -- -D warnings 2>&1 | tail -3
cargo fmt -- --check
```
Expected: 全绿（lib + integration 0 failed；clippy 0 warning；fmt 通过）

- [x] **Step 3: 提交收尾**

```bash
git add -A
git commit -m "test(coord): e2e tiered summary delivery through sanitize boundary"
```

若 Step 1 触发了 D5 修正：额外编辑 `docs/superpowers/specs/2026-12-22-fix-subagent-result-truncation-design.md` 的 D5 小节与 delta spec 对应场景措辞，一并提交。
