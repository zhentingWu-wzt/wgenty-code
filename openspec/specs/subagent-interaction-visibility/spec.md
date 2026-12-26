# subagent-interaction-visibility Specification

## Purpose
Subagent 面板的交互与可观察性：主 Composer 在 subagent tab 下复用、assistant 正文与 reasoning 的流式展示、限流退避期间的状态徽标，让 subagent 从黑盒变成可交互、可观察的工作视图。

## Requirements

### Requirement: subagent tab 下复用主 Composer

当用户切换到 subagent 详情 tab 时，页面底部的主 Composer SHALL 保持可用，发送的消息路由到该 subagent 的 inbox（下一轮边界生效）；Stop 按钮取消该 subagent；模型与权限模式 chips 跟随主会话状态展示。面板内的简易消息输入区 SHALL 移除，避免两处输入。

发送 SHALL NOT 以临时提示（toast）作为唯一反馈。消息发送成功后 SHALL 立即进入该 subagent 的待投递队列，并在 Composer 上方可见（显示排队数量与每条消息的文本）；该队列 SHALL 按 subagent 隔离，切换 tab 后再回来 SHALL 保留。

待投递队列中的消息 SHALL 可删除；编辑 SHALL 通过「删除后以编辑文本重新发送」实现，SHALL NOT 要求原地修改已排队的消息。队列 SHALL NOT 提供「立即发送」操作（subagent 只在轮边界消费，该操作无语义）。

当 subagent 消费了某条排队消息（轮边界注入 history），系统 SHALL 把该消息的消费回执透出给客户端，客户端 SHALL 据此把对应队列项移出队列，且 SHALL NOT 依赖文本匹配推断消费。回执 SHALL 通过 subagent 进度记录携带，每轮记录该轮消费的消息标识集合（非累计），并随既有 trace 事件与轮询视图透出。该集合 SHALL 在本轮内的进度记录中持续携带（非仅一次事件），并在下一轮被覆盖。

当 subagent 进入终态时，仍在队列中的消息 SHALL 被清空，并提示用户「子代理已结束，N 条消息未送达」。向已终态的 subagent 发送消息 SHALL 被拒绝，消息 SHALL NOT 进入队列，并提示用户。

主会话（chat tab）的消息队列与「立即发送」行为 SHALL NOT 因本要求改变。

#### Scenario: subagent tab 发送消息

- **WHEN** 用户在 subagent tab 下的 Composer 输入并发送
- **THEN** 消息进入该 subagent 的 inbox，其在下一个轮边界消费该消息
- **AND** 消息立即出现在 Composer 上方的待投递队列中
- **AND** 页面 SHALL NOT 弹出「消息已发送」的临时提示

#### Scenario: 模型与权限状态跟随主会话

- **WHEN** subagent tab 激活
- **THEN** Composer 上方的模型与权限模式 chips 显示主会话当前状态（与主聊天 tab 一致）

#### Scenario: subagent tab 停止运行

- **WHEN** subagent 运行中，用户点击 Composer 的 Stop
- **THEN** 该 subagent 被取消（与面板「取消」按钮等效）

#### Scenario: subagent 消费后队列项移出

- **WHEN** subagent 在轮边界消费了一条排队消息
- **THEN** 面板消息列表出现该用户消息
- **AND** 待投递队列中对应的队列项消失
- **AND** 其他未消费的队列项保留

#### Scenario: 多条消息按序消费

- **WHEN** 用户连续发送 3 条消息且均未被消费
- **THEN** 队列显示 3 项，顺序与发送顺序一致
- **AND** subagent 逐轮消费后，队列项按消费顺序移出，全部消费后队列为空

#### Scenario: 删除队列项

- **WHEN** 用户删除一条尚未消费的队列项
- **THEN** 该队列项从队列消失
- **AND** subagent SHALL NOT 再收到该消息

#### Scenario: 编辑队列项

- **WHEN** 用户编辑一条尚未消费的队列项并确认
- **THEN** 原队列项被移除，编辑后的文本作为新消息重新排队
- **AND** 新消息位于队列末尾

