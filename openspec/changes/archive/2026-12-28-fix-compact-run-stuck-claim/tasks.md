# Tasks

## 1. daemon：compact 超时兜底 + 取消解锁测试

- [x] 1.1 `src/daemon/run_loop.rs` `run_compaction_turn`：新增 `COMPACTION_TURN_TIMEOUT = 240s`；摘要 `select!` 改为三路（cancelled / deadline / result），中止分支统一 `tracing::warn` + 发布 `phase_changed(thinking)` + 带 `reason` 的 `turn_error`，返回 `CompactionOutcome { reason: Some("cancelled" | "timeout") }`；`post_compact` 的 `finish()` 仍在所有路径后执行。把超时放在 `run_compaction_turn` 内部（而非 handler 包 `timeout`）是为了让 sink 留在作用域内，drop future 时终结事件仍能发出。验证：`aborted_compaction_reports_a_structured_reason` 通过——claim 后 cancel，响应 `compacted: false, reason: "cancelled"`，claim 已释放。240s 字面量本身由 3.1 手动验收覆盖（tokio 未启用 `test-util`，`pause()` 不可用且不加依赖）。
- [x] 1.2 `src/daemon/run_loop.rs` 新增单测 `cancel_releases_a_stuck_compaction_claim`：mock upstream `pending()`，spawn `post_compact`，等 claim 成功后调 `state.session_runs.cancel()`，断言 5s 内返回 200、claim 已释放、原始 history 3 条不变且无压缩视图状态。验证：`cargo test -p wgenty_code --lib run_loop::tests` 86 passed。
- [x] 1.3 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning。验证：命令零 error。

## 2. Web：超时文案 + watchdog 对齐

- [x] 2.1 `web/src/agent/sessionRunner.ts` `compactSessionTurn` catch：识别 watchdog 的 `TimeoutError`——注意 `DOMException` **不是** `instanceof Error`（原代码 `e instanceof Error ? e.message : String(e)` 对它走 `String(e)` 得到 `"TimeoutError: signal timed out"`，正是用户看到的文案），改为按 `e.name` 鸭子类型检测；给出"daemon 可能仍在压缩，可 Stop 解锁或稍后重试"文案，`kind: "upstream"`；其他异常保持 `compact failed: <msg>`。daemon 返回 `reason: "cancelled" | "timeout"` 时呈现为"压缩已中止、history 保留"，不再落入"无需压缩"分支。`web/src/api/types.ts` `CompactResponse.reason` 联合类型补 `cancelled | timeout`。验证：`sessionRunner.test.ts` 新增 2 用例（watchdog TimeoutError 文案；daemon reason:timeout 不误判为无需压缩），全文件 59 passed。
- [x] 2.2 `web/src/api/client.ts:1101` watchdog `300_000`（已改，纳入提交），注释与 daemon 240s 对齐说明。验证：`tsc -b --noEmit` 通过；`sessionRunner.test.ts` 全绿。

## 3. 集成验证

- [x] 3.1 `cargo test -p wgenty_code --lib run_loop::tests` 全绿；`openspec validate fix-compact-run-stuck-claim --strict` 通过（新增 `daemon-session-orchestration` ADDED delta：手动 compact 有界且可取消，4 个场景）；`CHANGELOG.md` 新增 `fix(daemon,web): bound manual compaction with a daemon-side timeout so a stuck summarizer no longer pins the session run claim`。
