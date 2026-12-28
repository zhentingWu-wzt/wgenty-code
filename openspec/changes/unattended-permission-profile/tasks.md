# Tasks

## 1. 三层枚举与映射

- [ ] 1.1 `src/config/agent.rs`：`RootPermissionMode` 新增 `Propose`；`auto_approves` 对 `Propose` 返回 `false`（doc comment 更新）；`src/sandbox/policy.rs`：`EffectiveMode::Propose`、`as_mode_key → ModeKey::Propose`、`as_str → "propose"`、`from_root_permission_mode` 映射、`default_level` 把 `Propose` 并入 `Normal | AcceptEdits` 臂（Standard）；`src/config/sandbox_settings.rs`：`ModeKey::Propose`（`defaults_by_mode` / `fail_mode_by_mode` 自动支持 `propose` 键）；`src/cli/args.rs:1155` `sandbox status` 数组补 `Propose`。验证：`sandbox/policy.rs` 单测——`Propose` 默认解析为 Standard/HardFail 且 `source == Default`；设置 `defaults_by_mode[Propose] = High` 后解析为 High 且 `source == SettingsOverride`；`RootPermissionMode::Propose.auto_approves("file_write") == false`；`serde_json::to_string(Propose) == "\"propose\""`。
- [ ] 1.2 `cargo check -p wgenty_code --all-targets` 列出所有因新变体编译失败的 match；逐文件处理（预期非测试穷举点只有 `sandbox/policy.rs`、`config/agent.rs`、`tui/app/types.rs`，其余为构造/`_ =>`）：`tui/app/types.rs` 新增 `AgentMode::Propose`（`color` 独立色、`next()` 环 Normal → PlanMode → Propose → AcceptEdits → Yolo、`to_root_permission_mode`/`to_effective_mode` 映射 Propose）；`cli/headless_runtime.rs:169` guardian 分支确认不变；`permissions/mode_store.rs`、`context/memory_session.rs` 的 `== Plan` 归一化确认对 Propose 无影响。每处在 PR 描述列出"处理方式 + 理由"。验证：`cargo check` 零 error；`rg -n 'EffectiveMode::|RootPermissionMode::|ModeKey::' src -g '!**/tests.rs'` 中无未处理的穷举。

## 2. Propose 语义

- [ ] 2.1 `src/permissions/policy.rs`：新增 `ProposeDecision::{Bypass, ForceAsk}`、`propose_gate(mode, tool)`（判断顺序 mode → `is_read_only()`）与 `propose_permission_request(tool_name, args)`（`reason: "propose mode: {tool} is not read-only and needs approval"`，`session_rule: "propose:{tool}:{sha256 前缀}"`）。`RootToolPort::execute`（`run_loop.rs:867`）与 `GuardingToolPort::execute`（`guarding_tool_port.rs:296`）在 `validate_tool_call_shared` 之前调用 gate；`ForceAsk` 跳过 policy 直接进 `resolve_ask`。`ToolPort` trait 文档注明 `propose_gate` 为必经步骤。验证：单测（T-Gate）——两个 port 下 Propose + `file_write` + session_rules 含 `tool:file_write` 时 bridge 出现 pending 且 `session_rule` 以 `propose:` 开头；`file_read`/`grep` 直接执行；Normal + 同规则 → `Allow`（回归）。
- [ ] 2.2 `ProposeApprovalCache`（`src/permissions/policy.rs` 或同目录新文件）：`key(tool_name, args) = "{tool}:{sha256(args.to_string())}"`；`contains/insert/remove/register_request(request_id → key)/take_request(request_id)/retain_session(session_id)`；FIFO 上限 4096；挂到 `DaemonState`，`RootToolPort::new` 与 `SubagentPermissionContext` 构造处以 `Arc` 注入（测试构造用独立实例）。gate 抛出 Ask 时 `register_request`；`resolve_ask` 在 `rule_approved` 短路同位置对缓存命中短路（gate 对命中返回 `Bypass`，但 policy 仍可能 Ask，故 `resolve_ask` 也需短路）。验证：单测（T-Hash、T-Idem）——`{"b":1,"a":2}` 与 `{"a":2,"b":1}` 同 key；批准后同参数重试不产生新 pending；不同参数重试产生新 pending；新实例（模拟重启）为空 → 再次 Ask。
- [ ] 2.3 "Always" 切断：`src/daemon/handlers/permissions.rs:31` `resolve_subagent_permission` 在 resolve 前读 pending approval；`session_rule` 以 `propose:` 开头且 `approved` 时忽略 `body.always`、不调用 `approve_rule`，改为 `cache.insert(take_request(request_id))`；拒绝时仅 `take_request` 清理。`RootToolPort::resolve_ask`（`run_loop.rs:836-841`）的 `session_rules.insert` 对 `propose:` 前缀跳过（兜底）。验证：`daemon/handlers/tests.rs`（T-Always）——Propose ask 以 `{approved: true, always: true}` resolve 后 `session_rules` 不含 `tool:x`、缓存含该 key；非 Propose ask 同样输入仍写规则（回归）。
- [ ] 2.4 子代理继承：`SubagentPermissionContext` 构造处（`DaemonState` 路径）注入同一缓存句柄；确认 subagent 无显式 `permission_mode` 时跟随 root 的 `Propose`，其非只读调用经 `escalate_to_user` 到 `PermissionBridge`。验证：`task::tests`（T-Sub）——root Propose、subagent 调 `file_write` 时 bridge 出现 pending；root 批准后 subagent 同参数重试免问。
- [ ] 2.5 `maybe_capture_pre_edit` 在 `Propose` 下执行（不改代码，加测试锁定）。验证：`tools/mod.rs` 测试（T-Checkpoint）——Propose 批准路径下 `file_write` 后 checkpoint store 含该文件。

