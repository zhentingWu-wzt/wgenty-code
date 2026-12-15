# token-usage-ledger Specification

## Purpose
持久记录 wgenty-code 每次 LLM 调用的 token 用量、归因维度与估算费用，并提供全局与 session 级聚合查询及可覆盖的内置定价解析，使 token 消耗可回看、可按厂商/模型/session 分析。
## Requirements
### Requirement: Every usage-reporting LLM call is recorded

系统 SHALL 在每次收到 provider 报告的 usage 的 LLM 调用完成后，追加一条不可变的使用记录。记录 SHALL 至少包含：发生时间、session 标识（可获取时）、调用用途/agent 角色、厂商（provider）、模型、总输入 token、未缓存输入 token、缓存读取 token、缓存写入 token、输出 token、总 token、估算费用（可空）以及定价来源标识。输入 token 拆分 SHALL 遵循 provider 报告口径，不得重复计数或凭空估算；provider 未报告 usage 的响应 MUST NOT 生成记录。

#### Scenario: Main loop call with cache split is recorded
- **WHEN** 一次主循环 LLM 调用收到 `prompt_tokens=15000`、`cached_tokens=12000`、`cache_creation_tokens=1000`、`completion_tokens=500`
- **THEN** 账本新增一条记录，总输入为 15000、未缓存输入为 2000、缓存读取为 12000、缓存写入为 1000、输出为 500

#### Scenario: Subagent call keeps session attribution
- **WHEN** session `s1` 内的 subagent 发起一次 LLM 调用并收到 usage
- **THEN** 该调用记录关联 `s1`，且用途/agent 角色标记为 subagent 而非主循环

#### Scenario: Compaction or memory call is attributed by purpose
- **WHEN** session `s1` 触发一次 compaction 或记忆整理 LLM 调用并收到 usage
- **THEN** 该调用记录关联 `s1`，且用途标记为其实际用途（如 compaction/memory）

#### Scenario: Response without usage creates no record
- **WHEN** provider 响应中不包含 usage 字段
- **THEN** 不创建用量记录，也不写入估算的 token 数值

#### Scenario: Accounting failure does not fail the request
- **WHEN** 用量存储不可写或写入过程中发生 I/O 错误
- **THEN** 当前对话/工具/子代理请求仍按正常结果完成，错误仅记录到诊断日志

### Requirement: Attribution dimensions are preserved

用量记录 SHALL 保留稳定且可查询的归因维度：session 标识、厂商、模型、调用用途/agent 角色。同一 session 内跨多轮、模型切换或权限模式变化的调用 MUST 使用同一 session 标识，并按每次调用实际使用的厂商与模型分别记录。subagent 的 LLM 调用 MUST 归入启动它的父 session 标识，即使 subagent 自身具有独立的内部 session 标识也不得另行记为子 session 或未归属；其与主循环调用通过用途/agent 角色区分。无法获取归因上下文的调用 SHALL 以明确的未归属标识记录，而不是丢弃该条用量。

#### Scenario: Model switch within a session
- **WHEN** session `s1` 先使用 provider `opencode` 的模型 `m1`，切换后使用 provider `anthropic` 的模型 `m2`
- **THEN** 两条记录均关联 `s1`，且分别记录各自的 provider 与 model

#### Scenario: Unattributed call is retained
- **WHEN** 某次 LLM 调用无法获取 session 标识
- **THEN** 该调用仍写入记录，session 维度标记为未归属，且其 token 计入全局汇总

#### Scenario: Subagent shares parent session
- **WHEN** 主 agent 在 session `s1` 中启动 subagent（即使该 subagent 拥有自己的内部 session 标识），subagent 完成多次 LLM 调用
- **THEN** 这些调用记录的 session 标识均为父 session `s1`，全部计入 `s1` 的 session 汇总，同时可通过用途/agent 维度与主循环调用区分

### Requirement: Durable local persistence and queryable aggregation

