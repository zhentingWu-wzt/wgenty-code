# Design

> Confirmed design: `docs/superpowers/specs/2026-12-28-unattended-permission-profile-design.md`
> (brainstorm 2026-12-28). This OpenSpec artifact is kept in sync with it.
> Where the pre-brainstorm draft differed (gate location, `session_rule`
> shape, "Always" cut location, one-shot vs idempotent), the decision below
> reflects the confirmed choice; the divergence table lives in the design
> doc §9.

## Context

见 proposal.md「Why」。与实现直接相关的现状：

- **三层模式表示**：`RootPermissionMode { Normal, AcceptEdits, Yolo }`（配置层，`src/config/agent.rs:143`，`auto_approves` :155 穷举）→ `EffectiveMode { Plan, Normal, AcceptEdits, Yolo }`（运行时，`src/sandbox/policy.rs:14`，`Plan` 仅由 TUI 显式给出）→ `ModeKey { Plan, Normal, AcceptEdits, Yolo }`（sandbox 设置键，`src/config/sandbox_settings.rs:13`）。`EffectiveMode::as_mode_key` 做映射。
- **审批放行逻辑**：`ToolPermissionPolicy::validate_tool_call`（`src/permissions/policy.rs:37`）只收 `(tool, tool_name, args, session_rules)`，**不感知 mode**；只读工具直接走路径校验；`requires_confirmation()` 的工具查 `session_rules` 含 `tool:<name>` 则 Allow 否则 Ask；写/执行类工具各自校验后可能返回 Ask。`validate_tool_call_shared`（`src/tools/executor.rs:23`）是两个 port 共用的唯一包装。
- **两个 ToolPort 调用点在调 policy 之前都已持有 mode**：`RootToolPort::execute`（`run_loop.rs:867`）先 `session_permission_entry()`（session 覆盖 > project store > 默认）；`GuardingToolPort::execute`（`src/teams/guarding_tool_port.rs:284`）用 `SubagentPermissionContext.effective_mode`。
- **`RootToolPort::resolve_ask`**（`run_loop.rs:764`）：`decide_ask(rule_approved, mode_auto)` 短路；批准后**无条件** `session_rules.insert(perm.session_rule)`（:836-841）。**子代理 `resolve_ask`**（`guarding_tool_port.rs:154`）：rules → `root_mode.auto_approves` → `ask_strategy` → bridge（带超时）。
- **"Always" 只在 handler 落地**：`POST /api/v1/tools/resolve-permission`（`src/daemon/handlers/permissions.rs:31`）是 root 与 subagent 两个 port 的唯一 resolve 路径；:44 `if approved && always { approve_rule(session_rule) }` 无条件写规则。bridge 只回传 `bool`，`resolve_ask` 拿不到 `always`。
- **`session_rules` 实际是 daemon 全局**（`DaemonState::tool_executor.session_rules_handle()`，`executor.rs:190`），跨 session/subagent 共享，名字是历史遗留。
- **穷举 match 分布**：非测试代码中的穷举 `match` 只有 `sandbox/policy.rs`（`as_mode_key`/`as_str`/`from_root_permission_mode`/`default_level`）、`config/agent.rs::auto_approves`、`tui/app/types.rs`（`color`/`next`/`to_root_permission_mode`/`to_effective_mode`）；`cli/args.rs:1155` 的固定数组需补一行；其余 24 个引用 `EffectiveMode::` 的文件均为构造或 `_ =>` 兜底。
- **Plan 不持久化**：`session-scoped-model-mode` 规定 Plan 只在 TUI 本地态；归一化检查都是 `== Plan` 比较（`mode_store.rs:52/204`、`memory_session.rs:297/441`）。
- **checkpoint**：`maybe_capture_pre_edit`（`tools/mod.rs:885`）在 `Plan` 下跳过，其他模式执行。
- **Needs You inbox** 已把每次 bridge ask 记为 `NeedsYouKind::Permission`（`permission_bridge.rs:351`），迟到答案走 resolve handler 的 `Unknown` 分支。

## Goals / Non-Goals

**Goals:**
- `Propose` 的语义：只读直跑，非只读必问，无视 session 规则 / project 规则 / `auto_approves`。
- 人的批准作用于该次调用及**同进程内字节级相同的重试**；绝不沉淀为规则、绝不来自 "Always"、绝不在重启后保留。
- 三层表示都认识 `Propose`，可配置、可持久化、可广播。
- 不改现有四档的任何行为。

