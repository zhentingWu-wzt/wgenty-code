## Context

见 `proposal.md` — Why。当前实现要点：

- 子代理失败路径：`run_subagent_loop_with_permissions` 返回 `SubagentError { message, error_type, partial_result }` → `TaskTool` 的 spawn 闭包转成 `ChildTerminal::Failed { code, message, partial_result }` → coordinator 记录 → `ChildResult { child_id, status: Failed, summary, error_code, partial_result }` → daemon/TUI 的 `<child-results>` continuation 注入主 agent 的下一个 user 消息（`structured_task_group_continuation` / `process_continuation`）。
- `FailureMode` / `FailureRootCause` / `FailureSignals` 已能把失败分类（`src/teams/subagent_health.rs`、`src/teams/failure_diagnostics.rs`），`recommend()` 已有按失败类别生成建议的文案，但只在健康面板聚合统计里用，**从未传到主 agent**。
- 主 agent 已有 `ask_user_question`（daemon 经 `InteractionBridge`，TUI 经 `InteractionService`，headless 为 `None` 时错误降级）。
- 已有失败子代理上下文压缩 `summarize_subagent_messages` / `summarize_tool_args`（`src/daemon/run_loop.rs`）与 UI 手动 retry 端点 `POST /api/v1/sessions/:id/subagents/:node_id/retry`。
- `task` 工具入参由模型提供并可携带 `token_budget` / `use_small_model` 等，但尚无临时覆盖 `max_rounds` / `timeout_secs` 的参数。
- `SubagentObserver` 持有失败轮次的 `action_log` 与 `messages`，`progress_store` 保存每条 progress 的 `messages`/`events`。
- `ChildResult`/`ChildTerminal::Failed` 目前只有 `code`/`message`/`partial_result`。

## Goals / Non-Goals

**Goals:**
- 失败子代理的 `<child-results>` 带上可操作失败诊断（类别 + 原因 + 恢复建议），主 agent 有能力解释与提议。
- 交互环境里主 agent 必须用 `ask_user_question` 征询用户，选项按失败类型动态生成。
- 重试参数仅本次生效（不写 `settings.json`）。
- 重试/接管都携带进度与产物清单（步骤 + 改动/产出的文件）。
- headless 自动由主 agent 接管，不阻塞。

**Non-Goals:**
- 不改 `background`/沙箱/权限语义。
- 不持久化临时重试参数。
- 不改 UI 现有 subagent retry 端点语义（可复用其摘要逻辑）。
- 不做自动无限重试；交互环境用户决策为准。

## Decisions

### D1: 失败诊断随 `ChildResult` 交付给主 agent
在现有 `ChildResult` 中扩展失败信息（向后兼容可选字段，serde default），或新增 `failure` 对象承载：
- `category`: 复用 `FailureMode`/错误码分类（轮次上限 / 超时 / token 预算 / stuck / model unavailable / tool error / parse error / cancelled / unknown）
- `reason`: 简短人读原因
- `suggestion`: 动态恢复建议（由失败类别映射）
- `progress`: 已完成步骤清单 + 产物清单（见 D3）

备选：只在 prompt 里鼓励主 agent 自己分析。被否——主 agent 看不到子代理的 action log/消息，无法可靠给选项。

### D2: 主 agent 用 `ask_user_question` 决策，选项动态生成
在 `src/prompts/base.md` 的 Task delegation / 结果处理段落增加指引：收到 status=Failed 的 `<child-results>` 时，必须解释原因并调用 `ask_user_question` 提供恢复选项，而不是自行宣告失败。选项按 category 生成：
- max_rounds → 提高上限档位（如 300/500/1000）重试 / 主 agent 接管 / 放弃
- timeout → 提高 timeout 后重试 / 主 agent 接管 / 放弃
- token_budget → 提高预算后重试 / 主 agent 接管 / 放弃
- stuck / parse / tool / unknown → 主 agent 接管 / 拆分重试 / 放弃
- model_unavailable → 换 fallback model 重试 / 主 agent 接管 / 放弃

备选：由 daemon 直接弹窗（绕过主 agent）。被否——与“主 agent 决策 + 携带上下文”耦合且难以跨 TUI/web/headless 统一。

### D3: 进度与产物清单的来源
从失败子代理的 observer/`progress_store` 已有数据提取：
- 已完成步骤清单：`messages`/`events` 中已成功完成的工具调用序列（复用 `summarize_subagent_messages` 的思路，但产出结构化列表）
- 产物清单：从工具调用参数提取写/改过的文件路径（`file_write`/`file_edit`/`apply_patch`/`run_shell_command` 等）
以结构化字段随诊断交付（并有长度上限），主 agent 可直接交给重试子代理或自己接管时参考。

备选：仅给自由文本 `progress_summary`。补充其不足处（缺产物清单、非结构化），不替代。

### D4: 仅本次生效的参数覆盖
`task` 工具入参新增可选参数 `max_rounds_override: Option<usize>` / `timeout_secs_override: Option<u64>`（或名为 `retry_overrides`），在 `TaskTool::execute_with_context` 读取并覆盖本次 spawn 的 `max_rounds`/`timeout_secs`，**不写 `settings.json`**。`SubagentLoop` 与 transcript 的 `max_rounds` 记录使用覆盖后的值。

备选：写回 settings（被用户明确否决：只本次生效）。

### D5: headless 自动接管
当 `InteractionPort` 不可用（headless/CI）时，主 agent 不调用 `ask_user_question`，直接读取诊断/进度清单并接管继续。实现上：prompt 指引 + 至少一处逻辑兜底（若 `ask_user_question` 返回“不可用”，则主 agent 以接管方式继续而不是卡死/直接宣告失败）。

### D6: 多失败合并询问
`<child-results>` 可能一次携带多个失败子代理。prompt 指引：一次性汇总全部失败原因后发起**一次** `ask_user_question`（把每个失败子代理作为问题上下文、给出合并的选项集合），不逐个提问。

## Risks / Trade-offs

- **主 agent 不遵循 prompt 指引** → 除了 prompt，可让失败诊断足够醒目（结构化字段），并考虑在 daemon 侧对“未询问即宣告失败”给出提示；接受一定概率依赖模型行为。
- **产物清单提取准确性** → 从工具参数启发式提取路径可能漏/多；设为“尽量提取 + 有上限”，不追求完备，并标注来源。
- **`ask_user_question` 阻塞** → 交互环境本就是用户决策点；headless 走 D5 不阻塞。
- **参数覆盖面扩大** → override 只作用于本次 `run_subagent_loop_with_permissions` 调用，不改全局 settings，避免副作用。
- **向后兼容** → `ChildResult`/`ChildTerminal` 新增字段全部 serde default 可选，旧记录/旧客户端不受影响。
- **合并询问与多轮** → 多个失败可能分批到达；指引要求尽量汇总，但若分批到达则允许分次，不强制等待。

## Migration Plan

纯增量、向后兼容；无需数据迁移。旧 transcript/旧队列记录缺少新字段时按无诊断处理。

## Open Questions

- 产物清单的确切提取规则（哪些工具算“产物”、如何表示）可在实现阶段定稿，不影响 spec。
- `task` 工具 override 参数命名（`max_rounds_override` vs `retry_overrides` 对象）实现阶段定稿。
