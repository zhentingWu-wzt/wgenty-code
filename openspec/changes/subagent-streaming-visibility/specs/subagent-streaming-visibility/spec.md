# subagent-streaming-visibility Specification

## Purpose

子代理运行期间，向用户实时透出模型的分析文字与推理增量，消除"只见工具调用、不知模型在想什么"的黑盒体验。覆盖流式请求、增量事件通道、非流式回退与并发容量语义。

## ADDED Requirements

### Requirement: Subagent LLM requests stream by default

子代理的 LLM 请求 SHALL 默认以流式方式发起，逐块产出助手文字与推理增量。子代理的流式请求 SHALL 与主 agent 的流式请求使用同一进程级并发闸（`max_concurrent_llm_requests`）计费。

#### Scenario: Subagent round streams incrementally
- **WHEN** 一个子代理开始一轮 LLM 请求且 provider 支持流式
- **THEN** 助手文字与推理内容 SHALL 以增量块产出，而非整轮一次性返回

#### Scenario: Concurrent in-flight stream accounting
- **WHEN** 主 agent 与最多 5 个子代理同时进行流式请求（默认配置 `max_concurrent = 5`）
- **THEN** 总在飞请求数 SHALL 受进程级并发闸约束，超出的请求在 API 层排队而非被拒绝

### Requirement: Subagent text deltas are forwarded live

子代理运行时产生的**助手正文**文字增量（text delta）SHALL 作为非终态进度事件实时转发给进度消费者（TUI/Web），而不是仅在轮次边界或终态投递快照。既有终态 `text_snapshot` 投递语义 SHALL 保持不变。转发 SHALL 仅覆盖助手正文；推理增量（reasoning delta）SHALL NOT 被转发（见独立 Requirement）。运行中的文字增量 SHALL 经节流聚合后转发（默认 250ms 时间阈值或 200 字符字符阈值，先到者触发），以避免高频小增量打满推送通道。

#### Scenario: Mid-round text becomes visible in real time
- **WHEN** 一个 Running 状态的子代理在当前轮生成中产出正文文字增量
- **THEN** 该增量 SHALL 经节流聚合后实时出现在进度事件流中，UI 可渲染

#### Scenario: Terminal snapshot semantics unchanged
- **WHEN** 子代理到达终态（Completed/Failed/Cancelled）
- **THEN** 终态事件 SHALL 继续携带完整 `text_snapshot` 作为结果投递，与增量流并存

#### Scenario: Deltas respect redaction
- **WHEN** 增量事件经过与既有 trace 事件相同的推送通道
- **THEN** SHALL 应用与既有 trace 事件一致的脱敏规则

### Requirement: Reasoning deltas are not forwarded

子代理运行中产生的推理增量（reasoning delta）SHALL NOT 被转发到进度或 trace 推送通道。推理内容仍可经由既有轮次边界快照与 transcript 存储在事后查看。此限制避免长推理内容刷屏与敏感中间内容透出。

#### Scenario: Reasoning delta dropped at source
- **WHEN** provider 流式响应产生推理增量
- **THEN** 该增量 SHALL NOT 出现在任何进度事件或 trace 推送事件中

#### Scenario: Reasoning still visible via snapshots
- **WHEN** 用户事后查看子代理的轮次记录或 transcript
- **THEN** 轮次边界快照与既有存储语义 SHALL 不受本限制影响

### Requirement: Non-streaming fallback preserves behavior

流式失败按失败发生阶段区分两级语义。**连接级失败**（`open_chat_stream` 直接失败，或流在产出任何增量前失败，含 provider 不支持流式）：子代理 SHALL 回退到非流式整轮完成当前轮，该轮不因切换可见性路径而失败，且 SHALL NOT 产生重复文本。**mid-stream 失败**（流已产出增量后失败且重试预算耗尽）：该轮 SHALL 维持失败，SHALL NOT 再以非流式重发（避免增量/快照重复），错误信息 SHALL 提示可通过配置 `agent.subagent.streaming=false` 关闭流式回退。回退路径下的可见性 SHALL 不劣于变更前的行为：轮次边界的文字快照与 Thought 事件照常产出。

#### Scenario: Provider without streaming support
- **WHEN** 子代理使用的 provider 端点不支持流式（`open_chat_stream` 在产出任何增量前失败）
- **THEN** 子代理 SHALL 回退以非流式整轮完成该轮请求，进度事件保持在轮次边界投递，且不产生重复文本

#### Scenario: Stream failure mid-round
- **WHEN** 流式请求已产出增量后中途失败且重试预算耗尽
- **THEN** 该轮 SHALL 以失败结束且不回退非流式重发（避免重复文本），错误信息 SHALL 提示可配置 `agent.subagent.streaming=false` 关闭流式

### Requirement: Streaming can be disabled

SHALL 提供配置项在运行时禁用子代理流式（回到非流式整轮行为），用于排查 provider 兼容性或性能问题。默认启用。

#### Scenario: Config disables subagent streaming
- **WHEN** 配置将子代理流式设置为禁用
- **THEN** 子代理 SHALL 恢复非流式整轮请求，进度可见性回到轮次边界快照行为
