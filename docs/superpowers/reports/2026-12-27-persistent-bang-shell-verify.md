# Verification Report: persistent-bang-shell

- Date: 2026-12-27
- Phase: verify（full 模式——scale 判定：29 任务 / 2 capability / 93 文件）
- Branch: `feature/20261226/persistent-bang-shell`（base-ref `47b35a6b`，HEAD 含 verify 阶段文档勘误 `0d79090a`）

## Summary

| Dimension | Status |
|---|---|
| Completeness | tasks.md **29/29** `[x]`；2 个 capability / 11 requirements / 34 scenarios |
| Correctness | 11/11 requirements 实现可指认；34 scenarios 全部有代码路径 + 测试覆盖（final review 三方契约核验表全 ✅） |
| Coherence | design.md D1–D6 逐项落实；1 处 spec 漂移按用户选项 A 处理（Implementation Divergence §12 已记录，delta spec 措辞已对齐） |

## Verification Gates（主会话复跑记录）

| Gate | Result |
|---|---|
| `cargo fmt` | 无残留 diff（fmt 修正已提交 `ed6a7053`） |
| `cargo clippy --all-targets -- -D warnings` | 0 errors |
| `cargo test --all` | 全绿：lib 2633 + integration 223 + 各目标（0 failed） |
| `cd web && npx vitest run` | 66 files / **600 tests** passed |
| `npx tsc --noEmit` | 零输出 |
| `openspec validate persistent-bang-shell --strict` | valid（spec 措辞更新后复验通过） |

## Final Whole-Branch Review（heavy 独立 reviewer，2 轮）

- **Round 0**: NEEDS FIXES —— 2 Important 客户端接线缺陷（I-1 TUI 全新会话首 `!` 因 SSE 404 无订阅者；I-2 Web `activeId`/`daemonId` 分裂）+ 全部 13+ 历史 Minor 终局裁决。
- **Round 1 fix**: I-1/I-2 修复，但引入 Critical N-1（wrapper abort 泄漏内部 reader → server-side 双份投递）。
- **Round 2 fix**: prelude 折进 reader 任务本体（`7bad1e12`）+ Web `after:0` 种子 / cancel 吞错（`28ad9c20`）。
- **Round 2 re-review**: **READY TO MERGE** —— N-1 关闭性经结构性 + 实验性双重验证（还原 round-1 结构 → 回归测试 RED `2v1` / `5v2`）；全部 respawn 调用点存真实 handle；三方契约核验表全 ✅。
- Cosmetic 收尾：重复注释块去重（`09fa62a0`）。

## Issues Discovered & Disposition

- **CRITICAL**: 0（final review 的 N-1 已在 round 2 修复并验证）
- **WARNING**: 1 处 spec 漂移（`command` 携带频率 + `cancelled` 字段）——用户选项 A 处理：delta spec 措辞更新 + Design Doc §12 记录（`0d79090a`）
- **SUGGESTION（follow-up，不阻塞归档）**：M-2 `replaceMessages` 清 shellBlocks、M-3 非活跃 tab live-only 窗口（N-2 的 `after:0` 已覆盖活跃路径）、M-4 `spawn_direct` 无 process-group（孤儿进程）、M-5 fish 不兼容文档化、M-13 child-tab 分流语义、N-4 bang-only 会话占位名、N-6 ready 计时器起点、T7#1 信号死亡双端不可表达（daemon 当前不可达）、unused deps `toml`/`tower`（pre-existing，base 上已存在）

## 文档勘误（final review M-7/M-8/M-1，verify 阶段已修）

1. M-7：CHANGELOG 的「15 分钟 idle 回收兜底」声明不成立（reader 持续刷新 activity；长命令靠用户中断/删会话收尾）→ 已改写。
2. M-8：delta spec「command 仅首事件」→ 已改为「每个事件都携带」（对齐实现与 F1 契约）。
3. M-1：`-1` 双义（spawn 失败 / 信号死亡）→ 已记录于 Design Doc §12（防御性契约，spec 只要求非零可见）。

## Final Assessment

**All checks passed. Ready for archive.**（1 处 WARNING 已按用户决策处置；follow-up 清单不阻塞）

## Branch Handling

- 用户决策：**保持分支**（不合并、不推送）——由用户后续自行处理（见 comet-verify Step 3 决策记录）。
- `branch_status: handled` 已写入 `.comet.yaml`。
