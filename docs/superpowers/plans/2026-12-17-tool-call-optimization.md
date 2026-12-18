---
change: tool-call-optimization
design-doc: docs/superpowers/specs/2026-12-17-tool-call-optimization-design.md
base-ref: 3e7ab3594612705742f4cdb02b2363d387047e52
archived-with: 2026-12-18-tool-call-optimization
---

# Tool-call Optimization 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 消除工具调用高频失败与监控盲区：shell 工具语义化重命名、apply_patch 失败上下文回显、denial schema 自包含提示、metrics 账本增加命令头/超时/超大输出维度并补齐 subagent project_path。

**Architecture:** 重命名由 Rust 编译器全量兜底（旧名彻底移除不留 alias）；apply_patch 回显在 `resolve_match` 失败分支内做模糊定位；denial 提示在 `ToolPermissionPolicy::validate_tool_call` 的 `validate_command` 缺参出口（单一出口）增强；metrics 扩展为 SQLite 幂等迁移（v1→v2 加 `command_head` 列）+ 查询层聚合，CLI/daemon/web 三端同步。

**Tech Stack:** Rust（rusqlite、async-trait、serde）、SQLite（WAL）、React/TypeScript（web/）、Vitest（web 测试）、cargo test（Rust）。

## Global Constraints

- 工作目录：所有路径相对于 worktree 根 `.worktrees/tool-call-fail-analysis/`（本计划中路径省略该前缀）。
- **BREAKING**：`execute_command` → `run_shell_command`、`exec_command` → `start_shell_session`；旧名**彻底移除不保留 alias**（工具注册表、prompt 工具表、Rust 引用全部替换）。
- 例外：web `toolDescribe.ts` 与 TUI `util.rs` 的展示映射**保留旧名 case**（历史 session 回放显示原文）；`tool_metrics.db` 历史行保留旧名不回迁。
- 隐私红线：metrics 账本只记元数据；`command_head` 仅命令首 token（allowlist `[A-Za-z0-9\-_./]`，不合规记 `<other>`），**绝不记录命令参数**；apply_patch 回显只进 `ToolError.message`，不落账本。
- 回显上限：±10 行且 ≤2KB，超 2KB 截断并标注。
- denial 的 metrics 记录路径不变：`record_denial` 的 error_code 仍为 `missing_parameter`，分类稳定。
- 命令类工具集合（采集 command_head）：`run_shell_command` / `start_shell_session` / `background` / `run_test`。
- 超大输出阈值：1MB（`output_bytes > 1_048_576`）；command_head top-N 默认 5。
- 执行语义、沙箱策略、超时与输出行为重命名前后完全一致（纯改名，不改逻辑）。
- 验证命令：Rust 用 `cargo test` / `cargo build`；web 用 `cd web && npm test`；openspec 用 `openspec validate tool-call-optimization --strict`。

archived-with: 2026-12-18-tool-call-optimization
---

## Task 1: Shell 工具重命名（execute_command→run_shell_command, exec_command→start_shell_session）

**Files:**
- Rename: `src/tools/execution/execute_command.rs` → `src/tools/execution/run_shell_command.rs`
- Rename: `src/tools/execution/exec_command.rs` → `src/tools/execution/start_shell_session.rs`
- Modify: `src/tools/execution/mod.rs`（模块声明 + re-export）
- Modify: `src/tools/mod.rs`（注册点 ~L257-261、root-cause 白名单 ~L564-565、测试 ~L1163）
- Modify: `src/runtime/guardian.rs`（`shell_text_for_tool` L15、测试 L387/398/409、注释 L11）
- Modify: `src/agent/runtime/timeout.rs`（match 分支 L24/28、全部测试名与断言）
- Modify: `src/permissions/policy.rs`（L66 match 分支）
- Modify: `src/tools/executor.rs`（注释 L130、测试 matcher L351/377/396/421）
- Modify: `src/teams/guarding_tool_port.rs`（如有字面量）
- Modify: `src/teams/subagent_loop.rs`（L68）、`src/teams/subagent.rs`（L160/206 agent 定义 tools 列表）、`src/teams/trace_sink.rs`（L664 测试）
- Modify: `src/tools/meta/task.rs`（描述文本 L531、注释 L1343）、`src/tools/meta/task/tests.rs`（L158/165/288）
- Modify: `src/tui/util.rs`（L92、L588、测试 L916/920/990）、`src/tui/app/types.rs`（L110 测试、L282 注释）、`src/tui/app/input.rs`（L460 注释）、`src/tui/components/tool_runs.rs`（L171 测试）
- Modify: `src/config/agent.rs`（测试 L477/483/488）
- Modify: `src/wasm/client.rs`（match 分支 L235、方法名 `tool_execute_command` L282）
- Modify: `src/daemon/run_loop.rs`（L1622）、`src/daemon/handlers/tool_metrics.rs`（L114 测试）、`src/daemon/handlers/tests.rs`（L2181）
- Modify: `src/tools/execution/kill_session.rs`（L23/32 描述文本）、`src/tools/execution/write_stdin.rs`（L33 描述文本）、`src/tools/execution/background.rs`（L464 描述文本）、`src/tools/execution/session_manager.rs`（L342/481 注释）
- Modify: 注释类（可批量 sed）：`src/utils/fd_limits.rs`、`src/utils/lenient_json.rs`（L306 测试）、`src/exec_session/{coordinator,node_tools,verify_gate}.rs`、`src/org_graph/contract.rs`、`src/sandbox/policy.rs`、`src/tool_metrics/query.rs`（L582/586 测试）
- Modify: `src/prompts/base.md`（L68、L149、L192、L202）
- Modify: `web/src/features/chat/toolDescribe.ts`（L174-175、L249-250）、`web/src/features/chat/toolDescribe.test.ts`
- Modify: `tests/integration/` 全部 7 个文件（见下）

**Interfaces:**
- Consumes: 无（首个任务）。
- Produces:
  - 工具名常量：`"run_shell_command"`（阻塞执行，参数 `command`/`timeout`）、`"start_shell_session"`（交互会话，参数 `command`/`workdir`/`yield_time_ms`/`max_output_chars`）。Task 4 的命令类工具判定、Task 2/3 均依赖这两个新名。
  - 结构体：`RunShellCommandTool`（`new()` / `with_sandbox(Arc<SandboxManager>)`）、`StartShellSessionTool`（`new(Arc<CommandSessionManager>)`），模块路径 `crate::tools::execution::{run_shell_command, start_shell_session}`。

