---
comet_change: subagent-failure-recovery
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-21-subagent-failure-recovery
status: final
---

# 子代理失败恢复 — 技术设计

日期：2026-12-21
Change：`openspec/changes/subagent-failure-recovery/`（proposal/design/tasks/delta specs 为 canonical 需求源）

## 背景

子代理失败时，系统目前只把一条被截断的错误 `summary` + `error_code` 塞进 `<child-results>` 交给主 agent。主 agent 通常直接宣告“子代理失败了”，既不解释原因也不给出补救。真实会话中，子代理因 `max_rounds=100` 被终止后任务就此中断——但实际上临时抬高轮次上限、或主 agent 带着子代理已完成的工作接管，都能继续推进。

已有能力：
- `FailureMode` / `FailureRootCause` / `FailureSignals`（`subagent_health.rs`、`failure_diagnostics.rs`）在线下分类失败，`recommend()` 已能按类别生成建议，但只在健康面板聚合统计里用，**从未传到主 agent**。
- daemon 的 `subagent_progress` store 持有每条 progress 的 `messages` 与 `error_details`（`root_cause` / `failed_tool_sequence` / `failed_round_context`）；`summarize_subagent_messages` / `summarize_tool_args` 已做失败上下文压缩。
- 主 agent 已有 `ask_user_question`：daemon 经 `InteractionBridge`，TUI 经 `InteractionService`，headless 为 `None` 时降级返回 `{"success": false, "error": "ask_user_question is not available on this path"}`（`loop_.rs::dispatch_ask`）。

约束：
- `ChildResult` 有 5 字段不变量（`child_id`/`status`/`summary`/`error_code`/`partial_result`），被测试 `sanitize_child_result_has_only_five_fields` 钉死，文档注释要求不得暴露 descendant/raw transcript/messages/events/parent_id。**不往 `ChildResult` 加字段**。

## 方案

采用 **方案 A**：保留 `ChildResult` 五字段结构不变，失败诊断作为 `<child-results>` 的**伴生 XML 块** `<subagent-failure-diagnostics>` 拼进 continuation 消息，仅对 `status == Failed` 的 child 附加。

### 1. 面向主 agent 的失败诊断映射

在 `src/teams/failure_diagnostics.rs`（或 `subagent_health.rs`）新增纯函数，与 `FailureMode` 共用同一分类源：

- `pub struct AgentFailureDiagnostic { category: FailureCategory, reason: String, suggestion: String }`（序列化 camel/snake 与现有一致）
- `FailureCategory` 枚举覆盖：`MaxRoundsExceeded` / `Timeout` / `TokenBudgetExceeded` / `StuckLoop` / `ModelUnavailable` / `ToolError` / `ParseError` / `Cancelled` / `Unknown`（由 `FailureMode` / `FailureRootCause` / `error_details.error_type` 归一化得到）
- `diagnose_failure(failure_mode: FailureMode, detail: Option<&ErrorInfo>) -> AgentFailureDiagnostic`：生成 `reason`（简短人读，引用当前上限/预算数值）与 `suggestion`（按类别动态生成，与 `recommend()` 的语义对齐）
- `recovery_options(category: FailureCategory) -> Vec<RecoveryOption>`：纯函数，供 prompt 文案与测试复用（见 D2 的选项表）

### 2. 伴生 XML 块 `<subagent-failure-diagnostics>`

仅对 `status == Failed` 的 child 生成，**不改 `ChildResult`**。块内为 JSON（与 `<child-results>` 同样的序列化风格），形如：

```xml
<subagent-failure-diagnostics>
[{"child_id":"...","category":"max_rounds_exceeded","reason":"...","suggestion":"...","completed_steps":["..."],"artifacts":["src/a.rs"]}]
</subagent-failure-diagnostics>
```

- 多个 failed child 合并到同一个块（数组）中，一次交付。
- 三处渲染点统一改造为调用一个共享构造函数 `format_child_result_batch_with_diagnostics(results, diagnostics: &[ChildDiagnostic])`：
  - daemon `structured_task_group_continuation`（`src/daemon/run_loop.rs`）
  - TUI `process_continuation`（`src/tui/agent/mod.rs`）
  - `format_child_result_batch`（`src/teams/subagent_loop.rs`，被 `SubagentSynthesis` 与 TUI `RootSynthesisPort` 调用）
- 无诊断数据时**不输出**该块（保持旧消息形状与向后兼容）。

### 3. 诊断数据来源与优雅退化

- daemon：`prepare_task_group_continuation` 在 claim 到 delivery 后，以 `delivery.results` 中 `Failed` 的 child_id 查 `state.subagent_progress`（按 session_id → node_id）提取 `error_details`（`root_cause` / `failed_tool_sequence`）与 `messages`，组装诊断。progress store 无数据（daemon 重启、early failure）时退化为只用 `ChildResult.error_code` + `summary`，不报错。
- TUI：`TaskGroupDeliveryResponse` 增加可选 `diagnostics`（`#[serde(default)]`）字段；daemon 在 `claim_task_group` / `await_task_group` 响应中附带与 `<child-results>` 对应的诊断，使 TUI 与 daemon 渲染一致，避免 TUI 侧重复查询 progress store。若字段缺失（旧 daemon），TUI 退化为仅 `<child-results>`。
- `format_child_result_batch`（teams 层）接受 `&[ChildDiagnostic]` 参数；调用方（`SubagentSynthesis` 用 coordinator 结果，TUI `RootSynthesisPort` 用服务端返回的 diagnostics）各自提供。

### 4. 进度与产物清单提取（D3）

