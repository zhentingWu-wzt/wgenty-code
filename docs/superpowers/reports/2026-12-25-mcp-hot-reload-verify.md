# 验证报告：mcp-hot-reload

- Change: `mcp-hot-reload`
- 分支: `feature/20261224/mcp-hot-reload`（worktree `.worktrees/mcp-hot-reload`）
- 范围: `0242e4a7..HEAD`（27 commits，26 文件，+2612/−177）
- 验证模式: **full**（14 tasks / 2 capabilities / 32 files）
- 日期: 2026-12-25
- 验证人: 协调者（主 session），所有证据为本报告生成时新鲜运行

## Summary

| 维度 | 状态 |
|---|---|
| Completeness | tasks.md 14/14 ✅；plan 0 unchecked；8/8 Requirement 有实现落点 |
| Correctness | 8/8 Requirement 逐条核实；cargo lib 2453 passed / 0 failed；vitest 477 / 61 files；tsc clean |
| Coherence | Design Doc D1–D5 与实现一致；build 中新增机制（pending_retry / skipped）已同步入 Design Doc；delta spec 自 open 未变（无漂移） |

## 新鲜验证证据

| 命令 | 结果 |
|---|---|
| `cargo fmt --check` | exit 0，无 diff |
| `cargo test -p wgenty_code --lib` | **2453 passed; 0 failed; 1 ignored**（46.04s） |
| `cargo check -p wgenty_code` | exit 0（仅 2 条基线既有 unused-dep 警告：toml/tower；tower 被契约测试使用，勿删） |
| `npx vitest run`（web） | **61 files / 477 tests passed** |
| `npx tsc --noEmit`（web） | exit 0 |
| `openspec validate mcp-hot-reload --strict` | valid（Task 9 已验，产物此后未变） |
| 安全扫描（硬编码密钥 / unsafe） | 干净 |

## Requirement 实现落点（8/8）

| # | Requirement | 落点 |
|---|---|---|
| 1 | 配置变更触发热重载 | `plan_reload`（mod.rs:103）、`mcp_config_fingerprint`（:132）、`reload`（:558）、watcher 两启动点 `start_settings_watcher()`（daemon/mod.rs:63、tui/util.rs:388） |
| 2 | 手动触发重载 | `POST /api/v1/mcp/reload`（routes.rs:197 → handlers/mcp.rs:113） |
| 3 | 失败隔离 | action 循环 err 进 outcome 继续；`pending_retry`（mod.rs:243）失败记名/成功清名 |
| 4 | 并发安全 | `mcp_reload_mutex`（state.rs:931）、`StartupGate::wait_ready`（:717）、TUI/Web 结果处理 `has_running_turn` 守卫 |
| 5 | codegraph 注入在重载路径生效 | `resolve_effective_configs`（mod.rs:83）被启动（:284）与重载（:395）共用 |
| 6 | /mcp 状态列表 | TUI input.rs:308 → event.rs:1110/1132；Web App.tsx:404 |
| 7 | /mcp reload | TUI input.rs:312；Web App.tsx:415 |
| 8 | /mcp 可补全 | completion.rs:100（测试 :417）；slashCommands.ts:25 |

## Design 决策一致性

- D1 纯函数 diff：`differs` 精确比较 command/args/env/cwd/auto_start，status 不参与 ✅
- D2 按 server 批量移除：`remove_external_tools_for` ✅
- D3 指纹 + 异步派发：watcher 回调 `Handle::current()` + `handle.spawn` ✅
- D4 共享执行器：handler → `DaemonState::reload_mcp`（无重复广播）✅
- D5 双端命令最小闭环 ✅
- **实现新增（已记录于 Design Doc §2.3/§4）**：`StartupGate`（防启动/重载快照竞争）、`pending_retry`（final review I1）、`skipped` 标注（I3）

## 审查轨迹

- 9 个 task 均经独立 spec + quality 双审（subagent-driven）；Important 发现全部修复并经 scoped re-review
- 最终全分支审查（fresh heavy reviewer）：无 Critical；I1（Reconnect 失败后改回旧配置→工具静默丢失，实证复现）、I2（watcher 不认 WGENTY_HOME）、I3、T7 已修复于 `d77df781..b7b7a4db` 并经 re-review 确认
- 端到端链路（watcher → reload → registry → 广播 → UI）经最终审查确认无断点、无子进程泄漏、鉴权正常

## 接受的偏差（非阻塞）

- 24 项 deferred minors 经最终审查 triage 为可延后，已记录于 tasks.md 尾注（后续候选：watcher 可注入化以测 C2、重名 server 配置校验、reload 路径并发连接、sonner 多行 toast）
- `cargo check` 的 toml/tower unused-dep 警告为基线既有

## 结论

**PASS** — 无 CRITICAL，实现与 delta spec / Design Doc 一致，全部门槛新鲜验证通过。可进入分支处理与归档。

## 分支处理（2026-12-25）

用户选择：**本地合并到 dev**。

- 合并前发现 dev 自分叉后合入 `remove-toast`（移除 sonner/toast），与 feature 的 Web `/mcp` toast 用法语义冲突（ort 自动合并无文本冲突但编译必坏）。处理：先在 feature 分支 merge dev + 适配 `/mcp` 反馈为 `pushSessionNotice`/`setError` inline 模式（`c7d0ef93` + `46bfcfbd`），同步修 `App.test.tsx`
- 主仓库 dev 的无关脏改动（coordinator.rs / stuck_detector.rs / web/dist/.gitkeep）stash 保全，合并后 pop 恢复
- fast-forward 合并至 dev（`46bfcfbd`），**合并后 dev 树新鲜验证**：cargo lib 2453 passed / vitest 478 / tsc clean
- worktree `.worktrees/mcp-hot-reload` 已移除，分支 `feature/20261224/mcp-hot-reload` 已删除
- `branch_status: handled`
