## Context

`RuntimeEvent::StreamError` 同时用于“即将重试/回退”和“本轮最终失败”。`DaemonEventSink` 目前无条件将它映射为 `TurnError`，而客户端把 `TurnError` 当作终止事件并退订。

## Goals / Non-Goals

**Goals:**

- 可恢复错误不打断 turn 观察。
- 最终失败仍然可见且能释放客户端状态。
- 修改范围限定在事件生命周期。

**Non-Goals:**

- 不修改 LLM 重试次数或工具超时策略。
- 不改变队列调度优先级。

## Decisions

在 daemon 事件边界区分可恢复提示与终止失败：新增 `stream_error` 非终止通知，保留 `turn_error` 只表示 run 已失败。运行时通过 `Connecting` 宣告重试，通过 run 返回错误宣告最终失败，因此无需修改共享 RuntimeEvent 枚举。前端仅在收到新的 `phase_changed` 时清除临时错误展示。

## Risks / Trade-offs

- [直接吞掉可恢复错误会让用户看不到重试原因] → 后续 `connecting(attempt)` 仍显示重试进度，最终失败仍展示完整错误。
- [中途错误提示会让前端短暂显示错误] → 后续 `phase_changed` 清除提示；`stream_error` 不会退订或释放运行状态。
- [旧 Web/TUI 不认识新增事件] → 未知事件沿用现有忽略逻辑；`turn_error` 仍只表示终态，旧客户端不会误把重试通知当作终态。
- [运行中途错误与最终失败混用同一事件] → `run_session_turn` 所有失败出口直接调用 `publish_turn_error`，不经过非终止 `stream_error` 映射。
