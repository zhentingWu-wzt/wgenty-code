# daemon-session-orchestration Specification

## Purpose
TBD - created by archiving change daemon-session-orchestration. Update Purpose after archive.

## Requirements

### Requirement: 会话事件流重放与续传

系统 SHALL 为每个会话维护定长环形事件缓冲；`GET /sessions/:id/events` 携带 `after=<seq>` 时 MUST 先按序重放缓冲中 seq 之后的事件，再接入实时流。缓冲容量 MUST 可配置且有合理默认值。

#### Scenario: 断线续传

- **WHEN** 客户端断线后在缓冲窗口内以最后收到的 seq 重连（`after=<seq>`）
- **THEN** 先按序重放错过的事件，随后无缝接入实时事件

#### Scenario: 新订阅者仅实时

- **WHEN** 客户端不携带 after 参数订阅
- **THEN** 只接收订阅之后的实时事件（保持现有 live-only 默认行为）

### Requirement: 客户端可感知的失步信号

系统 SHALL 在客户端请求的 seq 已超出缓冲窗口、或该客户端的 broadcast 订阅发生 Lagged 时，向其发送显式失步信号（`SessionEventKind::SyncLost` SSE 事件变体，携带 reason 与 latest_seq），客户端据此回退到 `GET /sessions/:id` 全量恢复。失步 MUST NOT 仅在服务端记录日志。

#### Scenario: 缓冲淘汰失步

- **WHEN** 客户端携带的 seq 已超出缓冲窗口
- **THEN** 客户端收到明确失步信号，执行全量恢复后以最新 seq 重新订阅

#### Scenario: 慢订阅者失步

- **WHEN** 订阅中的客户端消费速度落后导致 Lagged
- **THEN** 该客户端收到失步信号并可触发恢复流程，其他订阅者不受影响

### Requirement: 审批语义收敛

系统 SHALL 统一重复审批应答的返回为 409 冲突；server-side 路径的审批与规则 MUST 归属真实 session，`"default"` 会话硬编码回退 MUST 清零（旧端点路径维持兼容映射）。

#### Scenario: 重复应答返回 409

- **WHEN** 审批（含 ask_user、subagent permission）已决议后另一客户端再次应答同一请求
- **THEN** daemon 返回 409，不产生二次效应

#### Scenario: 多会话审批隔离

- **WHEN** 两个不同会话各自触发权限审批
- **THEN** 各自的审批状态与规则归属各自 session，互不可见、互不干扰

### Requirement: 会话存储版本化

系统 SHALL 为会话持久化增加单调递增版本字段；整体覆盖写 MUST 携带期望版本，版本不匹配 MUST 返回 409 及当前版本。无版本字段的历史会话按 version=0 兼容。

#### Scenario: 冲突写被拒绝

- **WHEN** 两个写入方基于同一旧版本并发写会话
- **THEN** 先写者成功，后写者收到 409 与当前版本号，可重读后重试

#### Scenario: run 期间写保护保持

- **WHEN** 会话存在活跃 run 时的覆盖写
- **THEN** 仍返回 409（既有行为保持），且 run 写盘时版本一并推进

### Requirement: daemon 可发现部署

系统 SHALL 以全局单 daemon 实例服务全部项目（沿用多项目注册表）；daemon 启动时 MUST 写入全局发现文件 `~/.wgenty-code/daemon.json`（端口、token、pid、心跳时间戳），心跳定期更新，退出时清理；UI 进程启动时 MUST 先读发现文件并校验存活（心跳未过期 + token 匹配），命中则复用该实例，校验失败 MUST NOT 误连失效实例。

#### Scenario: 多 UI 复用 daemon

- **WHEN** daemon 已常驻运行，TUI 与 GUI 先后启动
- **THEN** 两者通过发现文件连接同一实例并鉴权成功

#### Scenario: 发现文件失效

- **WHEN** 发现文件指向的 daemon 已退出或 token 不匹配
- **THEN** UI 判定失效，回退到现有拉起逻辑，不连接错误实例

### Requirement: 向后兼容

现有端点（server-side run/events/cancel 与旧 chat_stream/tools 路径）MUST 保持原语义可用；TUI 的 client-side 与 server-side 两种模式行为均不变。connector 创建的 session SHALL 带 `origin: "connector:<platform>"` 与 chat/thread 元数据，走与手动 session 完全相同的 run/events/cancel 路径；connector 发起 run 时 MUST 经 daemon 内部函数或受保护 API，MUST NOT 绕过鉴权层暴露新的无 token 入口。connector 默认关闭，关闭时路由与行为与改动前完全一致。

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

#### Scenario: connector session 可被现有客户端打开

- **WHEN** TUI/Web 打开一个由 connector 创建的 session
- **THEN** 历史与事件正常加载
- **AND** 界面显示其来源为 connector（平台名 + chat 标识）
- **AND** 来源标识来自 `metadata.origin = "connector:<platform>"` 与 `connector_chat` 字段，未识别该 metadata 的旧客户端 SHALL 仍能正常展示与操作

#### Scenario: 自动化 session 可被现有客户端打开

- **WHEN** TUI/Web 打开一个由自动化创建的 session
- **THEN** 历史与事件正常加载
- **AND** 界面显示其来源为自动化（名称 + 触发时间）

#### Scenario: 关闭 connector 行为不变

