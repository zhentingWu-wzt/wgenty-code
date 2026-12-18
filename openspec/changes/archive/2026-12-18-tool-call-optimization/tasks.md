# Tasks

## 1. 工具重命名（核心）

- [x] 1.1 重命名 `src/tools/execution/execute_command.rs` → `run_shell_command`（工具名、文件、结构体、注册点），`exec_command.rs` → `start_shell_session`
- [x] 1.2 更新所有 Rust 引用：`src/tools/mod.rs`、`src/tools/executor.rs`、`src/teams/guarding_tool_port.rs`、`src/runtime/guardian.rs`、`src/agent/runtime/timeout.rs`、`src/tui/util.rs`、`src/tui/app/types.rs`、`src/tui/components/tool_runs.rs`、`src/config/agent.rs`、`src/wasm/client.rs`、`src/daemon/run_loop.rs`、`src/daemon/handlers/*`、`src/teams/*`、`src/permissions/policy.rs`、`src/utils/lenient_json.rs`
- [x] 1.3 更新 `src/prompts/base.md` 工具表与引用处
- [x] 1.4 更新 web 前端：`web/src/features/chat/toolDescribe.ts` 新增新名 case（保留旧名展示兼容），`toolRuns` / `sessionStore` 测试同步
- [x] 1.5 `cargo build` + `cargo test` 全量通过；web `npm test`（如涉及）通过

## 2. apply_patch 失败上下文回显

- [x] 2.1 `src/tools/filesystem/apply_patch.rs`：`context_not_found` 时模糊定位最相近位置，附 ±10 行（≤2KB，带行号）到错误消息
- [x] 2.2 单测：上下文不匹配返回片段；文件不存在不附片段；超大文件截断正确

## 3. denial schema 提示

- [x] 3.1 `validate_tool_call_shared`（src/tools/executor.rs）校验失败消息追加缺失参数名 + schema 精简描述
- [x] 3.2 确认 `guarding_tool_port` denial 路径透传增强消息；补单测

## 4. metrics 维度扩展

- [x] 4.1 `tool_metrics.db` schema 迁移 v1→v2：新增 `command_head TEXT` 列（幂等）
- [x] 4.2 记录路径：命令类工具（run_shell_command/start_shell_session/background/run_test）写入 sanitized 命令头（首 token + allowlist，失败记 `<other>`）
- [x] 4.3 查询层：summary 增加 timeout 计数 + top-N 最慢超时、超大输出（>1MB）计数按工具分组；`src/cli/tool_metrics.rs` 与 daemon handler/web 类型同步
- [x] 4.4 修复 subagent/teams 路径 `project_path` 缺失：`guarding_tool_port.rs` 等记录点传入 workdir
- [x] 4.5 单测：迁移幂等、命令头 sanitize、旧记录 NULL 显示 `<unknown>`、新维度聚合正确

## 5. 收尾

- [x] 5.1 `openspec validate tool-call-optimization --strict` 通过
- [x] 5.2 更新 `docs/` 中引用旧工具名的活跃文档（`docs/SANDBOX.md` 等），历史报告不改

## 6. 附加任务：禁止轮询 subagent 结果（prompt + 工具描述）

- [x] 6.1 `src/prompts/base.md` 的 Subagents and tasks 段增加硬约束：派发 `task` 后不得轮询（禁止 sleep 循环、禁止反复读 task result 文件、禁止重复状态检查），完成结果会自动以新 turn 送达
- [x] 6.2 `src/tools/meta/task.rs` 的 `description` 与 `src/tools/execution/background.rs` 的 `description` 增加"结果自动送达、不要轮询"提示
- [x] 6.3 补 delta spec 验收场景（tool-call-diagnostics 或 subagent-result-delivery 对应能力）
