## Why

Web 端长会话的普通 daemon 运行路径没有接入 LLM 自动摘要压缩，且每次运行重新初始化压缩状态。轻量微压缩又保留文件读取与近期工具结果，导致请求可持续膨胀至 Moonshot/Kimi 的实际上下文上限；当前 `400 model token limit` 也不会触发压缩恢复，只能终止运行。

## What Changes

- 为 daemon 普通运行接入现有 `ApiCompactor`，达到阈值时先摘要压缩再请求模型。
- 在会话中保存并恢复压缩摘要、边界及微压缩状态，兼容旧会话，保持原始历史用于展示和存档。
- 将明确的上下文/token 上限错误纳入有界恢复：优先摘要压缩，必要时微压缩，避免重复发送相同超大请求或无限重试。
- 保持取消、普通错误、手动 compact 及非 Web 前端语义不变；不修改 LiteLLM 模型组 fallback 或模型上下文窗口配置。
- 增加跨轮、旧会话、错误分类、重试上限及原始历史保护的回归测试。

## Capabilities

### New Capabilities

### Modified Capabilities

- `daemon-session-orchestration`: 普通 daemon 运行必须执行自动摘要压缩，跨轮保留压缩状态，并能从明确的上下文上限错误中进行有界恢复。
- `context-compaction-policy`: 明确压缩状态的跨轮恢复语义，以及 token-limit 错误下摘要优先、微压缩兜底的有界恢复规则。

## Impact

影响 `src/daemon/run_loop.rs` 的 daemon 普通运行、会话持久化模型及保存路径、`src/agent/runtime/` 的压缩状态与错误恢复，以及相关 Rust 测试。无需新增外部依赖或 Web API；不改变 LiteLLM 配置和 Web 前端交互协议。
