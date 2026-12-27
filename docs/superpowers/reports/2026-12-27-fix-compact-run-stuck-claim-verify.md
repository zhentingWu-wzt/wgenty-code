# Verification Report — fix-compact-run-stuck-claim

- Date: 2026-12-27
- Mode: full（规模评估自动判定：6 tasks > 3、12 files > 4；源码文件 5 个亦 > 4，确认 full）
- Base: 28147e79（dev）→ HEAD fa21cdda
- Branch: hotfix/20261227/fix-compact-run-stuck-claim

## Summary

| Dimension | Status |
|---|---|
| Completeness | 6/6 tasks checked；1 delta-spec capability（daemon-session-orchestration，1 ADDED requirement / 4 scenarios） |
| Correctness | 4 scenarios 全部映射到代码；3/4 有直接测试，S1 的 `timeout` 字面量分支仅由同构 cancel 路径覆盖（见 WARNING-1） |
| Coherence | 遵循 design.md 决策；D1 实现位置偏差已记录于 tasks.md 1.1（见 WARNING-2） |

## Fresh Verification Evidence

| Check | Command | Result |
|---|---|---|
| Format | `cargo fmt -p wgenty_code -- --check` | CLEAN |
| Lint | `cargo clippy -p wgenty_code --all-targets -- -D warnings` | 0 warnings |
| Build | `cargo build -p wgenty_code` | exit 0 |
| Tests (daemon) | `cargo test -p wgenty_code --lib run_loop::tests` | 86 passed / 0 failed |
| Docs | `cargo doc --no-deps -p wgenty_code` | 0 warnings |
| Spec | `openspec validate fix-compact-run-stuck-claim --strict` | valid |
| Web typecheck | `npx tsc -b --noEmit` | exit 0 |
| Web tests | `npx vitest run` | 67 files / 608 passed |
| Web lint | `npm run -s lint` | exit 0 |
| Regression Red-Green | 禁用 `select!` 的 cancelled/deadline 守卫后重跑 | 2 个回归测试 **FAILED**（"cancelled compaction must return promptly" 超时）；恢复后 2 passed |
| 工作树 | `git status --short` | 仅 `.comet.yaml`（scale 脚本写入的 verify 产物） |

## Delta Spec → Implementation Mapping

| Scenario | 代码 | 测试 |
|---|---|---|
| S1 摘要卡死时到达上限自动释放 | `run_loop.rs` `select!` deadline 分支 → `Err("timeout")`；中止分支统一发 `phase_changed(thinking)` + `turn_error{reason}` | 同构 cancel 路径：`aborted_compaction_reports_a_structured_reason`；`timeout` 字面量本身未直接覆盖（WARNING-1） |
| S2 用户 Stop 解锁卡住的 compact | `post_cancel` → `session_runs.cancel()` → `select!` cancelled 分支 | `cancel_releases_a_stuck_compaction_claim`（端到端：handler + registry + history 不变断言） |
| S3 客户端 watchdog 超时提示 daemon 仍在压缩 | `sessionRunner.ts` `isTimeout` 鸭子类型检测（`DOMException` 不是 `instanceof Error`） | "a watchdog TimeoutError explains the daemon may still be compacting…" |
| S4 daemon 结构化中止原因不被当作无需压缩 | `sessionRunner.ts` `reason === "cancelled" \|\| "timeout"` 纳入中止分支 | "a daemon-side timeout reason is reported as an aborted compaction…" |

## Design Adherence

- D2（cancel 解锁测试）、D3（Web 超时文案）、D4（watchdog 300s）与实现一致。
- D1 偏差：design 写"handler 层 `tokio::time::timeout` 包 `run_compaction_turn`"，实现把 deadline 放进 `run_compaction_turn` 的 `select!`。原因：handler 层 `timeout` 会 drop 整个 future，`DaemonEventSink` 随之离开作用域，`phase_changed: compacting` 之后无法补发终结事件，前端会停在 "compacting"。实现方案更优，tasks.md 1.1 已记录理由。**接受偏差**（WARNING-2）。

## 根因消除检查

| 根因（proposal.md） | 验证 | 结果 |
|---|---|---|
| `post_compact` claim 释放完全依赖 LLM future 返回，无兜底 | `grep "deadline = tokio::time::sleep(COMPACTION_TURN_TIMEOUT)"` | ✓ 存在 deadline 分支 |
| `cancel` token 从不被 `post_compact` 触发 | `post_cancel` 仍可触发；deadline 分支不依赖 cancel | ✓ 两条退出路径 |
| Web catch 把所有异常包成 transport | `grep 'compact failed: \${msg}'` 仅在非超时分支；`isTimeout` 走 upstream 文案 | ✓ |
| `e instanceof Error` 对 `DOMException` 为 false（隐藏 bug） | 改为 `e.name` 鸭子类型 | ✓ |
| watchdog 90s 与 daemon 无界不对齐 | daemon 240s < web 300s | ✓ |

## Code Review

**方式**：原计划派发 reviewer subagent（`2ccf718c`，heavy），但 daemon 的 subagent 回传通道异常（`subagent_transcripts.db` 持续 `disk I/O error`，本会话 3 个 subagent 均未正常完成送达）。经用户确认改为**主会话内自审**——审查者与实现者同一上下文，独立性弱于外部审查，已如实记录。

**审查范围**：`git diff 28147e79..HEAD -- src/daemon/run_loop.rs web/src/` + 下列专项核查。

### Strengths

