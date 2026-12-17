## ADDED Requirements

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
