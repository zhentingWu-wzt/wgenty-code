# background-result-agent-routing Specification

## Purpose

按 agent 归属路由 background 命令结果：subagent 启动的后台命令结果回到该 subagent，而非注入父 session 主 agent；subagent 终止时清理其后台任务。

## ADDED Requirements

### Requirement: background 结果携带发起 agent 身份

`background` 工具产生的 `BackgroundResult` SHALL 记录发起该命令的 agent 身份：subagent 上下文设置 `agent_id`，root（顶层）上下文为 `None`。旧记录或缺失字段的结果 SHALL 被视为 root 结果（向后兼容）。

#### Scenario: subagent 发起 background 命令

- **WHEN** subagent 调用 `background` 工具启动一个后台命令
- **THEN** 该 `BackgroundResult` 的 `agent_id` 为其 `AgentExecutionContext.agent_id`

#### Scenario: root agent 发起 background 命令

- **WHEN** root agent 调用 `background` 工具
- **THEN** 该 `BackgroundResult` 的 `agent_id` 为 `None`，行为与变更前一致

### Requirement: background 结果按 agent 路由

daemon SHALL 按 `(session_id, agent_id)` 路由 background 结果：带 `agent_id` 的结果不得注入父 session 的主 agent continuation；root 结果（`agent_id` 为 `None`）SHALL 沿用现有 session 注入路径。

#### Scenario: subagent 的 background 结果不注入主 agent

- **WHEN** subagent 的 background 命令完成
- **THEN** 结果不进入主 agent 的 background continuation，主 agent 的 turn 不会收到该结果

#### Scenario: subagent 能收到自己的 background 结果

- **WHEN** subagent 的 background 命令完成且该 subagent 仍在运行
- **THEN** 该结果被路由给发起它的 subagent（按 agent_id 精确匹配），不会送给同一 session 的其他 agent

#### Scenario: root 行为不变

- **WHEN** root agent 的 background 命令完成
- **THEN** 结果仍按现有路径注入 root session 的主 loop

### Requirement: subagent 终止时清理其 background 任务

当 subagent 终止或被取消时，系统 SHALL 终止它尚未完成的 background 任务，并丢弃其未消费结果，不得在后续 turn 中把结果注入父 session。

#### Scenario: subagent 取消后无泄漏

- **WHEN** subagent 被取消/失败退出，且其名下仍有运行中的 background 任务
- **THEN** 这些任务被终止，其结果不注入父 session 或后续 turn
