---
comet_change: unattended-permission-profile
role: technical-design (scope expansion after final review)
canonical_spec: openspec
---

# Propose 模式修复设计 — Final Review 后的范围扩展

> 背景：9 个任务完成后，整分支 final review（heavy）判 BLOCK，发现 2 Critical + 1 Important + Flag A。用户决定**扩大当前 change，一次修完**。本文档是修复设计，追加到原 Design Doc。

## F1（Critical）headless 子代理丢失 Propose — 根因与修复

### 根因
`SubagentPermissionContext::headless()` 硬编码 `effective_mode = Normal`、`root_mode = Normal`、`bridge = None`、私有空缓存。生产路径 RLM pipeline（`rlm/pipeline.rs:481,568,873`）、RunScript（`run_script.rs:176,238`）、模型 fallback（`subagent_loop.rs:1113`）都用它构造子代理权限，导致 Propose root 下这些子代理的非只读工具直接 policy Allow。

### 修复方案：注入调用方权限上下文，不再硬编码

**1. `headless()` 增加 builder 方法**（不改签名，保持向后兼容）：

```rust
impl SubagentPermissionContext {
    /// Inherit the caller's mode and shared permission handles. Without this,
    /// `headless()` defaults to Normal with no bridge — which silently drops
    /// Propose enforcement (final review Critical 1).
    pub fn with_inherited_mode(mut self, root_mode: RootPermissionMode, effective_mode: EffectiveMode) -> Self;
    pub fn with_bridge(mut self, bridge: Arc<PermissionBridge>) -> Self;
    pub fn with_session_rules(mut self, rules: Arc<RwLock<HashSet<String>>>) -> Self;
    pub fn with_propose_cache(mut self, cache: Arc<ProposeApprovalCache>) -> Self;
}
```

**2. 工具结构体加共享句柄字段 + 注入**（仿 `TaskTool::with_propose_cache` 模式）：
- `RlmDelegateTool`、`RunScriptTool` 增加 `permission_bridge: Option<Arc<PermissionBridge>>`、`session_rules: Option<Arc<RwLock<HashSet<String>>>>`、`propose_cache: Option<Arc<ProposeApprovalCache>>` 字段 + builder。
- `DaemonState::new` 在 `state.rs:1509`（rlm_tool）、`:1522`（run_script_tool）处链式注入 daemon 的 bridge / shared_session_rules / propose_cache（与 `task_tool` 同一组变量）。

**3. 调用点穿透**：
- `run_rlm_pipeline` 增加参数 `permission_seed: SubagentPermissionSeed`，其中 `SubagentPermissionSeed { root_mode, effective_mode, bridge: Option<Arc<..>>, session_rules: Option<..>, propose_cache: Option<..> }`（新类型，放 `src/teams/guarding_tool_port.rs`）。
- `RlmDelegateTool::execute_with_context` 从 `ToolContext` 取 `effective_mode`，从 `self` 取 bridge/rules/cache，构造 seed 传入 pipeline。`root_mode` 从 `self.permission_modes`/resolver 取（`RlmDelegateTool` 已有 `session_settings_resolver`，需补 `permission_entry_for_session` 之类的解析——复用 `TaskTool` 的 `permission_entry_for_session` 模式；若该工具没有，则从 `DaemonState` 注入一个 resolver 回调）。
- pipeline 内三处 `SubagentPermissionContext::headless(...)` 改为 `headless(...).with_inherited_mode(seed.root_mode, seed.effective_mode)` + 条件 `.with_bridge(...)` / `.with_session_rules(...)` / `.with_propose_cache(...)`。
- RunScript 同样处理（两处调用点）。

**4. 模型 fallback（`subagent_loop.rs:1113`）**：`SubagentSynthesis` 无权限字段。给它加 `permission_seed: Option<SubagentPermissionSeed>` 字段，在 `run_subagent_loop_with_permissions` 内构造 `SubagentSynthesis` 时从该函数的 `permission: SubagentPermissionContext` 参数提取 seed（该函数已有完整权限上下文）。`redispatch_child` 里的 `headless(...)` 同样改为继承 seed。

**5. fail-closed 语义**：当 `effective_mode == Propose` 且 `bridge == None`（无法提供人工桥）时，非只读工具必须 deny（不是放行、不是降级 Normal）。`GuardingToolPort::resolve_ask` 现有逻辑已满足：Propose 下 `auto_approves=false`，无 bridge → `approval_unavailable` deny。所以只要 mode 正确传递，无桥时自然 fail-closed。

### 验收
- Propose root → RLM delegate → 子代理调 `file_write` → bridge 出现 pending（不再直接 Allow）。
- Propose root → RunScript task() → 同上。
- Propose root → 模型 fallback 子代理 → 同上。
- Propose root → RLM 子代理调 `memory_add`（policy 白名单非只读工具）→ 必须 Ask（不能 Allow）。
- root 批准 `file_write(path=X)` 后，RLM 子代理同参数调用命中共享 cache 免问。
- 非 Propose：行为逐字节不变。

## F2（Critical）遗留 `/tools/execute` 的 AllowOnce 闭环 — 根因与修复

### 根因
TUI client-side loop 的 AllowOnce = `POST /tools/approve(rule)` + 重试 `/tools/execute`。`approve_tool` 现在对 `propose:` 规则返回 400，闭环断裂。

### 修复方案：propose 专用一次性批准端点

**不改 `approve_tool` 对 `propose:` 的 400 拒绝**（那是防规则沉淀的正确防线）。新增：

```
POST /api/v1/tools/approve-propose
  body: { "session_rule": "propose:file_write:abcd", "session_id": "...", "arguments": {...} }
```

