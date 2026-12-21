---

### Task 1: 面向主 agent 的失败诊断映射（纯函数 + 单测）

**Files:**
- Modify: `src/teams/failure_diagnostics.rs`
- Modify: `src/teams/mod.rs`
- Test: `src/teams/failure_diagnostics.rs` tests

**Interfaces:**
- Consumes: `crate::teams::subagent_health::FailureMode`、`crate::progress::{ErrorInfo, ErrorType}`、既有 `FailureRootCause` / `ToolCallStep`
- Produces:
  - `pub enum FailureCategory { MaxRoundsExceeded, Timeout, TokenBudgetExceeded, StuckLoop, ModelUnavailable, ToolError, ParseError, Cancelled, Unknown }`（`#[serde(rename_all = "snake_case")]`）
  - `pub struct AgentFailureDiagnostic { pub category: FailureCategory, pub reason: String, pub suggestion: String }`
  - `pub struct RecoveryOption { pub label: String, pub description: String }`
  - `pub fn failure_category_from_mode(mode: &FailureMode) -> FailureCategory`
  - `pub fn failure_category_from_error_info(info: Option<&ErrorInfo>, error_code: Option<&str>, message: &str) -> FailureCategory`
  - `pub fn diagnose_failure(category: FailureCategory, detail: Option<&ErrorInfo>) -> AgentFailureDiagnostic`
  - `pub fn recovery_options(category: FailureCategory) -> Vec<RecoveryOption>`

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn recovery_options_for_max_rounds_include_tiered_retries() {
    let opts = recovery_options(FailureCategory::MaxRoundsExceeded);
    let labels: Vec<String> = opts.iter().map(|o| o.label.clone()).collect();
    assert!(labels.iter().any(|l| l.contains("300")));
    assert!(labels.iter().any(|l| l.contains("500")));
    assert!(labels.iter().any(|l| l.contains("1000")));
    assert!(labels.iter().any(|l| l.contains("接管") || l.to_lowercase().contains("take")));
}

