# subagent-result-delivery Delta Spec

## ADDED Requirements

### Requirement: background 命令结果归属发起 agent

subagent 通过 `background` 工具启动的后台命令，其结果 SHALL 归属发起它的 subagent，而不是其父 session 的主 agent；其结果送达遵循与「按 agent 路由」一致的语义，不得作为父 agent 的 subagent 结果或 background continuation 注入。

#### Scenario: subagent 的后台命令不污染父 agent

- **WHEN** subagent 调用 background 启动命令并在终止前完成
- **THEN** 该结果不会作为父 agent 的 background continuation 被注入
- **AND** 不会作为子代理「结果投递」误送给父 agent
