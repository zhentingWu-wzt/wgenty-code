## ADDED Requirements

### Requirement: 自动压缩状态与原始历史分离持久化

系统 SHALL 将自动摘要、压缩边界和微压缩前沿作为请求视图状态保存，与完整原始 history 分离。自动压缩 MUST NOT 将占位符或摘要写回原始 history；手动 compact 的显式 history 重写行为不在此限制内。

#### Scenario: 自动压缩后保存完整历史

- **WHEN** 自动摘要或微压缩触发后保存会话
- **THEN** 原始 history 中工具结果仍为完整内容
- **AND** 压缩状态足以在后续运行中恢复缩小后的请求视图

#### Scenario: 非法状态不使用摘要替代历史

- **WHEN** 压缩状态缺失、版本不支持或索引超出原始 history 范围
- **THEN** 系统忽略不可验证的压缩状态并使用原始 history
- **AND** 不将摘要或占位符冒充为原始消息

### Requirement: 上下文上限错误的恢复顺序

系统 SHALL 对明确的上下文/token 上限错误使用与主动压缩一致的视图重建规则，优先摘要压缩；摘要不可用时 SHALL 才使用微压缩降级。恢复不得改变 file_read 豁免、最近工具结果保留、错误摘要保留及原始 history 持久化语义。

#### Scenario: 恢复后的请求遵循既有视图策略

- **WHEN** 一次 token-limit 恢复成功缩小请求视图
- **THEN** 视图仍遵守水位线、压实前沿、file_read 豁免和最近工具结果保留规则
- **AND** 原始 history 中不写入压缩占位符

#### Scenario: 重复上下文超限停止恢复

- **WHEN** 一次恢复后请求仍因上下文/token 上限失败
- **THEN** 系统停止重复恢复并返回上下文超限错误
- **AND** 不无限调用摘要模型或重复发送相同请求
