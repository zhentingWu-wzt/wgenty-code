# subagent-interaction-visibility Specification

## Purpose
Subagent 面板的交互与可观察性：主 Composer 在 subagent tab 下复用、assistant 正文与 reasoning 的流式展示、限流退避期间的状态徽标，让 subagent 从黑盒变成可交互、可观察的工作视图。

## Requirements

### Requirement: subagent tab 下复用主 Composer

当用户切换到 subagent 详情 tab 时，页面底部的主 Composer SHALL 保持可用，发送的消息路由到该 subagent 的 inbox（下一轮边界生效）；Stop 按钮取消该 subagent；模型与权限模式 chips 跟随主会话状态展示。面板内的简易消息输入区 SHALL 移除，避免两处输入。

#### Scenario: subagent tab 发送消息

- **WHEN** 用户在 subagent tab 下的 Composer 输入并发送
- **THEN** 消息进入该 subagent 的 inbox，其在下一个轮边界消费该消息
- **AND** 面板消息列表出现该用户消息

#### Scenario: subagent tab 停止运行

- **WHEN** subagent 运行中，用户点击 Composer 的 Stop
- **THEN** 该 subagent 被取消（与面板「取消」按钮等效）

#### Scenario: 模型与权限状态跟随主会话

- **WHEN** subagent tab 激活
- **THEN** Composer 上方的模型与权限模式 chips 显示主会话当前状态（与主聊天 tab 一致）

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
