# Design

## Context

见 proposal.md「Why」。与实现直接相关的现状：

- **三层模式表示**：`RootPermissionMode { Normal, AcceptEdits, Yolo }`（配置层，`src/config/agent.rs:143`）→ `EffectiveMode { Plan, Normal, AcceptEdits, Yolo }`（运行时，`src/sandbox/policy.rs:14`，`Plan` 仅由 TUI 显式给出）→ `ModeKey { Plan, Normal, AcceptEdits, Yolo }`（sandbox 矩阵键，`src/config/sandbox_settings.rs:13`）。`EffectiveMode::as_mode_key` 做映射。
- **审批放行逻辑**：`ToolPermissionPolicy::validate_tool_call`（`src/permissions/policy.rs:38`）——只读工具直接走路径校验；`requires_confirmation()` 的工具查 `session_rules` 含 `tool:<name>` 则 Allow 否则 Ask；写/执行类工具各自校验后可能返回 Ask。`RootToolPort::resolve_ask`（`run_loop.rs`）根据 `RootPermissionMode::auto_approves(tool)`（`agent.rs:155`）、session mode 决定自动通过还是走 bridge。
- **穷举 match 分布**：`EffectiveMode::` 在 15+ 文件出现，`daemon/handlers/tests.rs`（21）、`sandbox/policy.rs`（16）、`tools/execution/background.rs`（15）、`permissions/mode_store.rs`（15）、`context/memory_session.rs`（12）、`tools/mod.rs`（11）等。大部分是 `_ =>` 兜底，少数是穷举。
- **Plan 不持久化**：`session-scoped-model-mode` 规定 Plan 只在 TUI 本地态。
- **checkpoint**：`maybe_capture_pre_edit`（`tools/mod.rs:885`）在 `Plan` 下跳过，其他模式执行。

## Goals / Non-Goals

**Goals:**
- `Propose` 的语义只有一句话：只读直跑，非只读必问，一次批准只管一次。
- 三层表示都认识 `Propose`，可配置、可持久化、可广播。
- 不改现有四档的任何行为。

**Non-Goals:**
- 不做"按工具类别放行"的细粒度 profile（如允许 `git status` 但不允许 `git commit`）——`is_read_only()` 已是工具粒度，本 change 不引入参数级判断。
- 不改 `PermissionBridge` 超时默认值。
- 不改 TUI `/mode` 的 UI 布局，只在选项列表加一项。

## Decisions

### D1. `Propose` 的强制 Ask 放在 `ToolPermissionPolicy::validate_tool_call` 入口，而非 `RootToolPort::resolve_ask`

**选择**：`validate_tool_call` 增加参数 `effective_mode: EffectiveMode`（或从 `ToolContext` 取）。当 `effective_mode == Propose && !tool.is_read_only()` 时，**跳过** session_rules / project 规则查询，直接构造 `PolicyDecision::Ask(PermissionRequest { tool_name, reason: "propose mode: non-read-only tool requires approval", session_rule: format!("tool:{tool_name}") })` 返回。`resolve_ask` 处 `Propose` 的 `auto_approves` 恒 false → 必走 bridge。

**理由**：policy 是所有工具调用的唯一入口（root 与 subagent 共享 `validate_tool_call_shared`），在这里拦截可同时覆盖 root、subagent、`delegate` 流水线；且不会让人批准后的 `session_rule` 被后续调用命中（因为我们根本不查规则）。批准后 `resolve_ask` 的"Always"选项在 `Propose` 下 SHALL 被禁用或降级为"仅此一次"（D3）。

**备选**：*在 `resolve_ask` 里把 `auto_approves` 置 false 并清空 session_rules 快照*。否决：需要改 `resolve_ask` 的规则读取逻辑，且 subagent 的 `PermissionBridge` 路径不一定经过 `resolve_ask`。

### D2. `session_rule` 字段仍然填充，但 `Propose` 下 `resolve_ask` 不提供 "Always"

**选择**：`PermissionRequest.session_rule` 保持 `tool:<name>` 格式（前端与 bridge 载荷不变）；`resolve_ask`/权限弹窗根据 `effective_mode == Propose` 隐藏/禁用 "Always"（或 TUI 侧把 "Always" 映射为 "Allow once" 并提示）。服务端兜底：`Propose` 下即使收到 `always == true` 的 resolve，也不写入 session_rules。

**理由**：spec 要求批准不沉淀；服务端兜底比依赖前端隐藏更可靠。

### D3. 三层枚举新增变体，穷举 match 由编译器驱动逐一审查

**选择**：`RootPermissionMode::Propose`（`auto_approves → false`）、`EffectiveMode::Propose`（`as_mode_key → ModeKey::Propose`、`as_str → "propose"`）、`ModeKey::Propose`。`from_root_permission_mode` 增加 `Propose → Propose`。编译失败处逐一处理：sandbox 矩阵默认 = Normal；`mode_store.rs` 的字符串解析接受 `"propose"`；`memory_session.rs` 的序列化兼容旧值；`background.rs`/`session_manager.rs`/`run_shell_command.rs` 的 mode 分支按 Normal 处理；TUI `types.rs` 增加 `AgentMode::Propose` 或复用现有 root-mode 列表。

**理由**：AGENTS.md 要求安全敏感变更审慎——用编译器找全所有分支，而不是 `_ =>` 掩盖。

### D4. `Propose` 可持久化（与 Plan 不同）

**选择**：`session-scoped-model-mode` 的"Plan 不持久化"逻辑只针对 `Plan`；`Propose` 走 root 模式的正常持久化路径。`mode_store.rs` 保存/恢复字符串 `"propose"`。

**理由**：自动化 run 的 session 重启后必须仍是 Propose，否则无人值守保证失效。

### D5. Checkpoint 在 Propose 下执行

`maybe_capture_pre_edit` 的 `Plan` 跳过分支不包含 `Propose`——人批准后的写需要 checkpoint 以支持 `/undo`。无需改代码，加测试锁定。

## Risks / Trade-offs

- [穷举 match 改动面大（15+ 文件）] → 全部由 `cargo check` 暴露；每处改动在 PR 中列出并标注"按 Normal 处理"的理由；`daemon/handlers/tests.rs` 的 21 处多为测试构造，补 `Propose` 变体的测试用例。
- [`Propose` 下每个写操作都弹窗，交互场景体验差] → 这是模式的设计意图；TUI `/mode` 描述文案写明"每次写操作都需要确认"；用户可随时切回。
- [前端 "Always" 按钮未隐藏导致用户困惑] → 服务端兜底忽略 `always`，前端在 tasks 中同步隐藏；两处都做。
- [sandbox 元数据 `permission_mode` 新值 `"propose"` 可能被旧客户端当作未知] → 客户端对未知 mode 字符串已有兜底展示（确认于 `web/src` 的 mode 解析）；文档记录。
- [`validate_tool_call` 签名变更影响调用方] → 该函数有 3 处调用（`validate_tool_call_shared` 与测试）；用 `cargo check` 定位。

## Migration Plan

- 配置新增合法值 `propose`，旧配置不受影响；`integrations.sandbox.levels.propose` 可选。
- 回滚：枚举变体移除会破坏已保存的 `propose` 会话——回滚版本需把 `propose` 解析为 `normal`（`mode_store` 反序列化 `unknown → Normal` 的兜底已存在则复用）。

## Open Questions

- 无。
