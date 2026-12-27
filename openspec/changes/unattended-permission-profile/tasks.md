# Tasks

## 1. 三层枚举与映射

- [ ] 1.1 `src/config/agent.rs`：`RootPermissionMode` 新增 `Propose`；`auto_approves` 对 `Propose` 返回 `false`（doc comment 更新）；`src/sandbox/policy.rs`：`EffectiveMode::Propose`、`as_mode_key → ModeKey::Propose`、`as_str → "propose"`、`from_root_permission_mode` 映射；`src/config/sandbox_settings.rs`：`ModeKey::Propose`，sandbox 矩阵默认解析与 `Normal` 相同（Standard / HardFail / Full network），支持 `integrations.sandbox.levels.propose` 覆盖。验证：`sandbox/policy.rs` 单测——`Propose` 默认解析为 Standard/HardFail；设置 `levels.propose = High` 后解析为 High；`RootPermissionMode::Propose.auto_approves("file_write") == false`。
- [ ] 1.2 `cargo check -p wgenty_code --all-targets` 列出所有因新变体编译失败的 match；逐文件处理：`permissions/mode_store.rs`（解析/序列化 `"propose"`）、`context/memory_session.rs`（旧值兼容）、`tools/execution/background.rs`、`tools/execution/session_manager.rs`、`tools/execution/run_shell_command.rs`、`cli/headless_runtime.rs`、`cli/args.rs`、`exec_session/node_tools.rs`、`tui/app/types.rs`、`daemon/run_loop.rs`、`daemon/state.rs`。每处在 PR 描述列出"处理方式 + 理由"。验证：`cargo check` 零 error；`grep -rn 'EffectiveMode::' src | grep -v tests` 中无未处理的穷举。

## 2. Propose 语义

- [ ] 2.1 `src/permissions/policy.rs`：`validate_tool_call` 增加对 `effective_mode` 的感知（参数或从调用方传入）；当 `Propose && !tool.is_read_only()` 时直接返回 `PolicyDecision::Ask(PermissionRequest { tool_name, reason: "propose mode: non-read-only tool requires approval", session_rule })`，不查 session_rules/project 规则；`validate_tool_call_shared` 透传 mode。验证：单测——Propose 下 `file_write` 在 session_rules 含 `tool:file_write` 时仍返回 `Ask`；`file_read`/`grep` 返回 `Allow`；`Normal` 下同一 session_rules 返回 `Allow`（回归）。
- [ ] 2.2 `RootToolPort::resolve_ask`：`Propose` 下忽略 `always == true` 的 resolve，不写入 session_rules（服务端兜底）；`PermissionBridge` 的 `StructuredApproval` 路径同样在 resolve 时检查 session mode，`Propose` 下不沉淀规则。验证：单测——Propose 下 resolve `{ approved: true, always: true }` 后 `session_rules` 不含该 `tool:`，且下一次同工具调用再次 `Ask`。
- [ ] 2.3 子代理继承：确认 subagent 无显式 `permission_mode` 时跟随 root 的 `Propose`，其非只读调用经 `escalate_to_user` 到 `PermissionBridge`。验证：`task::tests` 新增用例——root Propose、subagent 调 `file_write` 时 bridge 出现 pending approval。
- [ ] 2.4 `maybe_capture_pre_edit` 在 `Propose` 下执行（不改代码，加测试锁定）。验证：`tools/mod.rs` 测试——Propose 下调用 `file_write`（已批准路径）后 checkpoint store 含该文件。

## 3. 持久化、广播与客户端

- [ ] 3.1 `permissions/mode_store.rs`：`"propose"` 可保存/恢复；会话重启恢复测试。验证：单测——保存 `propose` → 重新加载 → 仍为 `propose`（区别于 Plan 的不持久化）。
- [ ] 3.2 模式变更全局事件接受并广播 `mode: "propose"`；`PUT /sessions/:id/mode`（或现有等价端点）接受 `"propose"`。验证：`daemon/handlers/tests.rs` 新增——切换到 propose 后事件载荷 `mode == "propose"`、`GET /sessions/:id` 返回 `propose`。
- [ ] 3.3 TUI：`/mode` 选项列表新增 `Propose`（描述："Read-only tools run directly; every write needs approval"）；权限弹窗在 Propose 下隐藏/禁用 "Always"。`locales/en.ftl`、`zh.ftl` 补文案。验证：TUI 单测——`/mode propose` 解析成功；Propose 下权限弹窗的选项不含 Always。
- [ ] 3.4 Web：模式 chips 新增 `propose`；`PermissionModal` 在 `mode == propose` 时隐藏 "Always"。验证：vitest——mode 为 propose 时 modal 不渲染 Always 按钮。
- [ ] 3.5 `settings.json.example` 的 `agent.permission_mode` 注释补 `propose`；`docs/SANDBOX.md` 矩阵表补 `Propose` 行。验证：文档 diff 存在。

## 4. 集成验证

- [ ] 4.1 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test -p wgenty_code policy` / `sandbox::policy` / `mode_store` / `run_loop` 全绿；`cargo test --all` 全绿；`cd web && npm test` 全绿。验证：命令零 error。
- [ ] 4.2 手动/脚本场景：session 切 Propose → agent 调 `file_read`（直接执行）→ 调 `file_write`（弹审批，Needs you 若已实现则出现条目）→ 批准 → 文件写入且 `/undo` 可见 → 再次 `file_write`（再次弹审批）。验证：每步有观察记录。
- [ ] 4.3 `openspec validate unattended-permission-profile --strict` 通过；`CHANGELOG.md` 新增 `feat(permissions): add Propose mode — read-only by default, per-call approval for writes`。
