## ADDED Requirements

### Requirement: 跨厂商派发失败时回归会话厂商

当子代理经跨厂商兜底派发（其路由信息标记为跨厂商）并因模型可用性失败触发 fallback 时，系统 SHALL 首选用会话厂商的会话当前模型重派该子代理（沿用原派发的端点凭据解析方式，但指向会话厂商），SHALL NOT 先查阅配置的 fallback 模型链。重派 SHALL 复用原任务的用户提示与系统提示，并 SHALL NOT 嵌套派发子代理。

回归重派成功时，系统 SHALL 用重派结果替换原失败结果，并将该子代理的路由信息更新为会话厂商 / 会话模型、清除跨厂商标记、记录回归重试标记。回归重派失败时，系统 SHALL 保留原失败结果并交付给父代理的模型决定，SHALL NOT 再次重派，也 SHALL NOT 转而尝试配置的 fallback 模型链。

非跨厂商派发的子代理发生模型可用性失败时，系统 SHALL 继续按「Fallback model selection uses configured fallback chain only for model failures」使用配置的 fallback 模型链，行为不变。

#### Scenario: 跨厂商子代理失败后用会话模型重派成功

- **WHEN** 一个子代理被跨厂商派发到其他厂商的 heavy 模型
- **AND** 该厂商返回额度耗尽或限流错误，子代理以模型不可用失败
- **THEN** 系统用会话厂商的会话当前模型重派该子代理一次
- **AND** 重派成功后父代理收到重派结果
- **AND** 该子代理的路由信息更新为会话厂商 / 会话模型并标记发生过回归重试

#### Scenario: 回归重派也失败时保留原失败

- **WHEN** 跨厂商子代理失败后的会话模型重派再次失败
- **THEN** 系统 SHALL NOT 进行第二次重派
- **AND** 系统 SHALL NOT 尝试配置的 fallback 模型链
- **AND** 失败交付给父代理的模型决定

#### Scenario: 嵌套子代理回归到根会话模型

- **WHEN** 根代理的会话模型属于 Zhipu
- **AND** 根代理派发的子代理被跨厂商路由到 Kimi，该子代理又派发了孙代理，孙代理同样被跨厂商路由到 Kimi 并以模型不可用失败
- **THEN** 孙代理的回归重派 SHALL 使用根会话的会话模型（Zhipu）
- **AND** 系统 SHALL NOT 以其父代理的模型（Kimi）作为回归目标

#### Scenario: 同厂商子代理失败走原有 fallback 链

- **WHEN** 一个子代理在会话厂商内派发
- **AND** 该子代理以模型不可用失败
- **THEN** 系统按原有规则从配置的 fallback 模型链中选择模型重派
- **AND** 系统 SHALL NOT 改用会话当前模型作为首选

#### Scenario: 无法确定会话厂商时走原有 fallback 链

- **WHEN** 一个子代理被标记为跨厂商派发后以模型不可用失败
- **AND** 系统无法确定会话厂商（配置中没有当前选中模型的厂商归属）
- **THEN** 系统按原有规则从配置的 fallback 模型链中选择模型重派

## MODIFIED Requirements

### Requirement: Fallback is single-shot and non-recursive

Each task SHALL be allowed at most one parent self-execution fallback. The fallback execution itself SHALL NOT trigger another fallback for the same task, regardless of whether the fallback used the cross-provider return path (session model on the session provider) or the configured fallback model chain. If the fallback execution itself fails, the system SHALL NOT recursively trigger another fallback for the same task, SHALL NOT fall through from the cross-provider return path to the configured fallback model chain. The final failure SHALL be delivered to the root coordinator's model for a decision (retry with different configuration, skip, or abort), preserving a terminal signal rather than looping.

#### Scenario: Fallback success completes the task
- **WHEN** the parent self-execution fallback runs and produces a result
- **THEN** the task SHALL be marked completed with the fallback result
- **AND** no further fallback SHALL be attempted

#### Scenario: Fallback failure does not recurse
- **WHEN** the parent self-execution fallback runs and fails
- **THEN** the system SHALL NOT trigger a second fallback for the same task
- **AND** the final failure SHALL be delivered to the root coordinator's model as a terminal failure

#### Scenario: Cross-provider return does not chain into fallback model list
- **WHEN** a cross-provider dispatched child fails with a model-availability failure
- **AND** the return-to-session-provider re-dispatch also fails
- **THEN** the system SHALL NOT attempt the configured fallback model chain for the same task
- **AND** the single fallback allowance for this task is consumed

#### Scenario: Fallback counter is per-task
- **WHEN** multiple tasks are dispatched and more than one fails with a fallback-eligible failure
- **THEN** each task SHALL independently be granted exactly one fallback attempt
- **AND** a fallback consumed by one task SHALL NOT count against another task

### Requirement: Fallback model selection uses configured fallback chain only for model failures

When the fallback is triggered by a model-availability failure of a child that was NOT dispatched cross-provider, the fallback execution SHALL use a configured fallback model (selected from a fallback model source defined at design time). When the failing child WAS dispatched cross-provider, the fallback execution SHALL first use the session provider's session model as defined in 「跨厂商派发失败时回归会话厂商」; the configured fallback model chain is not consulted for that attempt. When the fallback is triggered by a pre-dispatch structural failure, the fallback execution SHALL use the parent agent's current model and SHALL NOT perform model switching.

#### Scenario: Model failure uses fallback model
- **WHEN** the fallback is triggered by a model-availability failure of a child dispatched inside the session provider
- **AND** a fallback model is configured
- **THEN** the fallback execution SHALL use the configured fallback model

#### Scenario: Model failure with no fallback model configured degrades gracefully
- **WHEN** the fallback is triggered by a model-availability failure of a child dispatched inside the session provider
- **AND** no fallback model is configured
- **THEN** the fallback SHALL NOT self-execute
- **AND** the failure SHALL be delivered to the parent agent's model for a decision (equivalent to today's behavior)

#### Scenario: Structural failure does not switch model
- **WHEN** the fallback is triggered by a pre-dispatch structural failure (depth, concurrency, task-group)
- **THEN** the fallback execution SHALL use the parent agent's current model
- **AND** SHALL NOT consult or switch to a fallback model
