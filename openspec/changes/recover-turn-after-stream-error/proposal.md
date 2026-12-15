## Why

一次 LLM 流请求失败后，运行时会自动重试或回退到非流式请求，但 daemon 将中间的 `StreamError` 全部映射成终止性的 `turn_error`。Web/TUI 因此提前停止观察仍在运行的 turn；用户重发的消息进入队列后，前端可能一直显示 `thinking`，也看不到原 turn 的恢复结果。

## What Changes

- 可恢复的流错误和重试提示不再作为 `turn_error` 终止事件发布。
- 只有整个 run 确定失败时才发送终止错误；恢复后的正常 `turn_done` 保持原有语义。
- 补充错误后恢复及错误后重发的回归测试。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。此修复恢复既有“可重试错误不应结束 turn”的运行时契约，不新增 capability 验收场景。

## Impact

- `src/daemon/run_loop.rs`：daemon 事件映射与单元测试。
- `web/src/agent/sessionRunner.ts`、`web/src/agent/sessionRunner.test.ts`：必要的前端状态恢复及回归测试。
- 不改变 HTTP API 路径或持久化数据结构。