#### Scenario: subagent 终态时清空队列

- **WHEN** 队列中仍有 2 条未消费消息，subagent 进入终态
- **THEN** 队列被清空
- **AND** 用户看到「子代理已结束，2 条消息未送达」的提示

#### Scenario: 向终态 subagent 发送

- **WHEN** 用户在已终态 subagent 的 tab 下发送消息
- **THEN** 发送被拒绝，消息 SHALL NOT 进入队列
- **AND** 用户看到发送失败的提示

#### Scenario: 队列按 subagent 隔离

- **WHEN** 用户给 subagent A 发送 1 条消息，再切换到 subagent B 的 tab 发送 1 条消息
- **THEN** A 的队列只显示 A 的消息，B 的队列只显示 B 的消息
- **AND** 切回 A 的 tab 时 A 的队列保留

#### Scenario: 主会话队列不受影响

- **WHEN** 用户在 chat tab 发送消息且主会话正在运行
- **THEN** 消息进入主会话的 pending 队列，带「立即发送」操作
- **AND** 该行为与变更前一致

#### Scenario: 旧格式消息被消费不产生回执

- **WHEN** inbox 中存在升级前写入的、不带消息标识的用户消息，subagent 消费了它
- **THEN** 系统 SHALL 正常注入该消息，不报错
- **AND** 该消息不产生消费回执

### Requirement: assistant 正文与 reasoning 流式展示

subagent 运行期间，其面板 SHALL 通过 SSE 流实时渲染 assistant 正文（markdown 气泡）与 reasoning（推理链，可折叠样式），不依赖 3 秒轮询的完整消息刷新。

#### Scenario: 正文流式渲染

- **WHEN** subagent 的 assistant 正文 token 流产生
- **THEN** 面板对应气泡以 markdown 渲染增量追加，延迟不超过网络传输（无轮询间隔）

#### Scenario: reasoning 流式渲染

- **WHEN** 模型返回 reasoning 内容流
- **THEN** 面板以区别于正文的折叠样式实时展示 reasoning 增量

#### Scenario: 终态以最终结果为准

- **WHEN** subagent 到达终态（completed/failed/cancelled）
- **THEN** 流式缓冲被终端事件的权威结果替换，避免丢帧导致的残缺文本

### Requirement: 限流退避状态徽标

LLM 请求被 429 限流并进入退避等待时，对应 subagent 的面板状态区 SHALL 显示「限流等待中」徽标（含剩余等待时长），退避结束或请求成功后自动消失。

#### Scenario: 退避期间显示徽标

- **WHEN** subagent 的 LLM 请求收到 429 并开始退避等待
- **THEN** 其面板状态区显示限流徽标与剩余等待时间

#### Scenario: 恢复后徽标消失

- **WHEN** 退避结束且重试请求发出
- **THEN** 徽标自动移除，无需手动刷新

#### Scenario: 非限流等待不显示

- **WHEN** subagent 因工具执行、思考或普通网络延迟而等待
- **THEN** 不显示限流徽标（该徽标仅指示 429 退避）

### Requirement: 发送回执与消费回执的消息标识

发送到 subagent inbox 的每条用户消息 SHALL 由服务端分配唯一消息标识，并在发送响应中返回。消息标识 SHALL 随 inbox 记录持久化，旧记录可缺省该字段。消费回执 SHALL 引用该消息标识，SHALL NOT 以消息文本或时间戳推断。

#### Scenario: 发送响应返回消息标识

- **WHEN** 客户端发送一条消息到运行中的 subagent
- **THEN** 响应包含该消息的唯一标识
- **AND** 客户端以该标识作为队列项的键

#### Scenario: 消费回执引用标识

- **WHEN** subagent 在轮边界消费了标识为 X 的消息
- **THEN** 该 subagent 的进度记录在本轮携带包含 X 的消费标识集合
- **AND** 客户端移出标识为 X 的队列项
