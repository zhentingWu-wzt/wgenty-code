# server-interaction-tools Delta Spec

## MODIFIED Requirements

### Requirement: Shell 执行工具命名

系统提供的 shell 执行工具 SHALL 使用语义自解释的命名：阻塞一次性执行工具名为 `run_shell_command`，交互式会话工具名为 `start_shell_session`。旧名 `execute_command` 与 `exec_command` SHALL 从工具注册表中移除，不再出现在提供给模型的工具列表与 prompt 工具表中。前端工具描述映射可保留旧名 case 仅用于历史会话回放展示（不提供给模型）。历史会话与 tool metrics 账本中的旧名记录保留原样展示，不回迁。

#### Scenario: 模型可见的工具列表使用新名

- **WHEN** 系统向模型下发工具定义列表
- **THEN** 阻塞执行工具以 `run_shell_command` 出现，交互式会话工具以 `start_shell_session` 出现
- **AND** 列表中不存在 `execute_command` 或 `exec_command`

#### Scenario: 新名工具行为与旧名一致

- **WHEN** 模型调用 `run_shell_command`（含 command/timeout 参数）或 `start_shell_session`（含 command/workdir/yield_time_ms/max_output_chars 参数）
- **THEN** 执行语义、沙箱策略、超时与输出行为与重命名前完全一致

#### Scenario: 历史数据显示兼容

- **WHEN** 恢复包含旧工具名的历史会话或查询历史 metrics
- **THEN** 旧名以原文本展示，不报错、不丢失