- 服务端：校验 `is_propose_rule(session_rule)`；用 `propose_cache_key(tool_from_rule, arguments)` 重建 key 并 `cache.insert(key, session_id)`；返回 `{ "success": true }`。
- 问题：`propose:` 规则里的 digest 是 `cache_key` 的 SHA-256 前 16 hex，无法反推完整 key；但客户端持有原始 `arguments`（TUI 的 `req.arguments`），所以端点要求客户端回传 `arguments`，服务端用 `propose_cache_key(tool_name, arguments)` 重算——**必须校验重算出的 digest 前缀与 `session_rule` 中的短 digest 一致**，防止客户端拿一个 propose 规则批准任意参数。
- `tool_name` 从 `session_rule` 解析（`propose:{tool}:{digest}` 格式）。

**TUI 客户端改动**（`src/tui/agent/adapters.rs:504-537`）：
- AllowOnce 分支：若 `is_propose_rule(&perm.session_rule)`，调 `client.approve_propose(session_rule, session_id, arguments)` 而非 `approve_tool`；随后重试 `/tools/execute`（此时 cache_hit → gate Bypass → policy → cache 短路放行）。**不再调 `unapprove_tool`**（propose 批准不是规则，无需撤销）。
- AlwaysAllow 分支：Propose 下 TUI 权限面板已隐藏 Always（Task 7），此分支对 propose 规则不可达；保留 approve_tool 路径用于非 propose 规则。

**客户端 API**（`src/tui/client/daemon_client.rs` 或 `src/api/client`）：加 `approve_propose(...)` 方法。

### 验收
- client_side_loop=true + Propose → file_write → permission_required(propose:...) → 按 y → approve-propose 200 → 重试成功、文件写入。
- 篡改 arguments 后重算 digest 不匹配 → 400。
- 非 propose 规则走 approve-propose → 400。

## F3（Important）CLI headless `RegistryToolPort` 无 gate

`src/cli/headless_runtime.rs:137-212,471-476`。CLI 装配只注入 Yolo/默认 Normal，当前无法进入 Propose。**最小修复**：在 `RegistryToolPort::execute` 加与 RootToolPort 相同的 gate（它已有 `self.effective_mode`）；cache 用 CLI 本地新建的 `ProposeApprovalCache`（CLI 单进程一次性运行，进程级语义天然满足），无 bridge 时 Propose 非只读 → deny（fail-closed）。

### 验收
- `RegistryToolPort.with_effective_mode(Propose)` → 非只读工具 deny/Ask（不静默执行）；只读工具直跑。

## F4（Flag A）缓存 key 跨项目/跨会话复用

**key 加 root session scope**：`cache_key` 签名改为 `cache_key(scope: &ProposeScope, tool_name, args)`，`ProposeScope { root_session_id: String, session_root: PathBuf }`。
- `RootToolPort`：`scope = { session_id: self.session_id, session_root: self.root }`。
- `GuardingToolPort`：`scope = { session_id: <root session>, session_root: self.workdir }`。root session id 需从 `SubagentPermissionContext` 传入——加字段 `root_session_id: String`（`TaskTool::build_permission_context` 已有 `session_id` 参数，填入）。
- `contains`/`insert` 的 key 计算都带 scope；同 root session 的 root + 子代理共享（`root_session_id` 一致），跨 session/跨项目隔离。
- `session_root` 用 canonical 路径（`ToolPermissionPolicy::new` 已做 `canonical_or_original`，复用）。

**改动面**：`propose.rs` 的 `cache_key` + 两个 port + `execute_tool` handler + `approve-propose` 端点。`ProposeApprovalCache` 结构不变（key 仍是 String）。

### 验收
- 项目 A 批准 `{"path":"notes.txt"}` → 项目 B 同参数不命中（重新 Ask）。
- 同 root session 切换 worktree：root_session_id 相同但 session_root 不同 → 不命中（保守，fail-safe）。

## F5（附带）其他合并前项

- `default_fail_mode` 显式列臂 `Plan | Normal | AcceptEdits | Propose`（sandbox/policy.rs）。
- `retain_session` 接线到 session 删除 handler（`handlers/sessions.rs:222`）与 stale cleanup（`state.rs:2345`）。
- spec 补测：Needs You `kind == permission` 端到端断言；`grep` 只读直跑；`fail_mode_by_mode[propose]` 覆盖；离开 Propose 后缓存被忽略（Normal 下命中缓存也走正常规则路径）。
- Web `PermissionModal` 的 "Approvals are global" 文案在 Propose 分支改为"仅相同参数的调用"（与 Task 8 的隐藏 Always 同文件）。

## 新增任务（追加到 plan / openspec tasks.md §5）

- T10: `SubagentPermissionContext` builder + `SubagentPermissionSeed` 类型 + RLM/RunScript 工具注入与穿透（F1 第 1-4 步）
- T11: RunScript `exec` 裸命令改走带权限的工具路径（F1 收尾；若范围过大可降级为"Propose 下禁用裸 exec 并报错"）
- T12: `/tools/approve-propose` 端点 + TUI 客户端接线（F2）
- T13: CLI headless `RegistryToolPort` gate（F3）
- T14: 缓存 key 加 session scope（F4）+ A/B 跨项目回归测试
- T15: F5 附带项 + spec 补测 + 全量验证 + 4.2 手动场景

## 不做（明确排除）
- 不重构 RLM/RunScript 的整体架构。
- 不改 `validate_tool_call` / `validate_tool_call_shared` 签名。
- 不为每种工具做参数级路径规范化（F4 用 session scope 而非绝对路径，理由：统一性）。
