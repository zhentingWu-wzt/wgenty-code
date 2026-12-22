## Why

子代理最终回复在源头（`ChildTerminal` 构造点）被 `chars().take(500)` 硬截断，且无任何截断标记。父代理收到的 `<child-results>` JSON 结构完整但 summary 值中途折断，导致审查报告明细、诊断报告等长内容静默丢失，并曾引发误诊（把 500 截断误判为「传输截断」或卡死）。现有 mailbox 分层机制（`offload_if_large`：≤4000 inline / 4000-8000 落盘+全量 / >8000 落盘+头部摘要）从未作用于 summary 通道，500 上限也远小于下游各层阈值（4000/8000），是纯粹的人为瓶颈。

## What Changes

- 子代理最终回复（成功 summary、失败 `full_message()`、`partial_result`）不再以 500 字符截断，改走 mailbox 分层语义：≤4000 全量 inline；4000-8000 全量 + 落盘副本；>8000 头部摘要 + 落盘路径引用（父代理可按路径 `file_read` 全文）
- 落盘失败时降级为全量 inline（内容完整性优先于 token 控制，与 mailbox 现有契约一致），并记录 warn 日志
- 统一 5 个构造点的截断行为：`task.rs` 主路径（Completed/Failed 分支，3 处）、`run_script.rs`（2 处）、`rlm/pipeline.rs`（execute/replan 两处，Ok/Err 分支）、`task/transcript.rs` 的 `save_minimal_transcript`（1 处）、以及模型回退路径 `src/teams/subagent_loop.rs::attempt_model_fallback`（1 处）
- summary 文本内的落盘引用带明确的「已截断/全文在磁盘」提示，消除静默截断
- **BREAKING**：无。`ChildResult` 契约字段集不变（`summary: String`），`<child-results>` 格式不变；`sanitize_child_result` 的 summary 上限由 4000 提到 8000（容纳 Offloaded 档，非 breaking）

## Capabilities

### New Capabilities

（无）

### Modified Capabilities

- `subagent-result-delivery`: 子代理结果交付的完整性要求——summary 从「500 字符硬截断、无标记」改为「mailbox 分层 + 截断时带落盘路径引用」。验收行为变更：完整报告不再静默丢失；失败诊断全量送达；超长结果可恢复全文。

## Impact

- **代码**：`src/tools/meta/task.rs`（主路径 3 处 500 截断）、`src/tools/meta/run_script.rs`（2 处）、`src/tools/meta/rlm/pipeline.rs`（Ok/Err × execute/replan）、`src/tools/meta/task/transcript.rs`（`save_minimal_transcript`）、`src/teams/subagent_loop.rs`（模型回退 `attempt_model_fallback` 1 处）；`src/agent/coordinator.rs` 的 `sanitize_child_result` summary 上限从 4000 提到 8000
- **复用**：`src/teams/subagent_mailbox.rs` 的 `offload_if_large` 分层机制不变，仅扩大适用面
- **不受影响**：`ChildResult` 契约字段集（`summary: String`）、`<child-results>` JSON 格式、TUI/web 渲染层、`subagent-interaction-visibility` change
- **契约调整**：`sanitize_child_result` 的 summary 上限从 4000 提到 8000（与 `partial_result` 既有上限对称），使三档分层 summary 均不被二次截断
- **依赖**：无新依赖