**重命名映射表（逐字替换规则）：**

| 旧 | 新 |
|---|---|
| `execute_command`（字符串字面量） | `run_shell_command` |
| `exec_command`（字符串字面量） | `start_shell_session` |
| `ExecuteCommandTool` | `RunShellCommandTool` |
| `ExecCommandTool` | `StartShellSessionTool` |
| `tool_execute_command`（wasm 方法） | `tool_run_shell_command` |
| 测试函数名 `test_exec_command_*` / `test_timeout_execute_command_*` 等 | 对应新名（`test_start_shell_session_*` / `test_timeout_run_shell_command_*`） |

**TUI/web 展示兼容规则**：`src/tui/util.rs` 的 `desc`/`tool_desc_key` 类函数中，旧名 case **保留**并映射到同一 key（历史 session 回放）；新名 case **新增**。web `toolDescribe.ts` 同理。

- [x] **Step 1: 重命名工具实现文件与结构体**

```bash
cd src/tools/execution
git mv execute_command.rs run_shell_command.rs
git mv exec_command.rs start_shell_session.rs
```

`run_shell_command.rs` 内：
- `pub struct ExecuteCommandTool` → `pub struct RunShellCommandTool`（含 `impl`/`Default`/测试构造点，共约 5 处）
- `fn name(&self) -> &str { "execute_command" }` → `"run_shell_command"`
- `description()` 中 "use exec_command instead" → "use start_shell_session instead"

`start_shell_session.rs` 内：
- `pub struct ExecCommandTool` → `pub struct StartShellSessionTool`
- `fn name()` 返回 `"start_shell_session"`
- `description()` 中 "prefer execute_command with a timeout" → "prefer run_shell_command with a timeout"

`src/tools/execution/mod.rs`：
```rust
pub mod run_shell_command;
pub mod start_shell_session;
// ...
pub use run_shell_command::RunShellCommandTool;
pub use start_shell_session::StartShellSessionTool;
```
注释中 `Shared by \`exec_command\` and \`write_stdin\`` → `start_shell_session`。

- [x] **Step 2: 更新 `src/tools/mod.rs` 注册点与白名单**

```rust
// L257-261 附近
registry.register(Box::new(
    execution::run_shell_command::RunShellCommandTool::with_sandbox(sandbox.clone()),
));
registry.register(Box::new(execution::start_shell_session::StartShellSessionTool::new(
    command_sessions.clone(),
)));
```

```rust
// is_allowed_during_root_cause_wait L564-565
"start_shell_session" | "run_shell_command" | "run_test" | "background" | "write_stdin" | "kill_session"
```

L1163 测试：`"execute_command"` → `"run_shell_command"`，断言消息同步。

- [x] **Step 3: 批量更新其余 Rust 引用（sed + 手工核对）**

按映射表对所有 `.rs` 文件做字面量替换，但**逐类核对**：

```bash
# 结构性替换（安全：结构体/模块路径）
grep -rl 'ExecuteCommandTool' src tests | xargs sed -i '' 's/ExecuteCommandTool/RunShellCommandTool/g'
grep -rl 'ExecCommandTool' src tests | xargs sed -i '' 's/ExecCommandTool/StartShellSessionTool/g'
grep -rl 'execution::execute_command' src tests | xargs sed -i '' 's/execution::execute_command/execution::run_shell_command/g'
grep -rl 'execution::exec_command' src tests | xargs sed -i '' 's/execution::exec_command/execution::start_shell_session/g'
```

**字符串字面量替换（需核对展示兼容例外）**——以下文件直接全替换：
- `src/agent/runtime/timeout.rs`：`"execute_command"`→`"run_shell_command"`、`"exec_command"`→`"start_shell_session"`，测试函数名同步（`test_timeout_execute_command_with_default_timeout` → `test_timeout_run_shell_command_with_default_timeout` 等 6 个），文档表 L11-12 同步。
- `src/permissions/policy.rs` L66：`"run_shell_command" | "start_shell_session" | "background"`。
- `src/runtime/guardian.rs` L15：`"run_shell_command" | "start_shell_session" | "background"`；L11 注释与 3 个测试同步。
- `src/teams/subagent_loop.rs` L68、`src/teams/subagent.rs` L160/206、`src/daemon/run_loop.rs` L1622、hook matcher 字符串 `src/tools/executor.rs` 测试（`"exec_command"` → `"start_shell_session"`）、`src/utils/lenient_json.rs` L306。
- `src/teams/trace_sink.rs` L664、`src/daemon/handlers/tests.rs` L2181、`src/daemon/handlers/tool_metrics.rs` L114、`src/tool_metrics/query.rs` L582/586（测试构造的记录名）。
- 描述/注释文本：`kill_session.rs`（"Terminate a running command session created by start_shell_session"、"Session ID returned by start_shell_session"）、`write_stdin.rs` L33、`background.rs` L464、`session_manager.rs` L342/481、`src/tools/meta/task.rs` L531 描述与 L1343 注释、`src/exec_session/{coordinator,node_tools,verify_gate}.rs`、`src/org_graph/contract.rs`、`src/sandbox/policy.rs`、`src/tui/app/input.rs` L460、`src/utils/fd_limits.rs`。
- `src/config/agent.rs` 测试 3 处、`src/tui/app/types.rs` L110 测试与 L282 注释。
- `src/wasm/client.rs`：match 分支 `"execute_command" => self.tool_run_shell_command(params).await`，方法改名。

**展示兼容（双 case）**：
- `src/tui/util.rs` L92：
  ```rust
  "start_shell_session" | "run_shell_command" | "exec_command" | "execute_command" => Some("run"),
  ```
  L588 同理加新名保留旧名。测试 L916/920/990 中新调用用新名。
- `src/tui/components/tool_runs.rs` L171 测试：`tool_msg("run_shell_command", false)`。
- `src/tools/meta/task/tests.rs` L158/165/288：`"exec_command"` → `"start_shell_session"`。

- [x] **Step 4: 更新 prompt 与 web 前端**

`src/prompts/base.md` 4 处：
- L68：`| Run a known command | \`exec_command\` |` → `start_shell_session`
- L149："run it via \`exec_command\`" → `start_shell_session`
- L192：`| Run a shell command | \`exec_command\` |` → `start_shell_session`
- L202：`| Running a known command | \`exec_command\` directly |` → `start_shell_session`

