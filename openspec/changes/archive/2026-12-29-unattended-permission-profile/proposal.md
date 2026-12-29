# Proposal

## Why

自动化 run 与任何无人值守的 turn 需要"**只读直接跑、写操作必须等人**"的权限语义。现有四档 `EffectiveMode { Plan, Normal, AcceptEdits, Yolo }` 都面向"人在旁边"：`Normal` 会因 session 规则（`tool:x` 已批准）自动放行写工具，`Plan` 虽只读但没有"提议"通道（写工具直接被拒，模型只能放弃或口头说明）。Orca 对外的 bot 默认 `Ask for approval`、`Look around` 只读，正是这一档。参考 `docs/design/2026-12-27-orca-bots-reference.md` §2.3 与 Phase B.4。

## What Changes

- **新增 `EffectiveMode::Propose`**（与 Plan 同级）：只读工具（`is_read_only() == true`）按现有路径直接执行；任何非只读工具调用在策略校验**之前**强制转为 `Ask`，无视 session 规则与 `auto_approves`，经 bridge 等人（配合 `needs-you-inbox` 即进入收件箱）；人批准后该次调用执行，并在同一 daemon 进程内对**字节级相同**的重试免问（内存态幂等缓存），不沉淀为 session 规则、不来自 "Always"、不在重启后保留。
- **配置层新增 `RootPermissionMode::Propose`**：`auto_approves` 恒 `false`；`EffectiveMode::from_root_permission_mode` 映射；`ModeKey::Propose` 用于 sandbox 矩阵（默认等同于 `Normal` 的 sandbox 级别，可在 `integrations.sandbox.defaults_by_mode.propose` / `fail_mode_by_mode.propose` 覆盖）。
- **session 级切换**：`Propose` 可像其他模式一样按 session 覆盖（`session-scoped-model-mode` 的既有机制），TUI `/mode`、Web 模式 chips 可选；事件广播携带 `propose` 字符串。
- **工具层行为**：`Propose` 下 `maybe_capture_pre_edit` 仍执行（人批准后的写需要 checkpoint，便于 `/undo`）；sandbox 解析把 `Propose` 视作 `Normal` 级别（只读命令在 sandbox 内执行；被批准的写命令同 Normal）。
- **子代理继承**：子代理跟随 session 模式（既有"未设置则跟随 root"语义），`Propose` 下子代理的 Ask 走既有 `escalate_to_user`。
- **不变**：现有四档行为；`Yolo`/`AcceptEdits` 仍需显式选择；guardian、hooks、sandbox 对 `Propose` 的作用与对 `Normal` 一致。

## Capabilities

### New Capabilities

（无——行为归属现有权限与模式 capability）

### Modified Capabilities

- `sandbox-permission-linkage`: 「Mode to sandbox profile matrix」补充——`Propose` 模式 SHALL 解析为与 `Normal` 相同的默认 sandbox 级别，可经 `integrations.sandbox.levels.propose` 覆盖；`ToolContext carries EffectiveMode` 补充 `Propose`。
- `session-scoped-model-mode`: 「权限模式 session 覆盖」补充 `propose` 为合法覆盖值；「事件广播携带会话标识」补充模式变更事件可为 `propose`。
- `subagent-tool-permissions`: 「Configurable subagent permission defaults」补充——session 为 `Propose` 时子代理跟随该模式，其非只读工具调用 SHALL 经 `Ask` 升级到用户。
- `subagent-tier-routing`: 若该 spec 对 explore 子代理有"只读强制"要求，补充 `Propose` 下同语义（本 change 仅核对，不改其 explore 规则）。

## Impact

- **后端**：`src/sandbox/policy.rs`（枚举 + 映射）、`src/config/agent.rs`（`RootPermissionMode::Propose`、`auto_approves`）、`src/config/sandbox_settings.rs`（`ModeKey::Propose`）、`src/permissions/policy.rs`（`propose_gate` + `ProposeApprovalCache`）、`src/daemon/run_loop.rs` 与 `src/teams/guarding_tool_port.rs`（两个 gate 调用点 + 缓存短路）、`src/daemon/handlers/permissions.rs`（`always` 切断）、`src/daemon/state.rs`（缓存句柄）、`src/cli/args.rs`、`src/tui/app/types.rs`。非测试代码中的穷举 `match` 仅三处，其余引用 `EffectiveMode::` 的文件均为构造或 `_ =>` 兜底，由 `cargo check` 确认。
- **配置**：`settings.json` 的 `agent.permission_mode` 新增合法值 `propose`；`integrations.sandbox.defaults_by_mode` / `fail_mode_by_mode` 新增可选 `propose` 键。
- **接口**：`PUT /sessions/:id/mode` 等模式切换端点接受 `"propose"`；模式变更事件载荷不变。
- **风险**：枚举新增变体会让所有穷举 `match` 编译失败——这是期望的编译期检查，逐处审查而非用 `_ =>` 一笔带过；`Propose` 若被误用于交互场景，用户会看到比 Normal 更多的审批弹窗（可切回）。
