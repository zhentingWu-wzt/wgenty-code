# Proposal: fix-compact-run-stuck-claim

## 问题

在 Web 端对长会话执行 `/compact` 后：

1. 浏览器端 90 秒后报 `compact failed: signal timed out`，会话置为 `error`。
2. 之后在该会话发送任何消息都报 `session <id> already has an active run`（409），再次 `/compact` 也是 409。会话被永久锁死，只有重启 daemon 才能恢复。

实际案例：session `28d37c36`（1079 条消息，压缩边界后 ~46 万 token），总结请求撞上 Zhipu API 网络抖动（`transient network error` ×5 重试 + `peer closed connection`），浏览器 90s 超时后 daemon 仍在跑，`GET /sessions/:id/run` 返回 `run_id=63fb05d1` 且日志中无任何该 run 的记录（`post_compact` 的静默 claim 路径）。

## 根因

**daemon 侧 `post_compact`（`src/daemon/run_loop.rs`）的 claim 释放完全依赖 LLM 总结 future 返回，没有任何兜底：**

```rust
state.session_runs.claim(&id, run)?;            // 占坑
let outcome = run_compaction_turn(...).await;    // ← 无超时；summarize_once 失败重试一次，网络抖动时可达分钟级
state.session_runs.finish(&id, &run_id);         // 只有返回后才释放
```

- `cancel` token 创建后传给了 `run_compaction_turn`（内部 `select!` 了它），但 `post_compact` 自身从不触发它；取消只能靠用户显式调 `POST /sessions/:id/cancel`。
- 浏览器 abort（`AbortSignal.timeout`）只断开 HTTP 连接，axum 不会中止 handler，daemon 任务继续。
- `summarize_once`（`compactor.rs:369`）失败后 `sleep(500ms)` 再试一次；底层 API client 又有自己的 5 次指数退避重试。最坏路径没有上限。

**Web 侧 `compactSessionTurn`（`web/src/agent/sessionRunner.ts:646`）** 把所有异常统一包成 `compact failed: <msg>` + `kind: "transport"`，超时时用户看不出"daemon 仍在后台压缩、稍后可重试"，也看不出应该点 Stop。

## 修复目标

1. `post_compact` 有 daemon 侧超时兜底：超时后触发 `cancel`，让 `run_compaction_turn` 通过既有 `select!` 退出，`finish()` 释放 claim，返回明确的 `reason: "timeout"`。
2. 用户在 compact 期间点 Stop（既有 `POST /sessions/:id/cancel`）能可靠解锁 claim——用测试固化这条路径（代码已支持，缺覆盖）。
3. Web 端对 `TimeoutError` 给出准确文案：提示 daemon 可能仍在压缩、可点 Stop 解锁或稍后重试，而不是笼统的 transport 错误。
4. Web 端 `/compact` 的 watchdog 与 daemon 超时对齐（daemon 超时 < 浏览器 watchdog，让 daemon 的结构化错误先到达）。

## 非目标

- 不把 `/compact` 改成异步 202 + ws 事件模式（接口变更，超出 hotfix）。
- 不修 `subagent_transcripts.db` 的 `disk I/O error`（独立问题，另开 change）。
- 不改 `summarize_once` 的重试策略。