`web/src/features/chat/toolDescribe.ts`：
```ts
// toolDescKeySegment: 新名加在前，旧名保留
case "start_shell_session":
case "run_shell_command":
case "exec_command":
case "execute_command":
  return "run";
```
`toolLabel`（L249-250）同样处理。`toolDescribe.test.ts` 中新名用例更新（若断言旧名字符串，改新名）。

- [x] **Step 5: 更新 integration tests**

- `tests/integration/integration_test.rs` L18-19：断言 `run_shell_command` / `start_shell_session` 存在；可加断言旧名**不存在**：
  ```rust
  assert!(!tool_names.iter().any(|n| n == "execute_command"));
  assert!(!tool_names.iter().any(|n| n == "exec_command"));
  ```
- `tests/integration/comet_integration_test.rs` L231-304：函数名 `test_exec_command_blocked_in_open_phase` → `test_start_shell_session_blocked_in_open_phase`；hook matcher `"start_shell_session|run_shell_command"`；调用 `"start_shell_session"`；断言消息同步。
- `tests/integration/multiagent_collab.rs` L186-199：函数名 `run_shell_command_respects_context_workdir`；`execution::run_shell_command::RunShellCommandTool::with_sandbox(...)`。
- `tests/integration/tools_test.rs`：`test_exec_command_session_lifecycle` → `test_start_shell_session_session_lifecycle` 等，调用名同步。
- `tests/integration/tool_metrics_e2e.rs` L78/122-123、`daemon_conflicts.rs` L86、`subagent_evaluation.rs` L1145：字符串替换为新名。

- [x] **Step 6: 编译兜底 + 全量测试**

```bash
cargo build 2>&1 | tee /tmp/build.log
grep -E "error\[|error:" /tmp/build.log   # 必须为空；编译器会报出所有遗漏引用
cargo test 2>&1 | tail -5
cd web && npm test -- --run 2>&1 | tail -5 && cd ..
```
预期：`cargo build` 0 error；`cargo test` 全绿；web 测试全绿。

- [x] **Step 7: Commit**

```bash
git add -A
git commit -m "refactor(tools)!: rename execute_command→run_shell_command, exec_command→start_shell_session

BREAKING CHANGE: old tool names removed without alias"
```

archived-with: 2026-12-18-tool-call-optimization
---

## Task 2: apply_patch context_not_found 上下文回显

**Files:**
- Modify: `src/tools/filesystem/apply_patch.rs`（`apply_hunks` L364 错误分支 + 新增 `nearest_context` 函数 + 单测）

**Interfaces:**
- Consumes: 现有 `HunkLine`/`UpdateHunk`/`join_lines`（同文件）。
- Produces:
  - `fn nearest_context(content: &str, old_block: &[String], radius: usize) -> Option<String>`（同文件私有）：返回带行号的片段，如 `"   42 | fn main() {\n   43 |     ..."`，超 2KB 截断并追加 `\n... (truncated)`。
  - `context_not_found` 错误消息格式（追加在原消息后）：
    ```
    Patch context not found in <path>: <old_text>

    Nearest current content in <path> (lines A-B):
    <带行号片段>
    Regenerate the patch against this current content.
    ```