#[test]
fn error_code_maps_to_failure_category() {
    assert_eq!(
        failure_category_from_error_info(None, Some("subagent_timeout"), "timed out"),
        FailureCategory::Timeout
    );
    assert_eq!(
        failure_category_from_error_info(None, Some("subagent_model_unavailable"), ""),
        FailureCategory::ModelUnavailable
    );
    assert_eq!(
        failure_category_from_error_info(None, Some("subagent_error"), "max rounds exceeded"),
        FailureCategory::MaxRoundsExceeded
    );
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test --lib failure_diagnostics 2>&1 | tail -20`
Expected: 编译失败（新类型/函数未定义）。

- [ ] **Step 3: 实现映射与选项**

实现上述枚举/结构/函数：`failure_category_from_mode` 复用既有 `FailureMode` 映射；`failure_category_from_error_info` 先看 `error_code` 稳定码（`subagent_timeout`→Timeout、`budget_exceeded`→TokenBudgetExceeded、`subagent_model_unavailable`→ModelUnavailable、`subagent_tool_error`→ToolError、`subagent_parse_error`→ParseError、`subagent_cancelled`→Cancelled、`subagent_stuck`→StuckLoop），再回退 `FailureMode::classify(message)`（含 `max rounds`→MaxRoundsExceeded）；`diagnose_failure` 生成中文短 `reason`（引用 detail 的 limit/round 数值，若有）与按类别 `suggestion`；`recovery_options` 返回 Design D2 选项表一致的 `Vec<RecoveryOption>`。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test --lib failure_diagnostics`
Expected: PASS。

- [ ] **Step 5: 更新导出并提交**

`src/teams/mod.rs` 导出新类型/函数；提交 `feat(teams): add parent-facing failure diagnosis mapping`。

archived-with: 2026-12-21-subagent-failure-recovery
---

### Task 2: 进度与产物清单提取 + 伴生块渲染

**Files:**
- Modify: `src/teams/failure_diagnostics.rs`
- Modify: `src/teams/subagent_loop.rs`
- Modify: `src/teams/mod.rs`
- Test: `src/teams/failure_diagnostics.rs` tests、`src/teams/subagent_loop.rs` tests

**Interfaces:**
- Consumes: `crate::api::types::ChatMessage`、`redact_params`、`truncate_char_safe`；Task 1 的类型/函数
- Produces:
  - `pub struct ChildDiagnostic { pub child_id: String, pub category: FailureCategory, pub reason: String, pub suggestion: String, pub completed_steps: Vec<String>, pub artifacts: Vec<String> }`
  - `pub fn extract_completed_steps(messages: &[ChatMessage], max_items: usize) -> Vec<String>`
  - `pub fn extract_artifacts(messages: &[ChatMessage], max_items: usize) -> Vec<String>`
  - `pub fn build_child_diagnostic(child_id: &str, error_code: Option<&str>, summary: &str, info: Option<&ErrorInfo>, messages: &[ChatMessage]) -> ChildDiagnostic`
  - `pub fn format_child_result_batch_with_diagnostics(results: &[ChildResult], diagnostics: &[ChildDiagnostic]) -> String`
  - `format_child_result_batch(results: &[ChildResult]) -> String` 保留（等价于无诊断调用）

- [ ] **Step 1: 写失败测试**

`failure_diagnostics.rs`：`extract_artifacts` 从含 `file_write`/`file_edit`/`apply_patch` 工具调用的 messages 提取路径、去重、截断、脱敏；`extract_completed_steps` 有序且脱敏。`subagent_loop.rs`：`format_child_result_batch_with_diagnostics` 仅对 `Failed` child 输出 `<subagent-failure-diagnostics>` 块；无 `Failed` child 或 diagnostics 为空时不输出伴生块；`format_child_result_batch` 输出保持不含伴生块。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test --lib extract_artifacts format_child_result_batch_with_diagnostics 2>&1 | tail -20`
Expected: 编译失败（未定义）。

- [ ] **Step 3: 实现提取与渲染**

`extract_artifacts`：遍历 `messages` 的 `assistant.tool_calls`，识别 `file_write`/`file_edit`/`apply_patch`（从 arguments JSON 的 `path`/`file_path` 或 patch 内路径提取），去重、`truncate_char_safe`、上限。`extract_completed_steps`：按 `summarize_subagent_messages` 思路产出结构化步骤（脱敏、`max_items` 截断）。`build_child_diagnostic`：由 `error_code`/`summary`/`info` 归一 `FailureCategory`，调 `diagnose_failure` + 提取 steps/artifacts。`format_child_result_batch_with_diagnostics`：先 `format_child_result_batch`，若 diagnostics 有 `Failed` 对应项，追加 `<subagent-failure-diagnostics>\n{json}\n</subagent-failure-diagnostics>`。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test --lib failure_diagnostics` 与 `cargo test --lib subagent_loop`
Expected: PASS（含回归）。

- [ ] **Step 5: 更新导出并提交**

`src/teams/mod.rs` 导出新类型/函数；提交 `feat(teams): render companion failure diagnostics block for failed children`。

archived-with: 2026-12-21-subagent-failure-recovery
---

### Task 3: daemon / TUI 渲染点接入 + 诊断来源

**Files:**
- Modify: `src/daemon/models.rs`、`src/daemon/handlers/agents.rs`、`src/daemon/run_loop.rs`
- Modify: `src/tui/client.rs`、`src/tui/agent/mod.rs`、`src/tui/agent/adapters.rs`
- Test: `src/daemon/run_loop.rs` tests、`src/tui/agent/mod.rs` tests

**Interfaces:**
- Consumes: Task 2 的 `ChildDiagnostic`、`format_child_result_batch_with_diagnostics`、`build_child_diagnostic`；`DaemonState.subagent_progress`
- Produces:
  - `TaskGroupDeliveryResponse.diagnostics: Vec<ChildDiagnostic>`（daemon 与 tui client 两处，`#[serde(default)]`）
  - `structured_task_group_continuation(results, diagnostics)`（daemon）
  - TUI `process_continuation` 与 `RootSynthesisPort` 用带诊断的 batch 构造

- [ ] **Step 1: 写失败测试**

`daemon/run_loop.rs`：构造含 `Failed` + `Completed` child 的 delivery 与对应 progress store 数据，断言 continuation 消息含 `<subagent-failure-diagnostics>` 且只含 failed child 的 category/reason/suggestion/artifacts；progress store 缺失时含退化诊断（不报错）；多 failed child 合并为单个块。`tui/agent/mod.rs`：`process_continuation` 注入的 user 消息含伴生块（delivery.diagnostics 缺失时不含）。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test --lib structured_task_group_continuation process_continuation 2>&1 | tail -20`
Expected: 编译失败或断言失败。

- [ ] **Step 3: 实现接入**

- daemon：`prepare_task_group_continuation` 在 claim 到 delivery 后，遍历 `delivery.results` 中 `Failed` 的 child，读 `state.subagent_progress` 取 `SubagentProgress`（`error_details`、`messages`），调 `build_child_diagnostic` 组装 `Vec<ChildDiagnostic>`；传给 `structured_task_group_continuation`，后者改用 `format_child_result_batch_with_diagnostics`。抽共享 helper 供 `claim_task_group` / `await_task_group` 同样填充响应 `diagnostics`。
- TUI：`TaskGroupDeliveryResponse`（`src/tui/client.rs`）加 `#[serde(default)] pub diagnostics: Vec<ChildDiagnostic>`；`process_continuation` 改用 `format_child_result_batch_with_diagnostics(&delivery.results, &delivery.diagnostics)` + 既有引导句。`RootSynthesisPort`（`adapters.rs`）调用 `format_child_result_batch_with_diagnostics`（无诊断时退化旧行为）。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test --lib daemon::run_loop tui::agent`
Expected: PASS。

- [ ] **Step 5: 提交**

`git commit -m "feat: deliver failure diagnostics through child-results continuations"`。

archived-with: 2026-12-21-subagent-failure-recovery
---

### Task 4: 仅本次生效的参数覆盖

**Files:**
- Modify: `src/tools/meta/task.rs`
- Test: `src/tools/meta/task/tests.rs`

**Interfaces:**
- Consumes: `TaskTool::execute_with_context`、`settings.subagent_effective_max_rounds()`、`settings.agent.subagent.timeout_secs`
- Produces:
  - `task` input schema 新增 `max_rounds_override: integer` / `timeout_secs_override: integer`
  - 覆盖本次 spawn 的 `max_rounds` / `timeout_secs`（优先于 settings），不写 `settings.json`
  - 覆盖值进入 `run_subagent_loop_with_permissions`、transcript 与 `SubagentProgress.max_rounds`

- [ ] **Step 1: 写失败测试**

`task/tests.rs`：带 `max_rounds_override: 500` 的 task 调用使 `progress_store` 记录 `max_rounds == Some(500)`；未带 override 沿用 settings；调用后 `settings.json` 未被修改（或 `Settings` 值不变）。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test --lib tools::meta::task 2>&1 | tail -20`
Expected: 新测试失败/编译失败。

- [ ] **Step 3: 实现解析与覆盖**

在 `input_schema` 的 `properties` 加两个可选整数参数；在 `execute_with_context` 解析 `input["max_rounds_override"].as_u64()` / `input["timeout_secs_override"].as_u64()`，解析后覆盖本次 `max_rounds`/`timeout_secs`（优先于 settings）；非法值（0 视为 unlimited 仅 max_rounds？按实现定稿；越界返回 `ToolError`）需明确处理。覆盖值用于 `SubagentProgress.max_rounds`、`run_subagent_loop_with_permissions` 参数与 transcript。不写入 settings。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test --lib tools::meta::task`
Expected: PASS。

- [ ] **Step 5: 提交**

`git commit -m "feat(task): add one-shot max_rounds/timeout overrides"`。

archived-with: 2026-12-21-subagent-failure-recovery
---

### Task 5: 主 agent 失败恢复 prompt 指引 + headless 自动接管

**Files:**
- Modify: `src/prompts/base.md`
- Test: prompt 测试（找现有 prompt 测试位置，如 `src/prompts/` 或 `tests/`）

**Interfaces:**
- Consumes: Task 1 `recovery_options` 的语义、Task 2 伴生块字段、`ask_user_question` 工具、`loop_.rs::dispatch_ask` 的不可用返回
- Produces: `base.md` 中的失败恢复指引段落（解释失败原因 + 按类别动态选项 + 合并询问 + 重试带 override 与进度 + 接管/放弃带 partial work + headless 自动接管）

- [ ] **Step 1: 写失败测试**

断言 `base.md` 含关键短语（`<subagent-failure-diagnostics>`、`ask_user_question`、`max_rounds_override`、`headless`/自动接管 等）。定位现有 prompt 测试文件并追加测试。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test --lib prompts 2>&1 | tail -20`
Expected: 新断言失败。

- [ ] **Step 3: 添加指引**

在 `src/prompts/base.md` 的 `Subagents and tasks` 段落追加：收到 `status == Failed` 的 `<child-results>` 时，先读 `<subagent-failure-diagnostics>` 解释失败原因，再调用 `ask_user_question` 提供按 category 动态生成的选项（列出 max_rounds/timeout/token_budget/stuck-parse-tool-unknown/model_unavailable 各表），多失败合并一次询问；用户选重试时携带 `completed_steps`/`artifacts` 重新 `task` 并传 `max_rounds_override`/`timeout_secs_override`；用户选接管/放弃时带 partial work 继续；`ask_user_question` 不可用（headless）时不阻塞自动接管。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test --lib prompts`
Expected: PASS。

- [ ] **Step 5: 提交**

`git commit -m "docs(prompts): guide main agent through subagent failure recovery"`。

archived-with: 2026-12-21-subagent-failure-recovery
---

### Task 6: 收尾校验与回归

**Files:**
- Modify: `CHANGELOG.md`、`openspec/changes/subagent-failure-recovery/tasks.md`

- [ ] **Step 1: 全量校验**

Run:
```
openspec validate subagent-failure-recovery --strict
cargo build
cargo test --lib
cargo clippy --all-targets -- -D warnings
cargo fmt -- --check
```
Expected: 全部通过（`src/tools/execution/run_test.rs` baseline fmt 漂移除外，确认非本次引入）。

- [ ] **Step 2: 更新 CHANGELOG 与勾选 tasks**

更新 `CHANGELOG.md` 记录本次变更；在 `openspec/changes/subagent-failure-recovery/tasks.md` 勾选全部条目。

- [ ] **Step 3: 提交**

`git commit -m "docs: complete subagent-failure-recovery tasks and changelog"`。
change: subagent-failure-recovery
design-doc: docs/superpowers/specs/2026-12-21-subagent-failure-recovery-design.md
base-ref: 2b0bf47bf7efa08868528b1ed2e6b90a0ccd94df
archived-with: 2026-12-21-subagent-failure-recovery
---

# 子代理失败恢复 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让失败子代理向主 agent 交付可操作失败诊断（类别/原因/恢复建议/已完成步骤/产物清单），主 agent 在交互环境用 `ask_user_question` 征询用户决策、支持仅本次生效的参数重试、携带进度继续；无交互环境自动接管。

**Architecture:** 保留 `ChildResult` 五字段不变量，失败诊断以伴生 XML 块 `<subagent-failure-diagnostics>` 拼进 `<child-results>` continuation 消息（三处渲染点统一由 teams 层共享函数生成，仅对 `status == Failed` 的 child 输出）。诊断数据来自 daemon/TUI 的 `subagent_progress` store（按 child_id 查），缺失时优雅退化为 error_code + summary。`task` 工具新增仅本次生效的 `max_rounds_override` / `timeout_secs_override` 入参，不写 `settings.json`。`src/prompts/base.md` 增加失败恢复指引（询问用户、动态选项、合并询问、headless 自动接管）。

**Tech Stack:** Rust（tokio、serde、async-trait）、cargo test / clippy / fmt（CI 强制）。

## Global Constraints

- **不改 `ChildResult` 结构**：保持五字段与隐私边界；测试 `sanitize_child_result_has_only_five_fields` 必须继续通过。
- **伴生块仅针对 `status == Failed`**：Completed/Cancelled child 不输出 `<subagent-failure-diagnostics>`；无诊断数据时不输出该块（向后兼容）。
- **优雅退化**：progress store 无数据时退化为只用 `error_code` + `summary`，不报错。
- **仅本次 override**：`max_rounds_override` / `timeout_secs_override` 只覆盖本次 spawn，绝不写 `settings.json`。
- **隐私/截断**：不输出敏感参数值（复用 `redact_params`）；steps/artifacts 有数量与字符上限，char-boundary 安全（`truncate_char_safe`）。
- **同一分类源**：面向主 agent 的诊断与健康面板 `recommend()` 共用 `FailureMode`/`FailureRootCause` 分类。
- 遵循 `AGENTS.md` 模块依赖：`tools/` 不得依赖 `agent/`；teams 层可被 daemon/tui 共用。公开 API 补 `///` 文档注释；`cargo clippy --all-targets -- -D warnings` 零 warning；`cargo fmt -- --check` 通过（baseline 的 `src/tools/execution/run_test.rs` 已存在 fmt 漂移，不要顺手改动无关文件）。
- 提交信息英文 Conventional Commits；计划/文档/注释说明中文。
- 回归命令：`cargo test --lib`、`cargo clippy --all-targets -- -D warnings`、`cargo fmt -- --check`。

archived-with: 2026-12-21-subagent-failure-recovery
---

## 文件结构

| 文件 | 责任 | 动作 |
| --- | --- | --- |
| `src/teams/failure_diagnostics.rs` | `FailureCategory`、`AgentFailureDiagnostic`、`diagnose_failure`、`recovery_options`、`extract_*`、`ChildDiagnostic` | Modify |
| `src/teams/subagent_loop.rs` | `format_child_result_batch_with_diagnostics`；渲染点接入 | Modify |
| `src/teams/mod.rs` | 导出新类型与函数 | Modify |
| `src/daemon/run_loop.rs` | continuation 接收诊断 + 从 `subagent_progress` 取诊断 | Modify |
| `src/daemon/models.rs`、`src/daemon/handlers/agents.rs` | `TaskGroupDeliveryResponse.diagnostics` + 填充 | Modify |
| `src/tui/client.rs`、`src/tui/agent/mod.rs`、`src/tui/agent/adapters.rs` | delivery 诊断字段 + 渲染 | Modify |
| `src/tools/meta/task.rs` | override 参数解析与覆盖 | Modify |
| `src/prompts/base.md` | 失败恢复指引段落 | Modify |

archived-with: 2026-12-21-subagent-failure-recovery
---
