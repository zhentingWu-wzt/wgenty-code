---
comet_change: fix-web-auto-compaction
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-17-fix-web-auto-compaction
status: final
---

# Web 自动上下文压缩与恢复设计

## 背景与边界

普通 daemon run 未接线 `ApiCompactor`，每次 run 又重置 `LoopTurnState`。现有微压缩不能限制保留的文件读取、近期工具输出和长推理，因此请求会超过 Moonshot/Kimi 的实际上限；`400 model token limit` 也不匹配现有 413 降级。

采用“原始 history + 可恢复请求视图状态”方案。自动压缩只改变发送给模型的视图，不改写原始会话；手动 compact 保持用户显式压缩 history 的既有语义。详细行为契约见本 change 的两个 delta specs。

## 架构与数据流

```text
Session.messages (完整原始 history)
        +
Session.metadata[自动压缩状态] (summary/boundary/frontier)
        ↓ 校验并映射
LoopTurnState → 共享 run_agent_loop → 请求视图
        ↓ ContextCompacted / SaveSession
共享压缩状态快照 + 原始 history 快照
        ↓ 同一 Session 原子更新
后续 run / daemon 重启继续沿用已压缩前缀
```

共享 runtime 定义可克隆、可比较的压缩视图状态，包含摘要、`compaction_boundary` 和 `micro_compact_frontier`，不依赖 daemon 或 serde 的 Session 实现。`LoopTurnState` 提供导出/恢复接口，校验要求：

- 边界和前沿不得超过 history 长度，前沿不得低于边界。
- 非零边界必须配非空摘要；零边界不携带摘要。
- 元数据版本不支持、JSON 无法解析或索引非法时忽略状态并记录诊断，原始 history 不受影响。

`ApiCompactor` 在普通 run 复用当前会话模型、usage purpose=Compaction 与项目 memory manager。它只返回摘要，不写原始 history。

## 持久化与失效规则

使用现有 Session `metadata` 的版本化命名空间，不新增 HTTP API 或独立存储。daemon 在 run 开始将元数据映射为 loop 状态；运行中的 `SaveSession` 与最终保存都获取同一逻辑时刻的 history 与压缩状态快照，通过 `update_session_record` 一次更新。

保存桥接当前是同步 event + spawned save，因此将共享压缩状态保存在带锁快照中：loop 每次视图状态变化时同步更新，save 在 generation 下同时复制 history 和状态。最终保存沿用最新 generation，旧任务不能覆盖新状态。

手动 compact、PUT messages 覆盖写以及其他非普通 run 的 history 替换必须移除自动压缩状态。普通 run 加载时若检测到不合法状态则安全降级。手动 compact 不得把旧摘要元数据继续带入缩短后的 history。

## 上下文上限恢复

新增明确的上下文超限分类，至少匹配实际样本中的 `exceeded model token limit` 和常见 `context length exceeded`/`maximum context length` 表述。仅凭 HTTP 400 不触发恢复，避免吞掉鉴权、参数或协议错误。

共享 loop 收到该错误后：

1. 若尚未执行本模型轮次的恢复，优先调用已接线 compactor，并复用主动压缩的摘要/边界更新逻辑。
2. 无 compactor、摘要失败或空摘要时，调用现有微压缩降级；只有视图确实缩小才重试。
3. 每轮最多恢复一次；再次 token-limit 或无法缩小时返回原错误，不无限请求。

daemon 外层 `tokio::select!` 持续负责取消，恢复期间取消后不得启动新的模型请求。共享 loop 的非流式 fallback 不得让同一轮重复消耗恢复机会。

## 备选方案

- **直接物化摘要 history**：实现较少，但破坏原始 history 保留契约，并与手动 compact 混淆，否决。
- **仅接 compactor、不持久化**：能缓解单轮，却无法解决下一次 Web run 重新展开 history，否决。
- **强制截断所有工具输出**：可能降低超限概率，但改变既有 file_read 和近期结果保留策略，超出本 change 范围。

## 测试策略

- Session/runtime：状态序列化、旧会话、非法索引、无摘要边界和恢复导出。
- daemon 保存：history 与状态原子更新、stale save 不覆盖、手动 compact/PUT 清理状态。
- 普通 run：compactor 接线、跨轮与重启恢复、自动压缩不改原始 history。
- 共享 loop：真实 LiteLLM/Kimi 400 样本、普通 400 不恢复、摘要成功、摘要失败微压缩、无法缩小、重复超限和取消。
- 验证：相关 Rust 测试后执行 `cargo fmt --check`、clippy 和全量 Rust 测试；以测试替身验证请求缩小，不调用真实付费模型。

## 迁移与回滚

新 metadata 可选且向后兼容；旧版本读取时忽略该键，完整原始 history 仍可加载。无需数据迁移。回滚本 change 后普通 run 回到未压缩视图，可能需要用户手动 compact，但不会因新增 metadata 丢失会话。