- [x] **Step 1: 写失败测试（追加到 apply_patch.rs 的 `#[cfg(test)] mod tests`；若无测试模块则新建）**

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_not_found_echoes_nearest_snippet() {
        // 目标文件含相似但不完全匹配的文本
        let content = (1..=50)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n")
            .replace("line 25", "fn render() { // changed");
        let hunks = vec![UpdateHunk {
            lines: vec![
                HunkLine::Context("fn render() {".to_string()),
                HunkLine::Remove("old body".to_string()),
            ],
        }];
        let err = apply_hunks(&content, &hunks, Path::new("src/app.rs")).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("context_not_found"));
        assert!(err.message.contains("Nearest current content"), "got: {}", err.message);
        // 含行号（25 行附近）
        assert!(err.message.contains("25"), "got: {}", err.message);
        assert!(err.message.contains("fn render() { // changed"));
        assert!(err.message.contains("Regenerate the patch"));
    }

    #[test]
    fn context_not_found_without_any_candidate_keeps_plain_message() {
        let content = "completely unrelated\ntext here".to_string();
        let hunks = vec![UpdateHunk {
            lines: vec![HunkLine::Context("zzz-no-such-anchor-zzz".to_string())],
        }];
        let err = apply_hunks(&content, &hunks, Path::new("a.txt")).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("context_not_found"));
        assert!(!err.message.contains("Nearest current content"));
    }

    #[test]
    fn context_snippet_truncates_over_2kb() {
        // 构造 200 行、每行 30 字符的文件（窗口 21 行必然 < 2KB 的情况外，
        // 用长行强制超 2KB）
        let long_line = "x".repeat(150);
        let content = (1..=200)
            .map(|i| format!("{long_line}-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let hunks = vec![UpdateHunk {
            lines: vec![HunkLine::Context(format!("{long_line}-100"))],
        }];
        let err = apply_hunks(&content, &hunks, Path::new("big.txt")).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("context_not_found"));
        assert!(err.message.contains("(truncated)"), "got: {}", err.message);
        // 片段部分（从 "Nearest current content" 起算）不超过 2KB + 标注余量
        let snippet = err.message.split("Nearest current content").nth(1).unwrap();
        assert!(snippet.len() <= 2048 + 128, "snippet too large: {}", snippet.len());
    }
}
```

- [x] **Step 2: 运行测试确认失败**

```bash
cargo test --lib tools::filesystem::apply_patch 2>&1 | tail -10
```
预期：编译错误或断言失败（`nearest_context` 不存在 / 消息不含 `Nearest current content`）。

- [x] **Step 3: 实现 `nearest_context` 并接入错误分支**

在 `apply_patch.rs` 中新增（放在 `resolve_match` 之后）：

```rust
/// 模糊定位 old_block 在 content 中最相近的位置，返回带行号的 ±radius 行片段。
/// 锚点取 old_block 首个非空行；得分：trim 后精确相等 = 2，trim 后互为前缀包含 = 1。
/// 无任何候选行（score>0）时返回 None。片段超 2KB 时截断并标注。
fn nearest_context(content: &str, old_block: &[String], radius: usize) -> Option<String> {
    const MAX_SNIPPET_BYTES: usize = 2048;
    let anchor = old_block.iter().find(|l| !l.trim().is_empty())?.trim();

    let lines: Vec<&str> = content.lines().collect();
    let mut best: Option<(usize, u8)> = None; // (line_idx, score)
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let score = if t == anchor {
            2
        } else if t.starts_with(anchor) || anchor.starts_with(t) {
            1
        } else {
            0
        };
        if score > 0 && best.is_none_or(|(_, s)| score > s) {
            best = Some((idx, score));
        }
    }
    let (center, _) = best?;

    let start = center.saturating_sub(radius);
    let end = (center + radius + 1).min(lines.len());
    let mut out = String::new();
    let mut truncated = false;
    for (i, line) in lines.iter().enumerate().take(end).skip(start) {
        let row = format!("{:>5} | {}\n", i + 1, line);
        if out.len() + row.len() > MAX_SNIPPET_BYTES {
            truncated = true;
            break;
        }
        out.push_str(&row);
    }
    if truncated {
        out.push_str("... (truncated)\n");
    }
    Some(format!("lines {}-{}:\n{}", start + 1, end, out))
}
```

`apply_hunks` 错误分支（L364 附近）改为：

```rust
None => {
    // ... 保留现有 tracing::debug! ...
    let mut message = format!(
        "Patch context not found in {}: {}",
        path.display(),
        old_text
    );
    if let Some(snippet) = nearest_context(&content, &old_block, 10) {
        message.push_str(&format!(
            "\n\nNearest current content in {} ({})\nRegenerate the patch against this current content.",
            path.display(),
            snippet
        ));
    }
    return Err(ToolError {
        message,
        code: Some("context_not_found".to_string()),
        exit_code: None,
    });
}
```

注意：`old_block` 在 L328-335 已构造（`Vec<String>`），直接复用。`file_not_found`/`read_error` 分支（`apply_operations` L271-283）**不改**。

> 兼容性检查：`is_none_or` 需 Rust 1.82+；若 crate MSRV 较低，改写为 `best.map_or(true, |(_, s)| score > s)`。先查 `Cargo.toml` 的 `rust-version`（若无则以 `rustc --version` 实测为准，二选一写法以编译通过为准）。

- [x] **Step 4: 运行测试确认通过**

```bash
cargo test --lib tools::filesystem::apply_patch 2>&1 | tail -5
```
预期：3 个新测试 PASS，现有测试不回归。

- [x] **Step 5: Commit**

```bash
git add src/tools/filesystem/apply_patch.rs
git commit -m "feat(apply_patch): echo nearest file snippet on context_not_found"
```

archived-with: 2026-12-18-tool-call-optimization
---

## Task 3: denial schema 自包含提示

**Files:**
- Modify: `src/permissions/policy.rs`（`validate_command` 缺参出口 L287-291 + 新增 schema 描述辅助函数 + 单测）

**Interfaces:**
- Consumes: `Tool::input_schema()`（`crate::tools::Tool` trait，已存在）。
- Produces:
  - `fn missing_param_message(tool: &dyn Tool, tool_name: &str, param: &str) -> String`（policy.rs 私有）：产出 `missing_parameter: command — required parameter missing. Expected: "command" (string): Command to execute`。
  - `validate_tool_call` 行为变更：`run_shell_command`/`start_shell_session`/`background` 缺 `command` 时 `ToolError.message` 含参数名 + 类型 + 描述；`code` 仍为 `Some("missing_parameter")`（Task 4 的记录分类不受影响）。

- [x] **Step 1: 写失败测试（追加到 policy.rs 测试模块）**

现有测试在 `src/permissions/policy.rs` L859+ 使用 `policy.validate_tool_call(&tool, "file_read", &args, &empty_rules())` 模式，并有 mock tool。新增：

```rust
#[test]
fn missing_command_param_message_includes_schema_hint() {
    // 使用真实工具：RunShellCommandTool 的 schema 含 command (string): "Command to execute"
    let tool = crate::tools::execution::run_shell_command::RunShellCommandTool::new();
    let policy = ToolPermissionPolicy::from_settings(&test_settings());
    let rules = empty_rules();
    let err = policy
        .validate_tool_call(&tool, "run_shell_command", &serde_json::json!({}), &rules)
        .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("missing_parameter"));
    assert!(err.message.contains("\"command\""), "got: {}", err.message);
    assert!(err.message.contains("(string)"), "got: {}", err.message);
    assert!(err.message.contains("Command to execute"), "got: {}", err.message);
}
```

（`test_settings()` / `empty_rules()` 复用测试模块现有 helper；若 mock tool 已有 schema 也可改用 mock，但真实工具更能防回归。）

- [x] **Step 2: 运行确认失败**

```bash
cargo test --lib permissions::policy 2>&1 | tail -8
```
预期：新测试 FAIL（消息为 `command is required for run_shell_command`，不含 schema 提示）。

- [x] **Step 3: 实现 schema 提示**

`ToolPermissionPolicy::validate_command` 签名需拿到 `tool` 引用以读 schema。最小改动：`validate_tool_call`（L37）在 match 分支调用处把 `tool` 传入：

```rust
// L66-68
"run_shell_command" | "start_shell_session" | "background" => {
    self.validate_command(tool, tool_name, args, session_rules)
}
```

`validate_command` 改签名与缺参分支：

```rust
fn validate_command(
    &self,
    tool: &dyn Tool,
    tool_name: &str,
    args: &serde_json::Value,
    session_rules: &HashSet<String>,
) -> Result<PolicyDecision, ToolError> {
    let command = args["command"].as_str().ok_or_else(|| ToolError {
        message: missing_param_message(tool, tool_name, "command"),
        code: Some("missing_parameter".to_string()),
        exit_code: None,
    })?;
    // ... 其余逻辑不变 ...
}
```

新增辅助函数（policy.rs 文件级私有）：

```rust
/// Build a self-contained missing-parameter message: parameter name plus its
/// schema type/description so the caller can fix the call in one turn.
fn missing_param_message(tool: &dyn Tool, tool_name: &str, param: &str) -> String {
    let schema = tool.input_schema();
    let prop = &schema["properties"][param];
    let ty = prop["type"].as_str().unwrap_or("unknown");
    let desc = prop["description"].as_str().unwrap_or("");
    if desc.is_empty() {
        format!(
            "missing_parameter: {param} — required parameter missing for {tool_name}. Expected: \"{param}\" ({ty})"
        )
    } else {
        format!(
            "missing_parameter: {param} — required parameter missing for {tool_name}. Expected: \"{param}\" ({ty}): {desc}"
        )
    }
}
```

说明：`guarding_tool_port.rs`（L294 调用 `validate_tool_call_shared`）与 daemon `run_loop.rs`（L780）均走同一出口，自动受益，无需改动。`record_denial` 仍传 `e.code`（`missing_parameter`），分类不变。

- [x] **Step 4: 运行确认通过**

```bash
cargo test --lib permissions::policy 2>&1 | tail -5
```
预期：新测试 PASS，L859+ 既有测试不回归。

- [x] **Step 5: Commit**

```bash
git add src/permissions/policy.rs
git commit -m "feat(permissions): self-contained schema hint in missing_parameter denials"
```

archived-with: 2026-12-18-tool-call-optimization
---

## Task 4: metrics 维度扩展（schema v2 + command_head + timeout/oversized + project_path）

**Files:**
- Modify: `src/tool_metrics/ledger.rs`（`SCHEMA_VERSION` L17、`ToolCallRecord` L53、三个构造器、`with_command_head` builder、`migrate` L187、`insert_record` L223、单测 L396+）
- Modify: `src/tool_metrics/mod.rs`（新增 `sanitize_command_head` + re-export）
- Modify: `src/tool_metrics/query.rs`（`ToolCallGroup` L154、`ToolMetricsSummary` L198、新增 `TimeoutStats`/`OversizedStats`、`query_summary_conn` L381 聚合、空 summary 分支 L359、单测）
- Modify: `src/tools/mod.rs`（`execute_with_context` record 构造 L587-618：填 command_head）
- Modify: `src/teams/guarding_tool_port.rs`（`record_denial` L117 加 project_path）
- Modify: `src/cli/headless_runtime.rs`（`record_denial` L171 加 project_path；`RegistryToolPort` 需持有 root）
- Modify: `src/tool_metrics/mod.rs`（`record_denial` 加可选 project_path 参数或新 builder——见 Step 2 决策）
- Modify: `src/daemon/run_loop.rs`（`record_denial` L657 加 project_path：`self.root`）
- Modify: `src/cli/tool_metrics.rs`（`render_text` 渲染新维度 + 测试）
- Modify: `src/daemon/handlers/tool_metrics.rs`（透传，serde 自动；测试断言更新 L114 附近）
- Modify: `web/src/api/types.ts`（`ToolCallGroup`/`ToolMetricsSummary` 新字段 L870-910）
- Modify: `web/src/features/tool-metrics/ToolMetricsView.tsx`（新增 Timeouts/Oversized 区块、command_heads 展示）与 `ToolMetricsView.test.tsx`

**Interfaces:**
- Consumes: Task 1 的新工具名（命令类工具判定用 `"run_shell_command" | "start_shell_session" | "background" | "run_test"`）。
- Produces:
  - `pub fn sanitize_command_head(command: &str) -> String`（`crate::tool_metrics`）：`command.split_whitespace().next()`，allowlist `[A-Za-z0-9\-_./]` 全字符合规则返回该 token，否则 `"<other>"`；空命令返回 `"<other>"`。
  - `ToolCallRecord.command_head: Option<String>` + `pub fn with_command_head(mut self, head: Option<String>) -> Self`。
  - `pub struct TimeoutStats { pub count: u64, pub top: Vec<TimeoutEntry> }`、`pub struct TimeoutEntry { pub tool_name: String, pub duration_ms: u64 }`、`pub struct OversizedStats { pub count: u64, pub by_tool: Vec<(String, u64)> }`（均 Serialize/Deserialize）。
  - `ToolCallGroup.command_heads: Vec<(String, u64)>`（top-5，NULL 计为 `<unknown>`）。
  - `ToolMetricsSummary.timeouts: TimeoutStats`、`ToolMetricsSummary.oversized_outputs: OversizedStats`。
  - `crate::tool_metrics::record_denial` 签名变更为 `record_denial(tool_name, session_id, agent_id, reason, duration_ms, project_path: Option<&str>)`（见 Step 2）。

- [x] **Step 1: 写失败测试 — schema 迁移幂等 + command_head 列**

`src/tool_metrics/ledger.rs` 测试模块新增：

```rust
#[test]
fn migrate_v1_to_v2_adds_command_head_idempotently() {
    let path = temp_db("migrate-v2");
    // 构造 v1 库：手动建表（无 command_head）+ user_version=1
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tool_calls (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                occurred_at_ms INTEGER NOT NULL,
                session_id TEXT NOT NULL,
                agent_id TEXT, agent_role TEXT,
                tool_name TEXT NOT NULL, tool_source TEXT NOT NULL,
                outcome TEXT NOT NULL, category TEXT, error_code TEXT,
                duration_ms INTEGER NOT NULL, output_bytes INTEGER NOT NULL,
                exit_code INTEGER, project_path TEXT
            );
            PRAGMA user_version = 1;",
        )
        .unwrap();
    }
    // 第一次迁移
    let conn = open_tool_metrics_db(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(tool_calls)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(cols.iter().any(|c| c == "command_head"));
    drop(conn);
    // 第二次打开（幂等，不报错）
    let conn2 = open_tool_metrics_db(&path).unwrap();
    let version2: i64 = conn2
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version2, 2);
}