**Non-Goals:**
- 不做参数级规则（"允许 `git status` 但不允许 `git commit`" 作为规则）——`is_read_only()` 是唯一分类器，幂等缓存是精确调用级而非规则。
- 不改 `PermissionBridge` 超时默认值。
- 不改 TUI `/mode` 的 UI 布局，只在选项列表加一项。

## Decisions

### D1. 强制 Ask 的 gate 放在两个 `ToolPort::execute` 调用点，policy 校验之前（方案 B）

**选择**：新增共用 `propose_gate(mode, tool) -> ProposeDecision::{Bypass, ForceAsk}` 与 `propose_permission_request(tool_name, args)`（放在 `src/permissions/policy.rs`，两个 port 共用）。判断顺序 mode → `is_read_only()`。`RootToolPort::execute` 与 `GuardingToolPort::execute` 在调用 `validate_tool_call_shared` **之前**先过 gate：`Bypass` 走原管线不变；`ForceAsk` 跳过 policy，直接 `resolve_ask(propose_permission_request(...))`。`PermissionRequest.session_rule` 使用合成键 `propose:{tool}:{sha256 前缀}`（**不是** `tool:<name>`），使 Propose 请求端到端可识别（Needs You inbox、trace 事件、handler 的 `always` 分支、客户端），且永远不会与真实规则匹配。`resolve_ask` 处 `Propose` 的 `auto_approves` 恒 false → 必走 bridge 或命中幂等缓存（D6）。

**理由**：两个调用点在调 policy 之前都已持有 `effective_mode`，gate 只是一个无状态 `match`；不改 `validate_tool_call` / `validate_tool_call_shared` 签名（7 处测试调用方不动），subagent port 自带的 policy 实例无需感知 mode。

**备选**：*在 `validate_tool_call` 入口拦截（原草案 D1）*。否决：需穿透 mode 参数、改动面大。*在 `resolve_ask` 清空规则快照*。否决：太晚，Propose 必须在 policy 之前就绕开规则与路径校验的 Ask 分支。

### D2. "Always" 切断放在 resolve handler；`resolve_ask` 加兜底

**选择**：`POST /tools/resolve-permission`（`handlers/permissions.rs:31`）在 resolve 前读 pending approval；若 `session_rule` 以 `propose:` 开头且 `approved`：**忽略 `body.always`**、不调用 `approve_rule`，改为写入幂等缓存（D6）；其余路径逐字节不变。服务端兜底：`RootToolPort::resolve_ask` 批准后的无条件 `session_rules.insert` 对 `propose:` 前缀跳过。TUI/Web 对 `propose:` 前缀的 pending 项隐藏/禁用 "Always"（pending 列表与 `PermissionRequired` SSE 事件已携带 `session_rule`，无需扩载荷）。

**理由**：`always` 只在 handler 落地，`resolve_ask` 根本拿不到它；切断点放在真正生效处比依赖前端隐藏更可靠。

### D3. 三层枚举新增变体，穷举 match 由编译器驱动逐一审查

**选择**：`RootPermissionMode::Propose`（`auto_approves → false`）、`EffectiveMode::Propose`（`as_mode_key → ModeKey::Propose`、`as_str → "propose"`、`from_root_permission_mode` 映射）、`ModeKey::Propose`。编译失败处逐一处理：sandbox 矩阵默认 = Standard/HardFail（与 Normal 同，可经 `integrations.sandbox.defaults_by_mode.propose` / `fail_mode_by_mode.propose` 覆盖——真实字段名不是 `levels`）；`tui/app/types.rs` 新增 `AgentMode::Propose`，`next()` 环为 Normal → PlanMode → Propose → AcceptEdits → Yolo；`cli/args.rs:1155` 的 `sandbox status` 数组补一行；`cli/headless_runtime.rs:169` 的 `!= Yolo` guardian 分支不变（Propose 与 Normal 一样保留 guardian）。

**理由**：AGENTS.md 要求安全敏感变更审慎——用编译器找全所有分支，而不是 `_ =>` 掩盖。实际穷举点只有三处，其余为构造/兜底。

### D4. `Propose` 可持久化（与 Plan 不同）

**选择**：`session-scoped-model-mode` 的"Plan 不持久化"逻辑只针对 `Plan`；`Propose` 走 root 模式的正常持久化路径。`mode_store.rs` 保存/恢复字符串 `"propose"`。

**理由**：自动化 run 的 session 重启后必须仍是 Propose，否则无人值守保证失效。现有归一化检查都是 `== Plan` 比较，`Propose` 自然 round-trip，**无需改代码**，仅加测试锁定。

### D5. Checkpoint 在 Propose 下执行

