## Why

子代理（subagent）失败时，当前系统只把一条被截断的错误 `summary` + `error_code` 塞进 `<child-results>` 交给主 agent，主 agent 往往直接向用户宣告“子代理失败了”，不解释原因也不提供补救办法。真实会话里，子代理因 `max_rounds=100` 被终止、主 agent 没有机会尝试替代方案，整个任务就此中断——而实际上把轮次上限临时调高、或让主 agent 带着子代理已完成的工作接管，都能继续推进。

## What Changes

- 子代理失败时，主 agent 获得**可操作的失败诊断**：结构化失败原因（轮次上限/超时/token budget/stuck/模型不可用/…）与按失败类型**动态生成**的恢复建议。
- 主 agent 在收到失败的 `<child-results>` 后，通过 `ask_user_question` 向用户**说明失败原因并提供可执行选项**（例如把轮次上限临时提到 300/500/1000 后重试、拆分任务、提高超时、主 agent 接管、放弃），由**用户拍板**继续与否，而不是主 agent 擅自宣告失败。
- 用户选择重试或由主 agent 接管时，主 agent **携带子代理已有进度与产物清单**（不只是自由文本摘要）继续执行，避免从零重做。
- 重试参数（如临时 `max_rounds` / `timeout_secs`）**仅对本次重试生效**，不写回 `settings.json`。
- 无交互环境（headless / CI / `ask_user_question` 不可用）下不阻塞：**自动由主 agent 接管**并携带已有进度继续。
- 多个子代理同时失败时，主 agent 汇总失败原因后**一次询问**，不逐个轰炸用户。

## Capabilities

### New Capabilities
- `subagent-failure-recovery`: 子代理失败后的诊断与恢复流程——主 agent 获取可操作失败原因、按失败类型动态给出恢复选项、询问用户决策、仅本次生效的参数重试、携带进度/产物清单继续，以及无交互环境下的自动接管

### Modified Capabilities
- `subagent-result-delivery`: 失败子代理交付给主 agent 的 `<child-results>` 补充失败原因与可恢复信息（进度/产物清单），并明确主 agent 有义务询问用户而非直接宣告失败
- `subagent-failure-diagnostics`: 失败诊断需要在主 agent 侧可消费（提供面向主 agent 的恢复建议映射），而不只存在于健康面板统计

## Impact

- 代码：`src/teams/subagent_loop.rs`、`src/teams/failure_diagnostics.rs`、`src/tools/meta/task.rs`、`src/agent/coordinator.rs`、`src/daemon/run_loop.rs`、`src/prompts/base.md` 及相应测试
- 数据：可能扩展 `ChildResult` / `SubagentError` 的失败信息（向后兼容的可选字段）；不引入持久化 schema 变更
- 配置：`task` 工具新增仅本次生效的可选参数（如 `max_rounds` / `timeout_secs`），不改 `settings.json`
