## MODIFIED Requirements

### Requirement: daemon 可发现部署

系统 SHALL 以全局单 daemon 实例服务全部项目（沿用多项目注册表）；daemon 启动时 MUST 写入全局发现文件 `~/.wgenty-code/daemon.json`（端口、token、pid、心跳时间戳），心跳定期更新，退出时清理；UI 进程启动时 MUST 先读发现文件并校验存活（心跳未过期 + token 匹配），命中则复用该实例，校验失败 MUST NOT 误连失效实例。机器从睡眠唤醒后 daemon SHALL 立即刷新心跳（见 `daemon-service-lifecycle`）。

#### Scenario: 多 UI 复用 daemon

- **WHEN** daemon 已常驻运行，TUI 与 GUI 先后启动
- **THEN** 两者通过发现文件连接同一实例并鉴权成功

#### Scenario: 发现文件失效

- **WHEN** 发现文件指向的 daemon 已退出或 token 不匹配
- **THEN** UI 判定失效，回退到现有拉起逻辑，不连接错误实例

#### Scenario: 唤醒后立即复用

- **WHEN** 机器唤醒后用户立即启动 TUI
- **THEN** TUI 读到的发现文件心跳未过期，直接复用常驻 daemon

### Requirement: 向后兼容

现有端点（server-side run/events/cancel 与旧 chat_stream/tools 路径）MUST 保持原语义可用；TUI 的 client-side 与 server-side 两种模式行为均不变。`--service` 模式 MUST 仅改变退出策略与电源断言，MUST NOT 改变路由、鉴权、发现文件格式或会话语义。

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

#### Scenario: 服务模式路由与鉴权不变

- **WHEN** daemon 以 `--service` 启动
- **THEN** 未带 token 的 `/api/v1/*` 请求仍返回 401
- **AND** `GET /health` 仍公开可用
