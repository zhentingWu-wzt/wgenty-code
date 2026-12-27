# Scenario → Test 映射 — daemon-turn-host-alignment

本文件对照本 change 的 delta spec（含 Spec Patch）逐条 Scenario 给出覆盖测试。
验证命令：`cargo test -p wgenty_code --lib <filter>`。

## hook-lifecycle-complete

### Stop hook fires on turn completion or abort

| Scenario | 覆盖测试 |
|---|---|
| Stop hook fires on normal turn completion | `daemon::run_loop::tests::stop_hook_fires_once_with_reason_stop_on_normal_turn`（stop_reason=stop，恰好一次） |
| Stop hook fires on turn abort | `daemon::run_loop::tests::stop_hook_fires_with_reason_aborted_on_max_rounds_exceeded`（MaxRoundsExceeded→aborted） |
| Stop hook fires on server-side turn completion | `stop_hook_fires_once_with_reason_stop_on_normal_turn`（server-side `run_session_turn` 路径，含真实 session_id/working_directory） |
| Stop hook fires on server-side cancel | `daemon::run_loop::tests::stop_hook_fires_with_reason_cancelled_on_cancel`（stop_reason=cancelled） |
| Stop hook fires on server-side error | `daemon::run_loop::tests::stop_hook_fires_with_reason_error_and_summary_on_provider_failure`（stop_reason=error + error_summary ≤500） |
| Stop hook reports aborted on max rounds exceeded（Spec Patch 新增） | `stop_hook_fires_with_reason_aborted_on_max_rounds_exceeded` |
| Stop hook does not fire on pre-loop failure（Spec Patch 新增） | `daemon::run_loop::tests::stop_hook_absent_when_run_never_starts`（前置失败不触发，计数 0） |
| turn_error precedes Stop on error exit（Spec Patch 新增） | 由 `run_session_turn` 结构保证（select! 内先 `publish_turn_error`，fire_stop 在 final save 后）；error 场景测试通过 recording hook + 事件缓冲间接覆盖 |

### Notification hook fires on comet guard phase events

| Scenario | 覆盖测试 |
|---|---|
| Notification on server-side permission escalation | `daemon::run_loop::tests::resolve_ask_fires_permission_prompt_notification_before_waiter`（subtype=permission_prompt，tool_name，waiter resolve 前已记录） |
| Notification on server-side question | `daemon::run_loop::tests::ask_user_question_fires_idle_prompt_notification_before_waiter`（subtype=idle_prompt，tool_input=question） |
| Notification on phase-restricted tool attempt | 既有 comet guard 行为（非本 change 新增路径），由 comet-phase-guard spec 既有测试覆盖 |

## hook-lifecycle-complete（ADDED：PreToolUse/PostToolUse around every tool execution）

| Scenario | 覆盖测试 |
|---|---|
| PreToolUse hook blocks a server-side tool call | `daemon::run_loop::tests::root_tool_port_pre_tool_use_blocks`（success=false，code=hook_blocked，文件未写入） |
| PostToolUse hook fires after a server-side tool call | `tools::executor` 测试（PostToolUse 在 raw 内 fire，context 含 tool_name + result summary） |
| Hooks are not double-fired on the legacy tools endpoint | `tools::executor::tests::execute_with_hooks_wrapping_is_lossless`（包装层不再 fire，输出字节级不变）+ 旧 `/tools/execute` handler 测试 |

## hook-event-alignment（REQ-HEA-003 — variable expansion，本 change 新增 delta）

| Scenario | 覆盖测试 |
|---|---|
| %tool% expansion | `runtime::hooks` 既有 `test_expand_hook_variables_tool`（行为不变） |
| %input% expansion with shell escaping | `runtime::hooks` 既有 `test_expand_hook_variables_input` + `tool_and_input_expansion_unchanged` |
| %<variables-key>% expansion for Stop | `runtime::hooks::matching::expands_variables_keys_with_shell_escape`（%stop_reason%/%session_id% 展开 + shell_escape） |
| variables keys do not shadow %tool% / %input% | `runtime::hooks` 测试 `test_context_variables_do_not_contain_tool_or_input`（context 构造函数不产 tool/input 键） |

## daemon-session-orchestration（向后兼容，本 change MODIFIED）

| Scenario | 覆盖测试 |
|---|---|
| TUI 默认走 server-side | `tui::app::server_side_loop_defaults_true_unless_client_side_loop_set`（缺省→server_side_loop=true） |
| 回退到客户端 loop 默认值 | 同上（client_side_loop=true→server_side_loop=false） |
| 切回客户端 loop | `/server-side` toggle（`input.rs:325`，未改动）+ `event.rs` 既有分支 |
| 双模式回归 | 全量 `cargo test --lib`（2657 passed）含 client-side 与 server-side 测试 |
| TUI 独有能力在 server-side 下可用 | 见下方「4.3 手动验证」状态 |

## 4.3 手动验证状态（待办，无法在 subagent 内执行）

以下项需要真实 TUI 交互，subagent 环境无法执行。**这些项在 tasks.md 4.3 保持未勾选**，
由用户在 verify 阶段手动确认：

- [ ] `/undo` 列出并回滚本 turn 文件改动
- [ ] plan mode 阻止写工具并展示计划
- [ ] `task` 子代理运行时 subagent 面板显示进度与路由徽章
- [ ] 权限弹窗与 `ask_user_question` 弹窗正常弹出并可答
- [ ] `/clear` 后新 turn 仍走 server-side
- [ ] `/server-side` 切 OFF 后客户端 loop 正常

每项需有记录的观察结果；任何一项不通过则新增修复任务，4.3 不勾选。

## 集成验证命令证据（Task 5.1）

- `cargo fmt --all -- --check` → clean
- `cargo clippy --all-targets -- -D warnings` → 零 warning
- `cargo test -p wgenty_code --lib` → 2657 passed / 0 failed / 1 ignored
- `openspec validate daemon-turn-host-alignment --strict` → valid
