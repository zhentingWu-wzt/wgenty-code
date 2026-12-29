# Task 15 报告：附带项、spec 补测与全量验证（F5）

日期：2026-12-29

分支：`feature/20261228/unattended-permission-profile`
基线 HEAD：`38adfae8`

## 范围

完成 `unattended-permission-profile` 最后的生产附带项、四项 spec-coverage 补测及全量验证。未修改 `openspec/changes/unattended-permission-profile/tasks.md` 的勾选状态，未给 `teams/` 增加 `daemon/` 依赖，未新增 `_ =>` 通配分支。

## 生产附带项

### 1. `default_fail_mode` 显式模式分支

文件：`src/sandbox/policy.rs`

将默认 fail mode 的 `_ => FailMode::HardFail` 改为显式枚举 `Plan | Normal | AcceptEdits | Propose => HardFail`，保留 `Yolo => DegradeWithMark`。未来增加 `EffectiveMode` 变体时，编译器会要求明确决定失败策略，而不会静默继承 HardFail。现有模式行为不变。

### 2. Propose 批准缓存生命周期清理

- `src/daemon/handlers/sessions.rs`：`delete_session` 在 session 删除成功后调用 `state.propose_cache.retain_session(&id)`，仅清理该 root session 的批准。
- `src/daemon/state.rs`：`cleanup_stale_subagent_sessions` 对每个过期 session 调用 `self.propose_cache.retain_session(sid)`；活跃 session 的批准保留。
- 两项都直接使用已有 root session id，不引入新的缓存所有权或持久化行为。

### 3. Web PermissionModal 文案

文件：`web/src/features/permissions/PermissionModal.tsx`

`isProposeRule(rule)` 为真时显示：`Propose mode: approval applies only to this exact call (same arguments) in this session.`；非 Propose 保留原有全局批准说明。Always allow 按钮的既有 Propose 隐藏逻辑不变。

## 四项 spec-gap 测试

| 覆盖项 | 测试及位置 | 验证行为 |
| --- | --- | --- |
| Needs You inbox | `propose_bridge_ask_creates_needs_you_permission_entry`，`src/daemon/run_loop.rs:8285` | 真实 Propose `RootToolPort` 经带 `NeedsYouStore` sink 的 `PermissionBridge` 提升 Ask；pending entry 可通过 request id 查询，`kind == NeedsYouKind::Permission`（serde 为 `permission`），且归属正确 session。 |
| `grep` 只读直跑 | `propose_root_port_grep_runs_without_ask`，`src/daemon/run_loop.rs:8263` | Propose 下真实 `grep` 搜索返回成功且包含预期结果，bridge 没有 pending Ask。 |
| Propose fail-mode override | `resolve_propose_fail_mode_override`，`src/sandbox/policy.rs:379` | `fail_mode_by_mode[Propose] = DegradeWithMark` 解析为 `FailMode::DegradeWithMark`，来源为 `SettingsOverride`。 |
| 离开 Propose 忽略缓存 | `normal_mode_does_not_use_cached_propose_approval`，`src/daemon/handlers/tests.rs:6382` | 通过真实 HTTP `/permission-mode`、`/tools/execute`、`/tools/approve-propose` 先批准 Propose 调用，再切到 Normal；同参数写入返回普通 policy `permission_required` 而非 Propose rule，执行不成功，同时缓存仍存在以证明是模式门控忽略而非测试意外清缓存。 |

不同 root session 不复用旧批准仍由既有 `propose_cache_does_not_reuse_approval_across_root_sessions`（`src/permissions/propose.rs:394`）及项目隔离测试覆盖。

四项测试均针对真实实现通过，没有发现需要报告的 spec 行为缺口，也未为通过测试而放宽断言。

## 附加回归测试

- `delete_session_prunes_only_its_propose_approvals`：`src/daemon/handlers/tests.rs:6455`。删除一个 session 后仅其缓存被移除，另一 session 的批准保留。
- `stale_subagent_cleanup_prunes_only_stale_propose_approvals`：`src/daemon/handlers/tests.rs:6476`。过期项被清理，活跃项的 poll 记录及 Propose 批准保留。
- `web/src/features/permissions/PermissionModal.test.tsx`：断言 Propose 专属文案及非 Propose 原文案，两种模式互斥展示。

## 定向验证

- `cargo test -p wgenty_code --lib propose_ -- --test-threads=1`：43 passed，0 failed。
- `cd web && npm test -- --run src/features/permissions/PermissionModal.test.tsx`：1 file / 5 tests passed。
- 上述测试覆盖全部四项 spec-gap 与新增清理行为，无真实行为失败。

## 全量验证

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all` | 已执行；后续 `cargo fmt --all -- --check` 通过。 |
| `cargo clippy -p wgenty_code --all-targets -- -D warnings` | 通过，退出码 0，无警告。 |
| `cargo test -p wgenty_code --lib -- --test-threads=1` | 通过：2747 tests，0 failed，退出码 0。 |
| `cd web && npm test` | 通过：68 test files / 616 tests，0 failed。 |
| `openspec validate unattended-permission-profile --strict` | 通过：`Change 'unattended-permission-profile' is valid`。 |
| `git diff --check` | 通过，无空白错误。 |

## 变更文件

1. `src/sandbox/policy.rs`
2. `src/daemon/handlers/sessions.rs`
3. `src/daemon/state.rs`
4. `src/daemon/run_loop.rs`
5. `src/daemon/handlers/tests.rs`
6. `web/src/features/permissions/PermissionModal.tsx`
7. `web/src/features/permissions/PermissionModal.test.tsx`
8. `.superpowers/sdd/2026-12-28-unattended-permission-profile/task-15-report.md`

## 顾虑

- 无验证失败或已知功能性遗留问题。
- 工作开始时已有未跟踪目录 `.wgenty-code/sdd-archive/`，本次未修改或纳入提交。
- 未发现其他功能性遗留问题。