#[test]
fn record_round_trips_command_head() {
    let path = temp_db("cmd-head");
    let ledger = ToolMetricsLedger::open(&path).unwrap();
    let record = ToolCallRecord::success(1, "s1", "run_shell_command", "builtin", 5, 10)
        .with_command_head(Some("cargo".to_string()));
    ledger.record(record);
    ledger.drop_flush();
    let conn = open_tool_metrics_db(&path).unwrap();
    let head: Option<String> = conn
        .query_row("SELECT command_head FROM tool_calls", [], |r| r.get(0))
        .unwrap();
    assert_eq!(head.as_deref(), Some("cargo"));
}
```

- [x] **Step 2: 写失败测试 — sanitize 与查询聚合**

`src/tool_metrics/mod.rs` 测试模块（若无则新建 `#[cfg(test)] mod tests`）：

```rust
#[test]
fn sanitize_command_head_allowlist() {
    assert_eq!(sanitize_command_head("cargo test"), "cargo");
    assert_eq!(sanitize_command_head("git status"), "git");
    assert_eq!(sanitize_command_head("./scripts/deploy.sh --prod"), "./scripts/deploy.sh");
    assert_eq!(sanitize_command_head(""), "<other>");
    assert_eq!(sanitize_command_head("   "), "<other>");
    assert_eq!(sanitize_command_head("echo $SECRET"), "echo");
    assert_eq!(sanitize_command_head("$(rm -rf /)"), "<other>"); // 含非法字符
    assert_eq!(sanitize_command_head("python3 -m pytest"), "python3");
}
```

