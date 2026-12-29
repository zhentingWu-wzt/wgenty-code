# Task 14 报告：Propose 缓存 key 加 session scope（F4 / Flag A）

日期：2026-12-28

分支：`feature/20261228/unattended-permission-profile`
基线 HEAD：`fed33bf6`

## 背景与问题

原 `ProposeApprovalCache` 的 key 是 `{tool}:{sha256(canonical args)}`。不同 session、不同项目执行相同工具和相同参数时会生成同一个 key；`contains()` 只查 key，不区分写入条目的 session。因此 A 项目批准的 `file_write {"path":"notes.txt","content":"x"}` 可能被 B 项目复用。

## Scope 设计

在 `src/permissions/propose.rs` 新增：

```rust
pub struct ProposeScope {
    pub root_session_id: String,
    pub session_root: PathBuf,
}

pub fn cache_key_scoped(
    scope: &ProposeScope,
    tool_name: &str,
    args: &serde_json::Value,
) -> String
```

- `ProposeScope::new` 对 `session_root` 使用 `canonicalize()`，失败时保留原路径，采用 `ToolPermissionPolicy` 的 canonical-or-original 模式。
- scoped key 的 digest 输入为 root session id、session root 和 canonical args。session/root 均带长度前缀，避免简单拼接歧义。
- 对外格式仍为 `{tool}:{digest}`；synthetic rule 仍为 `propose:{tool}:{digest 前 16 hex}`，因此既有 rule 识别、FIFO、pending request registry 和一次性批准机制保持不变。
- 保留旧 `cache_key(tool, args)` 及 `propose_cache_key` 别名，仅供没有 session/approval bridge 的 CLI headless 路径使用；CLI 的私有缓存及 fail-closed 行为不变。daemon 和 subagent 已全部迁移到 scoped key。

## root_session_id 如何传给 subagent

- `SubagentPermissionContext` 新增 `root_session_id: String` 与 `session_root: PathBuf`。`GuardingToolPort` 构造 scope 时优先取实际 `workdir`，否则取 context 的 session root；不会修改既有 policy root，因此非 Propose 权限行为不受影响。
- `TaskTool::build_permission_context` 将受信任的调用方 `session_id` 作为 root session id，而不是子 agent 的 `agent_id`。
- `SubagentPermissionSeed` 新增 `root_session_id: Option<String>`；RLM、RunScript seed 路径从 `ToolContext.agent.session_id` 填入，`permission_seed()` 在后代及 model fallback 中继续传播。
- `headless` 默认 root session id 为 agent id；`headless_with_seed` 在 seed 未提供 root 时保留该默认值。
- root 与其 subagent 因此共享 scope；不同 root session 即使 agent id、参数或工作区相同也不会复用批准。
- scope 类型位于 `permissions::propose`，`teams/` 未引入任何 `daemon/` 依赖。

## 调用链与签名变化

- `RootToolPort`：scope 为 `{root_session_id: self.session_id, session_root: self.root}`；execute gate、普通 Ask 的 cache 短路、pending request key 注册、Propose permission request 均使用 scoped key。
- `GuardingToolPort`：同样覆盖 execute gate、resolve_ask、pending request 注册和 synthetic permission request。
- `execute_tool` handler：scope 为 `{session_id, effective_session_root}`，覆盖两个 cache 查询及 Propose request。
- `approve_propose_tool`：新增调用 `state.effective_session_root(session_id)`，按同一 scope 重算 digest；`propose_rule_matches` 验证通过后才插入 scoped key。
- `propose_permission_request(scope, tool_name, args)`、`propose_rule_matches(scope, rule, tool_name, args)` 新增 scope 参数；所有调用点及测试已同步。
- 未修改 `validate_tool_call` / `validate_tool_call_shared` 签名，未新增 `_ =>` 通配分支，未改变非 Propose 工具执行路径。

## TDD：RED → GREEN

### RED

先在旧实现上添加 `propose_cache_does_not_reuse_approval_across_projects`，明确让 A/B 使用不同 session/root，运行：

```text
cargo test -p wgenty_code --lib permissions::propose::tests::propose_cache_does_not_reuse_approval_across_projects -- --exact --nocapture
```

结果：1 failed。断言 `project B must not reuse project A's approval` 失败，证明旧的 args-only key 会让 B 命中 A 的批准。

### GREEN

实现 scoped key 并贯通调用链后：

- `propose_cache_does_not_reuse_approval_across_projects`：A 批准、B 不命中且 `propose_gate == ForceAsk`，即重新请求批准。
- `propose_cache_does_not_reuse_approval_across_session_roots`：同一 root session 切换到不同 worktree 不命中并 ForceAsk；原 root 的同参数重试仍 Bypass。
- `propose_cache_does_not_reuse_approval_across_root_sessions`：同项目、不同 root session 不命中。
- `approve_propose_does_not_leak_across_projects`：真实 HTTP 流程中，A 的 `/tools/execute` 返回 Propose ask，`/tools/approve-propose` 成功后，B 在不同有效 root 上执行字节相同请求仍返回 `permission_required`；两个项目均未发生未经批准的 `notes.txt` 写入。

## 验证

| 命令 | 结果 |
| --- | --- |
| `cargo test -p wgenty_code propose_` | 通过：37 passed，0 failed（lib；其他 target 无匹配测试） |
| `cargo test -p wgenty_code handlers::` | 通过：110 passed，0 failed（lib；其他 target 无匹配测试） |
| `cargo clippy -p wgenty_code --all-targets -- -D warnings` | 通过，零警告 |
| `cargo test -p wgenty_code --lib -- --test-threads=1` | 通过：2741 项测试，退出码 0 |
| `cargo fmt --all` / `git diff --check` | 已格式化，diff 检查通过 |

## 顾虑与边界

- scoped key 有意使升级前进程内的旧 key 不再命中；缓存本就只存在于进程内、不持久化，因此影响仅为已有批准可能需要重新询问，不会错误执行。
- CLI headless 没有 session 生命周期与批准写入口，按任务允许保留旧 key；它仍会确定性拒绝 Propose 非只读工具。
- 测试开始前已存在的未跟踪目录 `.wgenty-code/sdd-archive/` 未修改、未纳入提交。
- 无已知功能性遗留问题。
