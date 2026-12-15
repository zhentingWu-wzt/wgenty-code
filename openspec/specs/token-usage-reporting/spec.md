# token-usage-reporting Specification

## Purpose
通过 CLI、daemon HTTP API、Web UI 与 TUI 暴露 wgenty-code 的全局与会话级 token 用量统计，支持厂商、模型、session 维度查看及时间筛选，同时保持既有 per-turn 与缓存展示行为不变。
## Requirements
### Requirement: CLI usage query command

系统 SHALL 提供 `wgenty-code usage` 子命令用于查询用量统计。该命令 SHALL 默认输出全局汇总，并支持：`--session <id>` 限定会话；`--group-by provider|model|session` 按维度分组；`--provider <name>` 与 `--model <name>` 过滤；`--since <datetime>` 与 `--until <datetime>` 时间范围过滤；`--json` 输出机器可读 JSON。文本输出 SHALL 展示调用次数、输入/缓存/输出 token 与估算费用；费用为空时 SHALL 明确显示为未知/`—`，不得显示为 `$0`。非法参数（如未知 group-by 或无效时间格式）MUST 返回非零退出码并给出错误说明；账本为空或指定 session 无记录 SHALL 返回零值结果而非错误。

#### Scenario: Default global summary
- **WHEN** 用户运行 `wgenty-code usage`
- **THEN** 命令输出全局调用次数、token 合计与估算费用（或未知标记），退出码为 0

#### Scenario: Group by provider
- **WHEN** 用户运行 `wgenty-code usage --group-by provider`
- **THEN** 输出按厂商分组的 token 与费用行，各组合计等于全局汇总

#### Scenario: Session-scoped query
- **WHEN** 用户运行 `wgenty-code usage --session s1`
- **THEN** 输出只包含 `s1` 的用量，且与全局结果中 `s1` 分组一致

#### Scenario: JSON output
- **WHEN** 用户运行 `wgenty-code usage --group-by model --json`
- **THEN** stdout 输出包含 totals 与 groups 数组的有效 JSON，字段包含调用次数、各类 token 与可空费用

#### Scenario: Unknown cost is not zero
- **WHEN** 所有匹配调用的费用均为空
- **THEN** 文本输出费用显示为未知/`—`，JSON 中费用字段为 `null`

#### Scenario: Invalid arguments fail clearly
- **WHEN** 用户运行 `wgenty-code usage --group-by project` 或传入无法解析的时间
- **THEN** 命令以非零退出码结束并输出说明性错误

### Requirement: Daemon usage HTTP API

daemon SHALL 在受保护路由上提供 `GET /api/v1/usage/summary`，返回 JSON 汇总，支持查询参数：`group_by=provider|model|session`、`session_id`、`provider`、`model`、`since`、`until`。响应 SHALL 包含总计（调用次数、各类 token、可空费用）与按 `group_by` 的分组列表；未指定 `group_by` 时只返回总计或按实现约定的单组结果。未认证请求 MUST 按现有受保护路由的鉴权行为被拒绝；非法查询参数 MUST 返回 400 类错误；无数据 SHALL 返回零值 JSON 而非错误。

#### Scenario: Authenticated summary request
- **WHEN** 已认证客户端调用 `GET /api/v1/usage/summary?group_by=session`
- **THEN** 返回 200 与包含总计及按 session 分组的 JSON，数值与账本聚合一致

#### Scenario: Unauthenticated request rejected
- **WHEN** 未携带有效凭证的客户端调用 `/api/v1/usage/summary`
- **THEN** 请求按现有受保护路由的鉴权失败行为被拒绝

#### Scenario: Invalid query parameter
- **WHEN** 客户端传入 `group_by=unknown` 或无法解析的 `since`
- **THEN** API 返回 400 类错误响应并说明无效参数

#### Scenario: Empty ledger summary
- **WHEN** 账本为空时调用 summary API
- **THEN** 返回 200 与零调用次数、零 token、空分组列表的 JSON

### Requirement: Web usage statistics and session view

Web UI SHALL 提供全局用量统计页，展示总计与按厂商、模型、session 维度的分组视图，并支持时间范围筛选；费用未知时 SHALL 显示为未知/`—` 且与 `$0` 明确区分。Web UI SHALL 在会话视图中展示当前会话的用量汇总（至少包含会话累计 token，费用可知时包含估算费用）。无数据时 SHALL 展示空状态而非报错。

#### Scenario: Global statistics page
- **WHEN** 用户打开 Web 用量统计页
- **THEN** 页面展示全局 token 与费用总计，并可在厂商、模型、session 维度间切换查看分组数据

#### Scenario: Session usage view
- **WHEN** 用户打开或完成一个会话回合
- **THEN** 会话视图显示该会话的累计用量，且包含新产生的调用

#### Scenario: Unknown cost rendering
- **WHEN** 某模型无可用定价导致费用为空
- **THEN** 界面显示未知/`—`，不显示 `$0.00`

#### Scenario: Empty state
- **WHEN** 账本没有任何记录
- **THEN** 统计页展示空状态提示，不出现错误弹窗或白屏

### Requirement: TUI live session usage display

TUI SHALL 展示当前会话的累计 token 用量，并在费用可知时展示估算费用；会话用量 SHALL 在每次用量记录产生后更新，无需重启界面。费用未知时 SHALL 仅展示 token 而不显示 `$0`。TUI MUST 保留既有的每轮输入/输出 token 与缓存命中/占比展示行为不变。

#### Scenario: Session total updates after a turn
- **WHEN** TUI 当前会话完成一轮产生 usage 的模型调用
- **THEN** TUI 的会话累计用量在无需重启的情况下反映新增 token 与费用（如可知）

#### Scenario: Unknown pricing in TUI
- **WHEN** 当前会话使用的模型没有可用定价
- **THEN** TUI 显示会话累计 token，不显示虚假的零费用

#### Scenario: Existing per-turn display preserved
- **WHEN** 一轮对话完成并显示 per-turn 输入/输出计数与缓存徽标
- **THEN** 这些既有展示的格式与含义保持不变

### Requirement: Cross-surface consistency

CLI、daemon API、Web UI 与 TUI 的用量统计 SHALL 基于同一账本与同一聚合语义；对相同的过滤条件（如相同 session 或相同时间范围），各入口报告的调用次数与 token 合计 MUST 一致。

#### Scenario: CLI and daemon API agree
- **WHEN** 在相同账本状态下分别执行 `wgenty-code usage --session s1 --json` 与 `GET /api/v1/usage/summary?session_id=s1`
- **THEN** 两者返回的调用次数与各类 token 合计一致

#### Scenario: Session total equals session group
- **WHEN** Web/TUI 展示 session `s1` 的累计用量，同时全局统计按 session 分组
- **THEN** `s1` 的显示值与分组结果中的 `s1` 数值一致