`maybe_capture_pre_edit` 的 `Plan` 跳过分支不包含 `Propose`——人批准后的写需要 checkpoint 以支持 `/undo`。无需改代码，加测试锁定。

### D6. 幂等批准缓存 `ProposeApprovalCache`（内存态、进程级、同参数命中）

**选择**：`key = (tool_name, SHA-256(canonical_json(args)))`。`serde_json` 本 crate 未启用 `preserve_order`，`Value::Object` 为 `BTreeMap`，`to_string()` 即 canonical——单测锁定该假设（`{"b":1,"a":2}` 与 `{"a":2,"b":1}` 同 key）。缓存仅内存态（daemon 重启清空），挂在 `DaemonState` 上、与 `session_rules` 同模式以 `Arc` 共享给 root 与 subagent；条目带 session/agent 标签以便 `retain_session` 清理（挂到现有 30s 周期任务的 session 清理路径），并设 FIFO 上限（4096）。**命中判断在 gate 内**：`ForceAsk` 在缓存命中时降级为 `Bypass`，随后 `resolve_ask` 对缓存命中短路（与现有 `rule_approved` 短路同位置）——因此幂等命中与首次批准走**完全相同**的执行路径（policy、guardian、hooks、`maybe_capture_pre_edit` 一个不少）。写入只发生在人批准时（D2 handler），拒绝/超时不写。gate 抛出 Ask 时登记 `request_id → cache_key` 侧表供 handler 查键（不扩大 HTTP 载荷），resolve 后移除。

**理由**：模型最常见的重试是瞬时错误后的**同参数**重发（如 `file_edit` 的写入竞争）；对字节级相同的调用再问一次只增加人的负担不增加安全——人已经看过完全相同的调用。参数有任何变化（包括 `old_content`）即新 key、再次询问，安全方向正确。

**备选**：*严格逐次（原 spec 措辞）*。否决：见上；用户在 brainstorm 中明确选择幂等。

### D7. 模式切换与广播

`POST /api/v1/permission-mode`（`handlers/permissions.rs:195`）已从 body 反序列化 `RootPermissionMode` 并经 `from_root_permission_mode` 派生 `effective_mode`，两者自动获得 `propose`；`ModeChanged` 全局事件载荷即 serde 值 `"propose"`。无需改 handler，仅加测试断言载荷。切出 Propose 不清缓存（gate 先查 mode，条目在非 Propose 下不会被查询），session 切走/删除时触发 `retain_session` 清理。

## Risks / Trade-offs

- [Gate 在调用点而非 policy 内 → 新 ToolPort 可能忘记] → T-Gate 同时驱动两个现有 port；`ToolPort` trait 文档指明 `propose_gate` 为必经步骤。若出现第三个 port 再考虑下沉到 policy。
- [幂等缓存是对"一次批准只管一次"的放宽] → 限定字节级相同调用、进程生命周期、人已明确批准；spec 措辞已同步。
- [`session_rules` 实际是 daemon 全局而非 per-session，缓存沿用同一模式] → 可接受：条目按精确参数键控且只在 Propose 下被查询；per-session 隔离可作为后续对两者的统一改进。
- [回滚到无 `Propose` 的旧二进制：持久化文件含 `"propose"` 会解析失败] → 旧 `mode_store` 视为 corrupt 并 "starting fresh"（全部回 Normal），方向安全；记入 CHANGELOG。
- [`Propose` 下每个写操作都弹窗，交互场景体验差] → 这是模式的设计意图；TUI `/mode` 描述文案写明"每次写操作都需要确认"；用户可随时切回。
- [前端 "Always" 按钮未隐藏导致用户困惑] → 服务端在 handler 忽略 `always`，前端在 tasks 中同步隐藏；两处都做。
- [sandbox 元数据 `permission_mode` 新值 `"propose"` 可能被旧客户端当作未知] → 客户端对未知 mode 字符串已有兜底展示；文档记录。
- [`validate_tool_call` 签名不变，无调用方影响] → 本方案不改 policy 签名。

## Migration Plan

- 配置新增合法值 `propose`，旧配置不受影响；`integrations.sandbox.defaults_by_mode.propose` / `fail_mode_by_mode.propose` 可选；`sandbox status` 输出多一行。
- 回滚：枚举变体移除后，含 `"propose"` 的 `permission-modes.json` / session 文件在旧二进制下解析失败——`mode_store` 记录 "corrupt … starting fresh"（全部回 Normal），session 记录被跳过；方向安全（更严格、绝不自动放行），记入 CHANGELOG。

## Open Questions

- 无。
