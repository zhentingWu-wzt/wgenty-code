## MODIFIED Requirements

### Requirement: 权限模式 session 覆盖

会话记录 SHALL 支持可选的权限模式覆盖。权限模式解析链 SHALL 为：session 覆盖 > 现有 project/worktree 级条目 > Normal。`Plan`（root Normal + effective Plan）SHALL NOT 持久化到会话覆盖（与会话重启后需用户重新确认的现有语义一致）。`propose` SHALL be a persistable override value (unlike `Plan`): a session saved with `propose` SHALL resume in `propose` after restart, so unattended runs keep their read-only-by-default guarantee.

#### Scenario: 会话间权限隔离

- **WHEN** 同一 project 下会话 A 覆盖为 yolo，会话 B 无覆盖且 project 级为 accept_edits
- **THEN** A 以 yolo 执行，B 以 accept_edits 执行

#### Scenario: Plan 不持久化

- **WHEN** 会话处于 Plan 模式时进程重启后恢复会话
- **THEN** 会话权限模式回到非 Plan 的持久值，不自动恢复 Plan

#### Scenario: Propose 持久化

- **WHEN** 会话覆盖为 `propose` 后进程重启并恢复会话
- **THEN** 会话以 `propose` 继续，非只读工具仍需逐次审批

### Requirement: 事件广播携带会话标识

模型变更与权限模式变更的全局事件广播 SHALL 携带 `session_id`（覆盖会话时）与生效的模型/模式值；客户端据此只更新对应会话的展示。模式值 SHALL include `propose` as a valid value.

#### Scenario: 客户端按会话过滤

- **WHEN** 会话 A 切换模型触发广播
- **THEN** 仅订阅/激活会话 A 的界面更新其模型显示，其他会话显示不变

#### Scenario: 切换到 propose 广播

- **WHEN** 会话 A 切换到 `propose`
- **THEN** 广播携带 `session_id == A` 与 `mode == "propose"`
- **AND** 会话 A 的界面显示 Propose，其他会话不变