- **WHEN** 所有 connector `enabled == false`
- **THEN** daemon 不建立任何 IM 连接
- **AND** 路由、鉴权与事件流与改动前一致

### Requirement: 普通 daemon 运行自动摘要压缩

普通 server-side 会话运行 SHALL 在请求视图达到既有全量压缩阈值时，使用当前会话模型执行自动摘要压缩，再将缩小后的请求视图发送给模型。系统 MUST NOT 因缺少压缩器而仅告警后继续发送完整历史。

#### Scenario: 长会话在模型请求前自动压缩

- **WHEN** Web 普通 run 的历史达到自动压缩阈值且模型上下文仍可容纳摘要请求
- **THEN** daemon 在执行后续模型请求前生成摘要并缩小请求视图
- **AND** 会话的原始完整 history 仍被保留

#### Scenario: 压缩失败不丢失历史

- **WHEN** 自动摘要请求失败或返回空摘要
- **THEN** 原始会话 history 不被摘要覆盖
- **AND** 系统按既有降级策略继续或返回错误，不产生无限压缩循环

### Requirement: 压缩视图跨轮恢复

daemon SHALL 将会话的自动压缩状态与原始 history 一起持久化，并在后续 run 及 daemon 重启后恢复该状态。缺少或包含无效压缩状态的旧会话 SHALL 从未压缩视图安全开始，不得丢弃原始 history。

#### Scenario: 下一轮沿用已压缩前缀

- **WHEN** 一次普通 run 已完成自动摘要压缩并开始下一次 run
- **THEN** 下一轮请求视图沿用摘要与对应边界，而非重新展开已压缩的完整前缀
- **AND** 新产生的消息继续追加到请求视图

#### Scenario: 旧会话与损坏状态安全降级

- **WHEN** 会话没有压缩元数据，或元数据边界与原始 history 不一致
- **THEN** daemon 使用可验证的原始 history 构建请求视图
- **AND** 不删除或篡改原始会话消息

#### Scenario: 外部 history 替换使压缩状态失效

- **WHEN** 手动 compact 或会话覆盖写改变了原始 history，而非普通 run 的追加/保存
- **THEN** 与该 history 不再匹配的自动压缩状态被清除或忽略
- **AND** 后续 run 不错误跳过新 history 中的消息

### Requirement: 上下文上限错误有界恢复

daemon SHALL 将 provider 明确报告的上下文或 token 上限错误视为可恢复上下文超限，优先尝试摘要压缩，必要时使用既有微压缩降级。每次模型轮次的恢复 MUST 有界，不得把普通 400 错误、鉴权错误或参数错误当作上下文超限。

#### Scenario: Kimi token-limit 错误触发压缩重试

- **WHEN** 请求收到 `400` 且错误明确表明 `exceeded model token limit`
- **THEN** daemon 缩小请求视图后有界重试，而非重复发送相同超大请求
- **AND** 重试仍超限或无法缩小时返回明确失败

#### Scenario: 非上下文 400 不被误恢复

- **WHEN** 请求因鉴权、无效参数或其他非上下文原因返回 `400`
- **THEN** daemon 不执行上下文压缩恢复
- **AND** 保留原有错误处理语义

#### Scenario: 取消优先于恢复

- **WHEN** 用户在自动压缩或恢复重试期间取消 run
- **THEN** daemon 按既有取消语义结束运行
- **AND** 不启动新的模型请求

### Requirement: 手动 compact 有界且可取消

daemon SHALL 为每次手动 compact 的摘要阶段设置上限；超过上限或收到取消时 MUST 结束该 turn、发布终结事件、保留原始 history 并释放会话的 run claim。上限 MUST 低于 Web 客户端对该端点的 watchdog，使 daemon 的结构化结果先于客户端超时到达。

#### Scenario: 摘要卡死时到达上限自动释放

- **WHEN** 手动 compact 的摘要请求在 daemon 侧上限内未返回
- **THEN** daemon 发布 `phase_changed(thinking)` 与带 `reason: "timeout"` 的 `turn_error`
- **AND** `POST /compact` 返回 200、`compacted: false`、`reason: "timeout"`
- **AND** 原始 history 不变，会话 run claim 已释放，后续 `POST /run` 可直接 claim

#### Scenario: 用户 Stop 解锁卡住的 compact

- **WHEN** 手动 compact 正在等待摘要，用户对该会话调用 `POST /sessions/:id/cancel`
- **THEN** 该 turn 在有界时间内结束，`POST /compact` 返回 `compacted: false`、`reason: "cancelled"`
- **AND** 原始 history 不变，会话 run claim 已释放

#### Scenario: 客户端 watchdog 超时提示 daemon 仍在压缩

- **WHEN** Web 客户端对 `POST /compact` 的 watchdog 先于 daemon 到期
- **THEN** 客户端显示的提示 SHALL 说明 daemon 可能仍在压缩、可等待重试或按 Stop 释放会话
- **AND** 不得把该超时呈现为普通传输错误

#### Scenario: daemon 结构化中止原因不被当作无需压缩

- **WHEN** `POST /compact` 返回 `compacted: false` 且 `reason` 为 `cancelled` 或 `timeout`
- **THEN** Web 客户端将其呈现为"压缩已中止、history 保留"
- **AND** 不落入"无需压缩"的良性提示分支
