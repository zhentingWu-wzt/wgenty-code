## ADDED Requirements

### Requirement: run 外发布的会话事件

会话事件流 SHALL 支持发布不属于任何 agent run 的会话级事件（当前为 `shell_output`）。此类事件 MUST 携带单调递增的 `seq`，MUST 与 run 内事件共用同一序号空间与同一重放缓冲，MUST 经 `GET /sessions/:id/events` 以相同方式订阅与重放。此类事件 MUST 携带 `run_id` 字段（固定为空字符串）以保持事件信封结构一致。

#### Scenario: 无活跃 run 时订阅者收到事件

- **WHEN** 会话当前没有活跃 agent run，服务端发布一条 `shell_output` 事件
- **THEN** 已订阅 `GET /sessions/:id/events` 的客户端收到该事件

#### Scenario: 与 run 内事件共用序号空间

- **WHEN** 会话先发布一条 `shell_output`（seq=N），随后一个 run 启动并发布 `content_delta`
- **THEN** `content_delta` 的 seq 大于 N，客户端按 seq 单调排序不会错位

#### Scenario: 断线后重放包含 run 外事件

- **WHEN** 客户端在收到 `shell_output`（seq=N）后断线，并以 `after=N` 重连
- **THEN** 重放包含 N 之后的所有事件，包括其间可能产生的其他 `shell_output`

### Requirement: shell 输出事件载荷

`shell_output` 事件的数据载荷 SHALL 包含：`generation`（标识单条 `!` 命令的单调计数，每条命令入队时分配，用于将输出归属到对应命令；同一会话内不归零）、`command`（**每个事件都携带**，用于客户端——包括晚于命令启动才订阅的客户端——建立输出块）、`chunk`（本次增量输出文本）、`exit_code`（命令结束时为整数，未结束时为 null）、`cancelled`（该命令被用户中断时为 true，缺省 false）、`cwd_reset`（命令结束且目录被重置时为重置目标路径，否则为 null）。

客户端 MUST 按 `generation` 将事件归入对应的输出块：首次见到某 generation 时以 `command` 建立新块，其后同 generation 的事件追加到该块。同一会话内多条命令的输出块 MUST 相互独立，一条命令的输出不得追加到另一条命令的块中。

#### Scenario: 首个事件建立输出块

- **WHEN** 客户端收到一条 `shell_output`，其 `generation` 尚未见过且携带 `command`
- **THEN** 客户端以该 `command` 建立新的输出块并追加 `chunk`

#### Scenario: 流式增量

- **WHEN** 一条 `!` 命令产生多段输出
- **THEN** 每段输出以一条同 `generation` 的事件送达，`exit_code` 为 null，客户端追加到同一块

#### Scenario: 完成事件携带退出码

- **WHEN** 一条 `!` 命令结束
- **THEN** 最后一条该 `generation` 的事件 `exit_code` 为整数

#### Scenario: 并行命令互不串块

- **WHEN** 命令 A 与命令 B 并行执行，输出事件交替到达
- **THEN** 客户端按 `generation` 分别归块，任一块中不出现另一条命令的输出
