# Design: fix-compact-run-stuck-claim

## 方案

### D1. `post_compact` 用 `tokio::time::timeout` 兜底，超时即 cancel

```rust
const COMPACTION_TURN_TIMEOUT: Duration = Duration::from_secs(240);

state.session_runs.claim(&id, run)?;
let outcome = match tokio::time::timeout(COMPACTION_TURN_TIMEOUT, run_compaction_turn(&state, &id, &run_id, cancel.clone())).await {
    Ok(outcome) => outcome,
    Err(_elapsed) => {
        cancel.cancel();  // 让 run_compaction_turn 内部的 select! 分支收尾（若 future 被 drop 则无需）
        tracing::warn!(session_id = %id, run_id = %run_id, "manual compaction timed out; releasing run claim");
        Ok(CompactionOutcome { compacted: false, summary_chars: 0, compressed_len: 0, context_tokens: None, reason: Some("timeout") })
    }
};
state.session_runs.finish(&id, &run_id);
```

要点：
- `timeout` 到期会 **drop** 内部 future，`run_compaction_turn` 不再运行；此时 `phase_changed: compacting` 已经发出，但 `turn_done` 不会发。所以超时分支必须补发 `phase_changed(thinking)` + `turn_error`，和 `summary_failed` 路径一致，否则前端会停在 "compacting"。
- `cancel.cancel()` 保留：若未来 `run_compaction_turn` 内部有 spawn 的子任务持有 token，这能一并收掉。
- `reason: "timeout"` 是新值，与既有 `empty_history / no_summarizable_prefix / summary_failed / history_io_failed` 并列；Web 端 `types.ts` 的注释同步。
- 240s 的选择：Web watchdog 已调到 300s（`client.ts:1101`），daemon 240s < 300s，让 daemon 的结构化 `reason: "timeout"` 先于浏览器 abort 到达。

### D2. 固化 "cancel 解锁 compact claim" 路径的测试

代码已支持：`post_cancel` → `RunRegistry::cancel()` → token → `run_compaction_turn` 的 `select!`（biased，cancelled 优先）→ 返回 `None` → `summary_failed` → `finish()`。缺的只是测试。新增一个 `run_loop.rs` 单测：用 mock upstream 让 `chat/completions` 永远挂起（`pending()`），起 `post_compact` 的 task，`sleep` 让它 claim 成功，调 `state.session_runs.cancel()`，断言 task 在 1s 内返回 `compacted: false, reason: summary_failed` 且 `session_runs.is_active() == false`。

### D3. Web 端超时文案

`compactSessionTurn` 的 `catch`：

```ts
} catch (e) {
  const isTimeout = e instanceof Error && e.name === "TimeoutError";
  store.getState().setError({
    message: isTimeout
      ? "Compact timed out — the daemon may still be summarizing. Wait a moment and retry, or press Stop to release the session."
      : `compact failed: ${msg}`,
    kind: isTimeout ? "upstream" : "transport",
  });
}
```

`AbortSignal.timeout()` 抛的是 `DOMException`，`name === "TimeoutError"`，在浏览器和 Node（vitest）一致。

### D4. Web watchdog 300s（已在本次 hotfix 前落地，纳入本 change 提交）

`client.ts:1101` `90_000 → 300_000`，注释说明与 daemon 240s 的关系。

## 风险

- [daemon 240s 超时对超大会话可能仍不够] → 用户看到明确的 `reason: "timeout"`，可 Stop/重试，不再锁死；会话越长总结越久是物理事实，本 change 只保证"不卡死"。
- [`timeout` drop future 时 `archive_transcript` 可能写了一半] → `archive_transcript` 写的是独立 transcript 文件，与 session history 无关；session metadata 只在 `save_session_history` 成功路径写入，drop 时不会产生半写状态。

## 验证

- `cargo test -p wgenty_code compact` 全绿（含新增 cancel 解锁测试与 timeout 测试）
- `cargo clippy --all-targets -- -D warnings` 零 warning
- `web`: `tsc -b --noEmit` + `sessionRunner.test.ts` 新增超时文案测试