`src/tool_metrics/query.rs` 测试模块新增：

```rust
#[test]
fn summary_includes_timeouts_oversized_and_command_heads() {
    let path = temp_db("summary-v2");
    let ledger = ToolMetricsLedger::open(&path).unwrap();
    // 2 个 timeout 失败（不同耗时）
    ledger.record(fail("run_shell_command", "timeout", 120_000, 2000)
        .with_command_head(Some("cargo".into())));
    ledger.record(fail("start_shell_session", "command_timeout", 60_000, 2001)
        .with_command_head(Some("npm".into())));
    // 1 个超大输出成功（>1MB）
    ledger.record(ok("run_shell_command", 300, 2 * 1024 * 1024, 2002)
        .with_command_head(Some("cargo".into())));
    // 1 个旧记录：command_head NULL
    ledger.record(ok("grep", 10, 100, 2003));
    ledger.drop_flush();

    let s = query_summary(&path, &ToolCallFilter::default(), 10).unwrap();
    assert_eq!(s.timeouts.count, 2);
    assert_eq!(s.timeouts.top.len(), 2);
    assert_eq!(s.timeouts.top[0].tool_name, "run_shell_command");
    assert_eq!(s.timeouts.top[0].duration_ms, 120_000);
    assert_eq!(s.oversized_outputs.count, 1);
    assert_eq!(
        s.oversized_outputs.by_tool,
        vec![("run_shell_command".to_string(), 1)]
    );
    let shell = s
        .tools
        .iter()
        .find(|g| g.tool_name == "run_shell_command")
        .unwrap();
    assert_eq!(
        shell.command_heads,
        vec![("cargo".to_string(), 2)]
    );
    let grep = s.tools.iter().find(|g| g.tool_name == "grep").unwrap();
    assert_eq!(grep.command_heads, vec![("<unknown>".to_string(), 1)]);
}
```

- [x] **Step 3: 运行确认失败**

```bash
cargo test --lib tool_metrics 2>&1 | tail -8
```
预期：编译失败（`command_head` / `with_command_head` / `sanitize_command_head` / `timeouts` 不存在）。

- [x] **Step 4: 实现 ledger 迁移 v1→v2**

`src/tool_metrics/ledger.rs`：

```rust
const SCHEMA_VERSION: i64 = 2; // L17
```

`ToolCallRecord`（L53）加字段：
```rust
    pub project_path: Option<String>,
    /// Sanitized first token of the command for command-class tools.
    pub command_head: Option<String>,
```
三个构造器（`success`/`failure`/`denied`）初始化 `command_head: None`，并加 builder：
```rust
    pub fn with_command_head(mut self, head: Option<String>) -> Self {
        self.command_head = head;
        self
    }
```

`migrate`（L187）改为分版本：

```rust
fn migrate(conn: &Connection) -> Result<(), rusqlite::Error> {
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    let current: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current < 1 {
        conn.execute_batch(
            "
            BEGIN IMMEDIATE;
            CREATE TABLE IF NOT EXISTS tool_calls (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                occurred_at_ms INTEGER NOT NULL,
                session_id TEXT NOT NULL,
                agent_id TEXT,
                agent_role TEXT,
                tool_name TEXT NOT NULL,
                tool_source TEXT NOT NULL,
                outcome TEXT NOT NULL,
                category TEXT,
                error_code TEXT,
                duration_ms INTEGER NOT NULL,
                output_bytes INTEGER NOT NULL,
                exit_code INTEGER,
                project_path TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_tool_calls_time ON tool_calls(occurred_at_ms);
            CREATE INDEX IF NOT EXISTS idx_tool_calls_tool_time ON tool_calls(tool_name, occurred_at_ms);
            CREATE INDEX IF NOT EXISTS idx_tool_calls_session_time ON tool_calls(session_id, occurred_at_ms);
            CREATE INDEX IF NOT EXISTS idx_tool_calls_outcome ON tool_calls(outcome, occurred_at_ms);
            PRAGMA user_version = 1;
            COMMIT;
            ",
        )?;
    }
    // v1 -> v2: add command_head (idempotent via column-existence check)
    let has_command_head: bool = {
        let mut stmt = conn.prepare("PRAGMA table_info(tool_calls)")?;
        let cols = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        cols.iter().any(|c| c == "command_head")
    };
    if !has_command_head {
        conn.execute_batch(
            "
            BEGIN IMMEDIATE;
            ALTER TABLE tool_calls ADD COLUMN command_head TEXT;
            PRAGMA user_version = 2;
            COMMIT;
            ",
        )?;
    } else {
        // Column already present (e.g. partially migrated DB); just stamp version.
        conn.execute_batch("PRAGMA user_version = 2;")?;
    }
    Ok(())
}
```

`insert_record`（L223）SQL 加第 14 列：
```rust
"INSERT INTO tool_calls (
    occurred_at_ms, session_id, agent_id, agent_role, tool_name, tool_source,
    outcome, category, error_code, duration_ms, output_bytes, exit_code, project_path, command_head
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
```
params 追加 `record.command_head`。

- [x] **Step 5: 实现 sanitize_command_head**

`src/tool_metrics/mod.rs` 新增并 re-export：

```rust
/// Sanitized first token of a shell command for the metrics ledger.
/// Allowlist: ASCII alphanumerics plus `-_./`; anything else → `<other>`.
/// Arguments are never recorded.
pub fn sanitize_command_head(command: &str) -> String {
    let Some(head) = command.split_whitespace().next() else {
        return "<other>".to_string();
    };
    if !head.is_empty()
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        head.to_string()
    } else {
        "<other>".to_string()
    }
}
```

- [x] **Step 6: 接入记录路径（command_head 填充）**

`src/tools/mod.rs` `execute_with_context`（L582-618）：metrics 启用分支内、构造 record 之后加：

```rust
let command_head = match name {
    "run_shell_command" | "start_shell_session" | "background" | "run_test" => input
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(crate::tool_metrics::sanitize_command_head),
    _ => None,
};
```
注意 `input` 在 L583 被 move 进 `execute_with_context_inner`——需要先取 command_head 再调用，即把上述提取放在 `let result = ...` **之前**（`input` 尚未 move 时提取 `Option<String>`），record 构造后 `.with_command_head(command_head)` 链上。`run_test` 无 `command` 参数时 `map` 自然得 `None`。

> `run_test` 的命令字段名需核对其实现（`src/tools/execution/run_test.rs` 的 input_schema）：若无 `command` 参数，则从实际命令参数名提取；若完全没有命令文本参数，则跳过 run_test（在 match 中移除并注释说明）。实施时先读该文件确认。