- 三路 `select!` 用 `biased` 固定优先级 cancelled > deadline > result，取消语义确定。
- 把 deadline 放进 `run_compaction_turn` 而非 handler 层 `tokio::time::timeout`，使 `DaemonEventSink` 在 drop 时仍在作用域，终结事件得以补发——解决了 design 未预见的问题。
- 两个回归测试端到端覆盖 handler → registry → history 不变，Red-Green 已验证（禁用守卫后 2 FAILED，恢复后 2 passed）。
- 修复了一个隐藏 bug：`DOMException instanceof Error === false` 导致旧代码把 `TimeoutError: signal timed out` 原样透出。

### 专项核查结论

| # | 关注点 | 结论 |
|---|---|---|
| Q1 | `post_compact` 是否存在不调 `finish()` 的路径 | **无**。`claim()?` 后紧跟 `.await run_compaction_turn` 再 `finish()`，中间无 `?`/`return`；`run_compaction_turn` 返回 `Result<_, String>` 由 handler `match` 处理，所有分支都走到 `finish()`。 |
| Q2 | `compact_future` 被 drop 时是否有孤儿任务 | **无**。`compactor.rs` 全文无 `tokio::spawn`；`chat_completion` 是 reqwest future，drop 即取消请求。 |
| Q3 | `archive_transcript` 被 drop 是否半写 | **不会**。它在 LLM 调用前已完成，写独立 JSON 文件（非 sqlite），所有错误 `let _ =` 吞掉。 |
| Q4 | `cancel` 原件是否被触发 | `post_compact` 创建 `cancel` 并传 `cancel.clone()`，原件未被触发——但 `post_cancel` 走 `RunRegistry::cancel()` 触发的是注册在 `SessionRun` 里的同一个 clone（`CancellationToken` clone 共享底层状态），所以**取消链路完整**。 |
| Q5 | 测试 flaky：summarizer 在 poll 完成前失败 | **不会**。fixture 用 `Settings::default()`（`transport.timeout=120`），reqwest 总超时 120s；测试在 claim 后 ~10ms 即 cancel。 |
| Q6 | `unreachable!()` 是否可能触发 | **不会**。`std::future::pending::<()>()` 是 `Poll::Pending` 的 `Future<Output=()>`，永不 resolve；axum 0.7 `Handler` 要求 `IntoResponse`，`Json<Value>` 满足，编译通过即类型正确。 |
| Q7 | 240s deadline 是否会被 reqwest 超时抢先 | 已推演两种配置：用户 settings `timeout=300` → deadline 240s 先触发 ✓；默认 `timeout=120` → t=120s reqwest 超时、重试，t=240s deadline 触发 ✓。**所有配置下 240s 都是有效上限**，`summarize_once` 的重试无法突破 deadline。 |
| Q8 | Web `isTimeout` 误报 | **无**。`jsonOrThrow` 抛 `DaemonError`（name≠TimeoutError）；网络层 `TypeError: Failed to fetch`（name=TypeError）。只有 `AbortSignal.timeout()` 产生 name=TimeoutError。 |
| Q9 | `kind: "upstream"` vs `"transport"` | `kind` 仅两种取值，UI 无差异化渲染；语义上超时时 daemon 仍在工作、属上游状态，`upstream` 更准确。 |

### Issues

#### Critical (Must Fix)
无。

#### Important (Should Fix)
无。

#### Minor (Nice to Have)
1. **`COMPACTION_TURN_TIMEOUT` 与 `transport.timeout` 的关系未在注释中说明**（`run_loop.rs:2173`）。用户若把 `transport.timeout` 调到 >240s，行为仍正确（deadline 先触发），但注释只提了 web watchdog，没提 reqwest 超时。建议补一句"也低于非流式 `chat_completion` 的 `transport.timeout`（默认 120s，需 ≤240s 才能让 reqwest 先超时后重试再被 deadline 截断；>240s 时 deadline 直接生效）"。影响：仅文档完整性。
2. **design.md D1 描述与实现位置不一致**（已记为 WARNING-2，接受偏差）。归档时 design doc 将标记 `superseded-by-main-spec`，无需改动。

### Assessment

**Ready to merge?** Yes

**Reasoning:** 根因（claim 释放无兜底）被 deadline + cancel 双路径彻底消除，所有退出路径都经 `finish()`；drop 安全性经逐项核查（无 spawn、无半写、reqwest 可取消）；240s 在所有 `transport.timeout` 配置下均为有效上限；Web 端超时识别无误报路径。无 Critical/Important 问题。

## Known Gaps (accepted)

- **WARNING-1**：`"timeout"` 字面量分支无直接测试。原因：tokio 未启用 `test-util` feature，`pause()` 不可用；加 feature 超出 hotfix 范围。缓解：deadline 与 cancel 共用同一 `Err(reason)` 中止分支，结构由 `select!` 保证；240s 行为由手动验收覆盖（重启 daemon 后对一个长会话 `/compact`，观察 240s 内返回 `reason: "timeout"` 且会话可继续发消息）。
- **WARNING-2**：design.md D1 实现位置偏差（见上）。接受原因：实现方案解决了 design 未预见的事件发布问题。
- 新 daemon + 旧 Web：`reason: "timeout"` 会落入旧 Web 的 `else` → "无需压缩" 分支。影响范围：仅提示文案不准确，history 与 claim 均正确；Web 与 daemon 通常同版本部署。接受。

## Branch Handling

- 用户选择：本地合并到 `dev`（fast-forward），删除 hotfix 分支。
- 合并前 `dev` = `28147e79`，合并后 `dev` = `4f654822`（5 commits）。
- 合并结果上重跑：2 个回归测试 passed，clippy 0 issue。
- 未推送到 `origin/dev`（用户未要求）。
