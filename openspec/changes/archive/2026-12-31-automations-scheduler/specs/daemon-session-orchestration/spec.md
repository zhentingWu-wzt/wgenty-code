## MODIFIED Requirements

### Requirement: 向后兼容

现有端点（server-side run/events/cancel 与旧 chat_stream/tools 路径）MUST 保持原语义可用；TUI 的 client-side 与 server-side 两种模式行为均不变。调度器创建的 session SHALL 与手动 session 走完全相同的 run/events/cancel 路径，仅额外携带 `origin: "automation"` 与 `automation_id` 元数据；现有客户端读取这些 session 时未识别该元数据 MUST 不影响展示与操作。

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

#### Scenario: 自动化 session 可被现有客户端打开

- **WHEN** TUI/Web 打开一个由自动化创建的 session
- **THEN** 历史与事件正常加载
- **AND** 界面显示其来源为自动化（名称 + 触发时间）
