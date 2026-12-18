# tool-call-diagnostics Specification

## Purpose

工具调用失败诊断增强：让高频失败（apply_patch 上下文不匹配、参数缺失 denial）单轮可自愈，并让 tool-call monitoring 账本支撑命令级失败/超时/输出体积分析，且不突破"只记元数据"的隐私约束。

## ADDED Requirements

### Requirement: apply_patch 失败上下文回显

当 `apply_patch` 因补丁上下文与文件当前内容不匹配（`context_not_found`）失败时，错误消息 SHALL 附带目标文件中最相近位置的当前内容片段（定位行上下各约 10 行，总上限 2KB），使调用方无需额外 `file_read` 即可修正补丁。

#### Scenario: 上下文不匹配时返回当前片段

- **WHEN** apply_patch 的 hunk 定位文本在目标文件中找不到且触发了 context_not_found
- **THEN** 错误消息包含目标文件中最相近位置的当前行段（标注行号范围）
- **AND** 消息显式说明这是文件当前内容，供调用方重新生成补丁

#### Scenario: 目标文件不存在时不附片段

- **WHEN** apply_patch 因文件不存在（file_not_found）失败
- **THEN** 错误消息不包含内容片段，维持现有行为

### Requirement: 参数校验 denial 自包含提示

前置参数校验（guardian/policy 层的 `validate_tool_call_shared`）拒绝一次工具调用时，返回给模型的错误消息 SHALL 指出缺失或非法的参数名，并附带该参数的 schema 精简描述（类型与用途说明）。

#### Scenario: 缺少必填参数

- **WHEN** 一次工具调用因缺少 required 参数被前置校验拦截
- **THEN** 返回消息包含缺失参数名、其类型与描述
- **AND** 该 denial 仍被 tool-call monitoring 以原 error_code 记录

### Requirement: metrics 账本命令头维度

tool metrics 账本 SHALL 为执行命令类工具（run_shell_command、start_shell_session、background；无 command 入参的工具如 run_test 不适用）的记录附加 sanitized 命令头字段：仅命令的首个 token，经 allowlist 字符过滤（字母数字及 `-_./`），不合规时记 `<other>`；绝不记录命令参数。旧记录该字段为 NULL，查询时显示 `<unknown>`。

#### Scenario: 记录命令头

- **WHEN** 一次 run_shell_command 调用被执行且监控启用
- **THEN** 账本记录包含其命令首 token（如 `cargo`、`git`）
- **AND** 账本任何字段都不包含命令参数

#### Scenario: 数据库幂等迁移

- **WHEN** 已存在的 tool_metrics.db 被新版本打开
- **THEN** schema 自动迁移新增命令头列，重复执行迁移不产生错误

### Requirement: metrics summary 超时与超大输出维度

tool-metrics 查询 summary SHALL 提供超时调用计数与 top-N 最慢超时列表，以及单次输出超过 1MB 的调用计数。

#### Scenario: 查询超时与超大输出

- **WHEN** 用户运行 `wgenty-code tool-metrics` 查询 summary
- **THEN** 输出包含 timeout 类失败的数量与耗时 top-N
- **AND** 输出包含 output_bytes 超过 1MB 的调用计数及按工具分组

### Requirement: subagent 调用记录 project_path

由 subagent（含 teams 路径）发起的工具调用记录 SHALL 携带其工作目录对应的 project_path，使按项目维度的分析覆盖全部调用。

#### Scenario: subagent 工具调用带项目路径

- **WHEN** subagent 执行一次工具调用且监控启用
- **THEN** 账本记录的 project_path 等于该 subagent 的工作目录

### Requirement: 禁止轮询 subagent 结果的指引

系统提供给模型的 prompt 与工具描述 SHALL 明确告知：`task` 派发后的结果会自动以新 turn 送达，调用方不得轮询等待（禁止 sleep 循环、禁止反复读取 task result 文件、禁止重复状态检查）。

#### Scenario: prompt 与工具描述包含禁止轮询指引

- **WHEN** 系统向模型下发 system prompt 与工具定义
- **THEN** Subagents and tasks 段落与 `task`/`background` 工具描述中包含"结果自动送达、不要轮询"的明确指引
