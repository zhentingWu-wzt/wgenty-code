## MODIFIED Requirements

### Requirement: 向后兼容

现有端点（server-side run/events/cancel 与旧 chat_stream/tools 路径）MUST 保持原语义可用；TUI 的 client-side 与 server-side 两种模式行为均不变。TUI **默认** SHALL 使用 server-side loop；回退开关为设置项 `agent.client_side_loop`（布尔，默认 `false`，`true` 表示默认走客户端 loop）。client-side loop MUST 仍可经 `/server-side` 切换使用，且切换后对话、工具执行、审批、`/undo`、plan mode、subagent 面板等能力 SHALL 与切换前一致。

#### Scenario: 双模式回归

- **WHEN** 本 change 完成后分别以两种模式运行 TUI
- **THEN** 对话、工具执行、审批等既有功能正常

#### Scenario: TUI 默认走 server-side

- **WHEN** 用户在不执行任何切换命令、且 `agent.client_side_loop` 未设置或为 `false` 的情况下启动 TUI 并发送第一条消息
- **THEN** 该 turn SHALL 由 daemon 的 `POST /sessions/:id/run` 驱动
- **AND** 状态栏/`/server-side` 显示当前为 server-side

#### Scenario: 回退到客户端 loop 默认值

- **WHEN** 设置项 `agent.client_side_loop = true`
- **THEN** TUI 启动后 `server_side_loop` 默认为关闭
- **AND** 第一条消息由 TUI 客户端 loop 驱动

#### Scenario: 切回客户端 loop

- **WHEN** 用户执行 `/server-side` 切到 OFF 后发送消息
- **THEN** 该 turn SHALL 由 TUI 客户端 loop 驱动
- **AND** 后续 hook 触发行为与客户端 loop 既有行为一致

#### Scenario: TUI 独有能力在 server-side 下可用

- **WHEN** TUI 处于默认 server-side 模式
- **THEN** `/undo` 能列出并回滚本 turn 的文件改动
- **AND** plan mode 能阻止写工具并展示计划
- **AND** 子代理运行时其进度在 subagent 面板可见