用量记录 SHALL 持久化到本地存储，进程重启后仍可查询。账本 SHALL 支持全局（跨所有 session）汇总与按 session 汇总，并支持按厂商、模型、session 三个维度分组聚合；聚合结果 SHALL 包含调用次数、输入/缓存读取/缓存写入/输出 token 合计与费用合计（可空），且 SHALL 支持按时间范围、厂商、模型、session 过滤。账本为空或过滤无匹配时 SHALL 返回零值结果而非错误。并发写入（如并行 subagent）MUST NOT 丢失已确认完成的记录。

#### Scenario: Restart preserves history
- **WHEN** 进程写入若干用量记录后退出并重新启动
- **THEN** 重启后的全局与 session 查询结果包含退出前的全部记录

#### Scenario: Global aggregation across sessions
- **WHEN** 账本中有来自 session `s1` 与 `s2` 的记录
- **THEN** 全局汇总返回两个 session 的调用次数与 token 合计，且按 provider、model、session 分别分组时各组之和等于全局合计

#### Scenario: Session filter
- **WHEN** 查询指定 session `s1`
- **THEN** 结果仅包含关联 `s1` 的记录，与全局汇总中 `s1` 的分组值一致

#### Scenario: Time and dimension filters combine
- **WHEN** 查询同时指定时间范围、厂商 `opencode` 与模型 `m1`
- **THEN** 仅统计同时满足所有过滤条件的记录

#### Scenario: Empty result is a valid zero summary
- **WHEN** 账本没有任何记录，或过滤条件无匹配记录
- **THEN** 查询返回零调用次数、零 token 与空分组列表，且不报错

#### Scenario: Concurrent writes are not lost
- **WHEN** 多个并行 subagent 同时完成 LLM 调用并写入用量
- **THEN** 所有成功完成的调用均可在之后的查询中找到，无记录丢失或损坏

### Requirement: Pricing resolution with configuration override

每次调用的估算费用 SHALL 按以下优先级解析：首先使用用户配置中该厂商/模型对应的 pricing 覆盖；否则使用内置的 LiteLLM 来源定价快照按厂商+模型匹配；两者都无法匹配时，费用 MUST 为空（unknown）而不是 0。费用计算 SHALL 区分未缓存输入、缓存读取、缓存写入与输出四类 token 的单价；当缓存单价未单独定义时，沿用现有配置语义回退到输入单价。内置定价快照 SHALL 附带其开源许可归属说明。

#### Scenario: Configured pricing overrides built-in snapshot
- **WHEN** 用户配置为模型 `m1` 设置了 pricing，且内置快照也包含该模型价格
- **THEN** 记录与汇总使用用户配置的价格计算费用

#### Scenario: Built-in snapshot prices a known model
- **WHEN** 用户未配置 pricing，但内置快照包含厂商 `deepseek` 的模型 `deepseek-chat`
- **THEN** 该模型调用按快照单价与四类 token 拆分计算费用，并标记定价来源为内置快照

#### Scenario: Unknown model yields null cost
- **WHEN** 某次调用使用的厂商+模型既无配置价格也不在内置快照中
- **THEN** 该调用记录保留完整 token 计数，费用为空，不得记为 0 美元

#### Scenario: Cache rates fall back to input rate
- **WHEN** 解析到的 pricing 只定义了输入与输出单价，未定义缓存读取/写入单价
- **THEN** 缓存读取与缓存写入 token 按输入单价计费，与现有配置语义一致

### Requirement: Privacy and data minimization

用量记录 MUST NOT 包含提示词、用户消息、工具输出、模型响应正文、API key 或认证头等敏感内容；仅保存 token 计数、费用及归因元数据（时间、session、用途、厂商、模型、可选项目路径与定价来源）。

#### Scenario: Record contains no conversation content
- **WHEN** 一次包含大段系统提示、工具结果与响应文本的 LLM 调用被记账
- **THEN** 该记录及任何查询响应中均不出现上述文本内容或凭证信息

