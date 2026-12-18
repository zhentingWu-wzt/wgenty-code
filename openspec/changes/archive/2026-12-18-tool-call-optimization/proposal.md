## Why

Tool-call monitoring 数据分析（1227 条真实调用记录）暴露三类可消除的失败与盲区：模型混淆 `execute_command`/`exec_command` 两个近名工具导致参数缺失 denial；`apply_patch` 失败率 6.9%（全工具最高）但错误消息缺少修正所需上下文；metrics 账本缺少命令头/超时/超大输出维度，且 33% 记录缺失 `project_path`，无法支撑深度失败分析。

## What Changes

- **BREAKING**: `execute_command` 重命名为 `run_shell_command`（阻塞一次性执行），`exec_command` 重命名为 `start_shell_session`（交互式会话）；同步更新注册表、prompt、web 前端与测试
- `apply_patch` 在 `context_not_found` 失败时，错误消息自动附带目标文件当前相关行段，模型单轮即可修正补丁
- 前置校验 denial（`validate_tool_call_shared`）返回给模型的消息附带缺失参数名与 schema 精简提示
- tool metrics 账本新增 sanitized 命令头字段（仅首个 token，如 `cargo`/`git`，不记参数），summary 增加超时 top-N 与超大输出（>1MB）计数
- 修复 subagent 工具调用路径缺失 `project_path` 的采集缺口

## Capabilities

### New Capabilities
- `tool-call-diagnostics`: 工具调用失败诊断增强——apply_patch 失败上下文回显、denial schema 提示、metrics 命令头/超时/超大输出维度与 project_path 采集完整性

### Modified Capabilities
- `server-interaction-tools`: shell 执行工具命名变更（`execute_command`→`run_shell_command`、`exec_command`→`start_shell_session`），属 spec 级行为变化

## Impact

- **代码**: `src/tools/execution/{execute_command,exec_command}.rs`、`src/tools/mod.rs`、`src/teams/guarding_tool_port.rs`、`src/tools/filesystem/apply_patch.rs`、`src/tool_metrics/{ledger,query}.rs`、`src/tools/executor.rs`、`src/daemon/run_loop.rs`、`src/prompts/base.md`、`src/cli/tool_metrics.rs`、`web/src/features/chat/toolDescribe.ts`、`web/src/features/tool-metrics/` 及对应测试
- **数据**: `tool_metrics.db` schema 新增 `command_head` 列（SCHEMA_VERSION 1→2 迁移）；历史记录中旧工具名保留，新旧名并存显示
- **历史 session**: `~/.wgenty-code/sessions/*.json` 中的旧工具名记录不回迁，恢复旧会话时旧名展示为普通文本