新增纯函数（放在 `src/teams/failure_diagnostics.rs` 或独立 `recovery.rs`）：

- `extract_completed_steps(messages: &[ChatMessage], max_items: usize) -> Vec<String>`：按 `summarize_subagent_messages` 的思路产出**结构化列表**（成功完成的工具调用序列，脱敏、截断）。
- `extract_artifacts(messages: &[ChatMessage], max_items: usize) -> Vec<String>`：从工具调用参数提取写/改过的文件路径——识别 `file_write` / `file_edit` / `apply_patch`（以及 `run_shell_command` 中明显的输出路径，可选），去重、截断、脱敏（复用 `redact_params`）。
- 上限与截断：steps 默认 20 条、artifacts 默认 30 条、单条字符上限（如 200），全部 char-boundary 安全（`truncate_char_safe`）。
- 隐私：不输出敏感参数值；路径可截断。

### 5. 仅本次生效的重试参数（D4）

- `TaskTool::input_schema` 新增可选 `max_rounds_override: integer` / `timeout_secs_override: integer`。
- `TaskTool::execute_with_context` 解析这两个字段，覆盖本次 spawn 的 `max_rounds` / `timeout_secs`（优先于 `settings.subagent_effective_max_rounds()` 与 `settings.agent.subagent.timeout_secs`），**不写 `settings.json`**。
- 覆盖后的值传入 `run_subagent_loop_with_permissions` 及 transcript / `SubagentProgress.max_rounds` 记录（progress 记录实际生效值）。
- 可选校验：非法值（0 或超出合理上限）回落到 settings 值或返回 `ToolError`（实现阶段定稿，倾向返回明确 `ToolError`）。

### 6. Prompt 指引（D2 / D5 / D6）

- 在 `src/prompts/base.md` 的 `Subagents and tasks` 段落新增失败恢复指引：
  - 收到 `status == Failed` 的 `<child-results>` 时，必须先解释失败原因（引用 `<subagent-failure-diagnostics>` 的 category/reason），再调用 `ask_user_question` 提供按类别动态生成的选项，**不得自行宣告失败**。
  - 选项按 `recovery_options(category)` 映射：`max_rounds` → 提高上限到 300/500/1000 重试 / 主 agent 接管 / 放弃；`timeout` → 提高 timeout 后重试 / 接管 / 放弃；`token_budget` → 提高预算后重试 / 接管 / 放弃；`stuck`/`parse`/`tool`/`unknown` → 接管 / 拆分重试 / 放弃；`model_unavailable` → 换 fallback 模型重试 / 接管 / 放弃。
  - 多个 failed child 合并为**一次** `ask_user_question`（汇总全部失败原因，给出合并的选项集合），不逐个提问。
  - 用户选择重试时，携带诊断中的 `completed_steps` / `artifacts` 重新 `task` 派发，并传 `max_rounds_override` / `timeout_secs_override`；用户选择接管或放弃时，主 agent 带着部分成果继续，不阻塞后续 turn。
  - **headless 自动接管（D5）**：当 `ask_user_question` 不可用（返回 `success: false` / `not available`）时，主 agent 不阻塞，直接携带进度/产物清单接管并继续。

### 7. 测试策略

- 纯函数单测：`diagnose_failure` 各失败类别 → category/reason/suggestion 正确；`recovery_options` 各分类选项齐全；`extract_completed_steps` / `extract_artifacts`（含 file_write/file_edit/apply_patch、脱敏、去重、上限截断）；override 解析。
- daemon 单测：failed child 的 continuation 消息含 `<subagent-failure-diagnostics>`，不含 Completed child；多失败合并为一个块；progress store 缺失时退化为仅 error_code+summary；headless 不阻塞。
- teams 单测：`format_child_result_batch_with_diagnostics` 无诊断时不输出伴生块；有诊断时正确拼装；`sanitize_child_result_has_only_five_fields` 保持通过。
- prompt 测试：`base.md` 指引存在/关键短语。
- 回归：现有 daemon/teams/background/subagent_loop 测试全绿。

## 关键取舍与风险

- **不改 `ChildResult`**：保护既有隐私边界与 5 字段不变量；代价是 `<child-results>` 的 3 处渲染点都要能拿到诊断数据（按 child_id 查 progress store / 经 delivery 附带）。
- **progress store 数据缺失**：优雅退化为 `error_code` + `summary`，不报错。
- **清单提取是启发式的**：可能漏/多，设上限与截断，不追求完备。
- **依赖主 agent 遵循 prompt**：除 prompt 外把诊断做得结构化、醒目；接受一定概率依赖模型行为。
- **交互环境阻塞用户**：本就是决策点；headless 走 D5 不阻塞。
- **override 只作用于本次**：不全局改 settings，避免副作用。
- **跨层改动**：涉及 teams/daemon/tui/tools/prompts 多层，需注意 AGENTS.md 的模块依赖规则（tools 层不依赖 agent；teams 层可被 daemon/tui 共用）。

## Spec Patch

已回写 `specs/subagent-failure-diagnostics/spec.md`：在「失败类别到恢复建议的映射」requirement 下补充验收场景 **「失败诊断作为伴生信息交付且保持 ChildResult 不变量」**（伴生 XML 块、仅 Failed child、保持五字段隐私边界、progress store 缺失时优雅退化）。

## 边界条件

- 失败诊断数据缺失（progress store 为空）→ 只给 error_code+summary，不报错。
- 大清单截断（steps/artifacts 数量与字符上限）。
- 隐私：不输出敏感参数值；路径可截断。
- 多个 failed child 合并在一次询问里，不逐个轰炸。
