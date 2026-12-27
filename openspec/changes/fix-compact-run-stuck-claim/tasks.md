# Tasks

## 1. daemon：compact 超时兜底 + 取消解锁测试

- [x] 1.1 `src/daemon/run_loop.rs` `post_compact`：新增 `COMPACTION_TURN_TIMEOUT = 240s`，用 `tokio::time::timeout` 包 `run_compaction_turn`；超时分支 `cancel.cancel()`、`tracing::warn`、补发 `phase_changed(thinking)` + `turn_error`（复用 `summary_failed` 路径的事件发布方式）、返回 `CompactionOutcome { reason: Some("timeout") }`；`finish()` 仍在所有路径后执行。验证：单测——mock upstream 永不响应，`tokio::time::pause()` 推进 240s 后 `post_compact` 返回 `compacted: false, reason: "timeout"`，`session_runs.is_active() == false`。
- [x] 1.2 `src/daemon/run_loop.rs` 新增单测 `cancel_releases_a_stuck_compaction_claim`：mock upstream `pending()`，spawn `post_compact`，等 claim 成功后调 `state.session_runs.cancel()`，断言 1s 内返回 `reason: "summary_failed"` 且 claim 已释放。验证：`cargo test -p wgenty_code compact` 全绿。
- [x] 1.3 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning。验证：命令零 error。

## 2. Web：超时文案 + watchdog 对齐

- [x] 2.1 `web/src/agent/sessionRunner.ts` `compactSessionTurn` catch：识别 `e.name === "TimeoutError"`，给出"daemon 可能仍在压缩，可 Stop 解锁或稍后重试"文案，`kind: "upstream"`；其他异常保持 `compact failed: <msg>`。`web/src/api/types.ts` `CompactResponse.reason` 注释补 `timeout`。验证：`sessionRunner.test.ts` 新增用例——`compactSession` reject `TimeoutError` → error message 含 "timed out"、kind 为 upstream。
- [x] 2.2 `web/src/api/client.ts:1101` watchdog `300_000`（已改，纳入提交），注释与 daemon 240s 对齐说明。验证：`tsc -b --noEmit` 通过；`sessionRunner.test.ts` 全绿。

## 3. 集成验证

- [ ] 3.1 `cargo test -p wgenty_code --lib run_loop::tests` 全绿；`openspec validate fix-compact-run-stuck-claim --strict` 通过；`CHANGELOG.md` 新增 `fix(daemon,web): bound manual compaction with a daemon-side timeout so a stuck summarizer no longer pins the session run claim`。