daemon/teams 路径走 `registry.execute_with_context`（`guarding_tool_port.rs` L341、`run_loop.rs` L842），自动覆盖，无额外改动。

- [x] **Step 7: record_denial 增加 project_path 参数并补齐三处调用点**

`src/tool_metrics/mod.rs`：

```rust
pub fn record_denial(
    tool_name: &str,
    session_id: &str,
    agent_id: Option<&str>,
    reason: &str,
    duration_ms: u64,
    project_path: Option<&str>,
) {
    // ... 原有逻辑 ...
    let record = ToolCallRecord::denied(/* ... */)
        .with_agent(agent_id, None)
        .with_project_path(project_path);
    record_global(record);
}
```

调用点更新（编译器会报全）：
- `src/teams/guarding_tool_port.rs` L122：`self.workdir.as_deref().and_then(|p| p.to_str())`。
- `src/cli/headless_runtime.rs` L171：`RegistryToolPort` 增加 `project_root: PathBuf` 字段，`new()` 用 `crate::utils::current_project_root()` 填充，调用处传 `Some(self.project_root.to_string_lossy().as_ref())`（注意临时值生命周期：先绑定 `let root = self.project_root.to_string_lossy().to_string();` 再 `Some(root.as_str())`）。
- `src/daemon/run_loop.rs` L657：`Some(self.root.to_string_lossy().as_ref())` 同样先绑定局部变量（`self.root` 字段名以实际为准，L2023 附近用 `state.effective_session_root`；`RootToolPort` 已有 `root` 字段，见 L811 `self.task_router.for_project(&self.root)`）。
- `src/tools/executor.rs` L232（hook_blocked）：root executor 无 workdir 直挂参数，传 `None` 并在该处注释「root 路径经 execute_with_context 的 ToolContext.workdir 记录，denial 发生更早暂无 workdir」；若 `ToolContext` 在 `execute_with_hooks` 可用（L197 签名有 `context`），则传 `context.workdir.and_then(|p| p.to_str())`。**实施时以签名为准**：`execute_with_hooks` 有 context，用后者。

- [x] **Step 8: 查询层聚合**