## 3. 持久化、广播与客户端

- [ ] 3.1 持久化无需改代码（`== Plan` 归一化对 Propose 无影响），加测试锁定。验证：`permissions/mode_store.rs` 与 `context/memory_session.rs` 单测（T-Persist）——保存 `propose` → persist → 重新加载 → 仍为 `propose`；`Plan` 仍被归一化。
- [ ] 3.2 `POST /api/v1/permission-mode` 与 `ModeChanged` 广播自动接受 `propose`（handler 已反序列化 `RootPermissionMode`），加测试。验证：`daemon/handlers/tests.rs`（T-Broadcast）——切换到 propose 后事件载荷 `mode == "propose"`、`GET /api/v1/permission-mode` 返回 `propose`。
- [ ] 3.3 TUI：`/mode` 选项列表新增 `Propose`（描述："Read-only tools run directly; every write needs approval"）；权限弹窗对 `session_rule` 以 `propose:` 开头的 pending 项隐藏/禁用 "Always"。`locales/en.ftl`、`zh.ftl` 补文案。验证：TUI 单测（T-TUI）——`/mode propose` 解析成功；`AgentMode::Propose` 两个映射正确；Propose 弹窗选项不含 Always。
- [ ] 3.4 Web：模式 chips 新增 `propose`；`PermissionModal` 在 pending 项 `session_rule` 以 `propose:` 开头时不渲染 "Always"。验证：vitest（T-Web）。
- [ ] 3.5 `settings.json.example` 的 `agent.permission_mode` 注释补 `propose`；`docs/SANDBOX.md` 矩阵表补 `Propose` 行。验证：文档 diff 存在。

## 4. 集成验证

- [ ] 4.1 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test -p wgenty_code policy` / `sandbox::policy` / `mode_store` / `run_loop` / `guarding_tool_port` / `handlers` 全绿；`cargo test --all` 全绿；`cd web && npm test` 全绿。验证：命令零 error。
- [ ] 4.2 手动/脚本场景：session 切 Propose → agent 调 `file_read`（直接执行）→ 调 `file_write`（弹审批，Needs you 出现 `kind == "permission"` 条目）→ 以 `always: true` 批准 → 文件写入且 `/undo` 可见 → 同参数再次 `file_write`（免问）→ 改参数 `file_write`（再次弹审批）→ 切 Normal 后同工具调用不被缓存影响（走规则路径）。验证：每步有观察记录。
- [ ] 4.3 `openspec validate unattended-permission-profile --strict` 通过；`CHANGELOG.md` 新增 `feat(permissions): add Propose mode — read-only by default, per-call approval for writes (identical retries exempt within the process)`。
