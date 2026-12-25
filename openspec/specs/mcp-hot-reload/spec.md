# mcp-hot-reload Specification

## Purpose
修改 `settings.json` 中 MCP server 配置后，无需重启 daemon 即可让 agent 的可用 MCP 工具集增量更新：新增/变更/删除条目分别连接、重连、清理，单个 server 失败不阻塞整体。

## Requirements

### Requirement: 配置变更触发热重载

daemon 运行期间 `settings.json` 的 `integrations.mcp_servers` 发生变化时，系统 SHALL 在不重启 daemon 的前提下，将运行中的 MCP 连接与 agent 工具集收敛到新配置描述的状态。

#### Scenario: 新增 server 条目后工具可用

- **GIVEN** daemon 正在运行且已按旧配置注册 MCP 工具
- **WHEN** `settings.json` 新增一个 `auto_start: true` 的 MCP server 条目且文件变更被检测到
- **THEN** 该 server 被连接，其工具在后续 agent turn 中可用，其他 server 的连接与工具不受影响

#### Scenario: 删除 server 条目后工具移除

- **GIVEN** 某 MCP server 已连接且其工具已注册
- **WHEN** 该 server 条目从 `settings.json` 中删除且变更被检测到
- **THEN** 对应连接被关闭（子进程终止），其工具从 agent 工具集中移除

#### Scenario: 修改 server 启动配置后重连

- **GIVEN** 某 MCP server 已按旧配置连接
- **WHEN** 该条目的启动参数（command/args/env/cwd）被修改且变更被检测到
- **THEN** 旧连接被关闭，server 按新配置重新连接，工具按新会话的工具列表重新注册

#### Scenario: 无关字段变更不触发重连

- **GIVEN** 某 MCP server 已连接
- **WHEN** `settings.json` 中与 MCP 无关的字段（如模型配置）被修改
- **THEN** 已有 MCP 连接与工具保持不变，不发生重连

### Requirement: 手动触发重载

系统 SHALL 提供手动触发 MCP 热重载的 HTTP 端点 `POST /api/v1/mcp/reload`，行为与配置变更触发的重载一致，并返回结果摘要。

#### Scenario: 调用端点返回重载摘要

- **GIVEN** daemon 正在运行
- **WHEN** 客户端调用 `POST /api/v1/mcp/reload`
- **THEN** 响应包含重载是否发生（是否有配置变化）、各 server 处理动作（connected/reconnected/removed/unchanged/failed）及失败原因

#### Scenario: 配置未变化时幂等

- **GIVEN** 当前磁盘配置与运行状态一致
- **WHEN** 调用 `POST /api/v1/mcp/reload`
- **THEN** 重载不产生任何连接变更，响应表明无变化

### Requirement: 失败隔离

重载过程中单个 server 的连接或工具发现失败 SHALL 被记录并包含在结果中，不得导致其他 server 处理失败或 daemon 崩溃。

#### Scenario: 单个 server 失败不影响其他

- **GIVEN** 配置含两个 MCP server，其中一个 command 不可执行
- **WHEN** 触发热重载
- **THEN** 可执行的 server 正常连接注册，失败的那个记录错误状态与原因，重载整体完成

### Requirement: 与运行中任务并发安全

热重载与进行中的 agent turn SHALL 可并发：重载不得导致 daemon 崩溃或未完成 turn 的工具调用挂死；被移除工具的进行中调用以工具不存在类错误收尾。

#### Scenario: 重载期间进行中的调用

- **GIVEN** 一个 agent turn 正在使用某 MCP 工具
- **WHEN** 该工具所属 server 在重载中被移除
- **THEN** 进行中的调用正常结束或返回可读错误，daemon 不崩溃，后续 turn 不再看到该工具

### Requirement: codegraph 自动注入在重载路径生效

配置未显式声明 codegraph 时，重载 SHALL 沿用启动时的注入规则：为当前工作目录注入 codegraph server 条目并受其安装状态探测约束。

#### Scenario: 未配置 codegraph 时重载保留注入

- **GIVEN** `settings.json` 未声明 codegraph 条目且 codegraph 已安装
- **WHEN** 触发热重载
- **THEN** codegraph 连接与工具保持可用，不被视为"配置删除"而清理