`src/tool_metrics/query.rs`：

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimeoutEntry {
    pub tool_name: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimeoutStats {
    pub count: u64,
    /// Slowest timeouts first, capped at top_n.
    pub top: Vec<TimeoutEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OversizedStats {
    pub count: u64,
    /// (tool_name, count), most first.
    pub by_tool: Vec<(String, u64)>,
}
```

`ToolCallGroup` 加 `pub command_heads: Vec<(String, u64)>`；`ToolMetricsSummary` 加 `pub timeouts: TimeoutStats`、`pub oversized_outputs: OversizedStats`。

`query_summary_conn`（L381）改造：
1. SQL 改为 `SELECT tool_name, tool_source, outcome, category, duration_ms, output_bytes, command_head FROM tool_calls{where}`（command_head 列在 v2 已保证存在）。
2. 行循环中额外收集：
   - `command_head` 按 `(tool, source)` 组计数到 `HashMap<(String,String), HashMap<String,u64>>`，NULL → `"<unknown>"`。
   - `category == "timeout"` 的行：`(tool_name, duration)` push 到 `timeout_rows: Vec<(String, i64)>`。
   - `bytes > 1_048_576` 的行：总计数 + `HashMap<String, u64>` 按 tool 计数。
3. 组装：`command_heads` 每组排序取 top-5（count desc, name asc）；`timeouts.top` 按 duration desc 取 `top_n`；`oversized.by_tool` 按 count desc, name asc。
4. 空库分支（L359 `query_summary`）补零值：`timeouts: TimeoutStats { count: 0, top: vec![] }`、`oversized_outputs: OversizedStats { count: 0, by_tool: vec![] }`。

`src/tool_metrics/mod.rs` re-export 新类型：`pub use query::{..., OversizedStats, TimeoutEntry, TimeoutStats};`。

- [x] **Step 9: CLI 渲染 + daemon handler + web 类型/视图**

`src/cli/tool_metrics.rs` `render_text` 追加（在 failure_reasons 区块之后）：

```rust
if summary.timeouts.count > 0 {
    out.push('\n');
    out.push_str(&format!("timeouts: {}\n", summary.timeouts.count));
    for e in &summary.timeouts.top {
        out.push_str(&format!("  {:<28} {}\n", e.tool_name, ms(e.duration_ms)));
    }
}
if summary.oversized_outputs.count > 0 {
    out.push('\n');
    out.push_str(&format!("oversized outputs (>1MB): {}\n", summary.oversized_outputs.count));
    for (tool, n) in &summary.oversized_outputs.by_tool {
        out.push_str(&format!("  {:<28} {}\n", tool, n));
    }
}
```
（`ms()` helper 已存在于该文件 L60 附近。）既有测试若断言完整文本输出，同步更新期望值。

`src/daemon/handlers/tool_metrics.rs`：serde 透传，无代码改动；L90-130 测试的 `ToolCallRecord::denied` 构造不受影响（新字段有默认值），但如断言序列化 JSON 字段全集则需补 `command_head`/`timeouts`/`oversized_outputs`。

`web/src/api/types.ts`：
```ts
export interface TimeoutEntry {
  tool_name: string;
  duration_ms: number;
}
export interface TimeoutStats {
  count: number;
  top: TimeoutEntry[];
}
export interface OversizedStats {
  count: number;
  by_tool: [string, number][];
}
export interface ToolCallGroup {
  // ...existing...
  command_heads: [string, number][];
}
export interface ToolMetricsSummary {
  totals: ToolCallTotals;
  tools: ToolCallGroup[];
  failure_reasons: FailureBucket[];
  timeouts: TimeoutStats;
  oversized_outputs: OversizedStats;
}
```

`web/src/features/tool-metrics/ToolMetricsView.tsx`：在 "Top failure reasons" section 之后新增两个 section（结构仿照现有 table）：
- "Timeouts"：`summary.timeouts.count > 0` 时渲染 `top` 列表（tool + duration）。
- "Oversized outputs (>1MB)"：`summary.oversized_outputs.count > 0` 时渲染 `by_tool`。
`ToolMetricsView.test.tsx` 的 mock summary 对象补新字段（`timeouts: { count: 0, top: [] }`、`oversized_outputs: { count: 0, by_tool: [] }`、每个 group 补 `command_heads: []`），并加一条渲染断言：

```ts
// 示例（按现有测试风格调整选择器）
expect(screen.getByText(/oversized outputs/i)).toBeInTheDocument();
```

- [x] **Step 10: 运行全部 metrics 测试**

```bash
cargo test --lib tool_metrics 2>&1 | tail -5
cargo test --lib tools:: 2>&1 | tail -3
cargo test --test integration tool_metrics 2>&1 | tail -3   # tool_metrics_e2e
cd web && npm test -- --run tool-metrics 2>&1 | tail -5 && cd ..
```
预期：全绿。

- [x] **Step 11: Commit**

```bash
git add src/tool_metrics/ src/tools/mod.rs src/teams/guarding_tool_port.rs src/cli/headless_runtime.rs src/cli/tool_metrics.rs src/daemon/ src/tools/executor.rs web/src/api/types.ts web/src/features/tool-metrics/
git commit -m "feat(tool-metrics): schema v2 command_head + timeout/oversized stats + subagent project_path"
```

archived-with: 2026-12-18-tool-call-optimization
---

## Task 5: 收尾（openspec 校验 + 活跃文档更新）

**Files:**
- Modify: `docs/SANDBOX.md`（L93）
- Modify: `openspec/changes/tool-call-optimization/tasks.md`（勾选完成项）

**Interfaces:**
- Consumes: Task 1-4 全部完成。
- Produces: 无新接口。

- [x] **Step 1: openspec 严格校验**

```bash
openspec validate tool-call-optimization --strict
```
预期：通过，无 error。若报 spec 格式问题，按提示修正 `openspec/changes/tool-call-optimization/specs/*/spec.md`（不改语义）。

- [x] **Step 2: 更新活跃文档中的旧工具名**

`docs/SANDBOX.md` L93：
```
Shell 工具（`run_shell_command` / `start_shell_session` / `run_test`）按 **EffectiveMode**
```
**不改**历史/调试报告：`docs/_debug_first_turn_context.md`、`docs/gap-analysis.md` 属历史快照，保留原文。

再全局核对一次活跃文档：
```bash
grep -rn "execute_command\|exec_command" docs/ --include="*.md" | grep -v "_debug\|gap-analysis\|superpowers/plans\|superpowers/specs" 
```
逐条判断：活跃引用改新名，历史记录不改。

- [x] **Step 3: 勾选 tasks.md 并全量回归**

勾选 `openspec/changes/tool-call-optimization/tasks.md` 全部完成项（1.1-5.2）。

```bash
cargo build && cargo test 2>&1 | tail -5
cd web && npm test -- --run 2>&1 | tail -5 && cd ..
```
预期：Rust 0 failed；web 全绿。

- [x] **Step 4: Commit**

```bash
git add docs/SANDBOX.md openspec/changes/tool-call-optimization/tasks.md
git commit -m "docs(tool-call-optimization): update SANDBOX.md tool names; complete tasks"
```

archived-with: 2026-12-18-tool-call-optimization
---

## Self-Review 记录

**1. Spec 覆盖核对：**
- server-interaction-tools（重命名 3 个 scenario）→ Task 1（Step 1-5 覆盖注册表/prompt/web；integration_test.rs 断言旧名不存在 = scenario 1；行为不变 = 纯改名 + 全量测试 = scenario 2；TUI/web 旧名展示 case 保留 + metrics 历史行不回迁 = scenario 3）。✅
- tool-call-diagnostics / apply_patch 回显 2 个 scenario → Task 2（含 file_not_found 不附片段的约束说明与负例测试）。✅
- denial 自包含提示 → Task 3（消息含参数名+类型+描述；error_code 不变由 Step 3 说明约束）。✅
- 命令头维度 + 幂等迁移 → Task 4 Step 1/4/5/6。✅
- summary 超时 + 超大输出 → Task 4 Step 2/8/9。✅
- subagent project_path → Task 4 Step 7（guarding_tool_port + headless + daemon）。✅
- tasks.md 5.1/5.2 → Task 5。✅

**2. Placeholder 扫描：** Task 4 Step 6 中 `run_test` 的命令字段名标注了「实施时先读 run_test.rs 确认」——这是有意的分支决策点（两种结果都给出了处置方式），不属于占位符。其余步骤均含具体代码。

**3. 类型一致性：** `sanitize_command_head`、`with_command_head`、`TimeoutStats{count, top: Vec<TimeoutEntry>}`、`OversizedStats{count, by_tool: Vec<(String,u64)>}`、`ToolCallGroup.command_heads` 在 Rust 测试代码、web TS 类型、tsx 渲染中命名一致；`record_denial` 新签名 6 参（末位 `project_path: Option<&str>`）在 Step 7 四处调用点一致。

## Task 6: 附加任务 — 禁止轮询 subagent 结果（prompt + 工具描述）

**Files:**
- Modify: `src/prompts/base.md`（Subagents and tasks 段）
- Modify: `src/tools/meta/task.rs`（`description()`）
- Modify: `src/tools/execution/background.rs`（`description()`）
- Modify: `openspec/changes/tool-call-optimization/specs/tool-call-diagnostics/spec.md`（追加验收场景）

**背景：** 真实会话中 parent agent 在派发 `task` 后反复用 `background`/`execute_command` + `sleep` 轮询结果文件，浪费大量 token 且阻塞通知。当前 prompt 只说明了"results are synthesized automatically"，缺少明确禁令。

**Step 1: 写失败测试（若现有测试可断言 description 文本）**
- 在 `src/tools/meta/task/tests.rs` 增加测试断言 `TaskTool::description()` 含 "do not poll" 或等价文案；现有测试若不存在则新建。
- 运行确认 RED。

**Step 2: 修改 prompt 与两处工具描述**
- `src/prompts/base.md` Subagents and tasks 段的 `task` 条目追加：派发后不要轮询——禁止 sleep 循环、禁止反复读 task result 文件、禁止重复状态检查；完成结果会自动以新 turn 送达。
- `src/tools/meta/task.rs` description 追加一句：`Results are delivered automatically as a new turn on completion — do not poll, sleep-wait, or read task result files.`
- `src/tools/execution/background.rs` description 追加一句：`Do NOT use this tool to poll subagent/task results — those are delivered automatically.`

**Step 3: 验证与提交**
- `cargo test --lib tools::meta::task` 全绿
- 追加 delta spec 验收场景后 `git add` 并提交（message: "feat(prompt): 禁止轮询 subagent 结果 — prompt + tool description 指引"）
