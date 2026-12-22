# Design: fix-subagent-result-truncation

## Context

子代理最终回复在 5 个交付构造点被 `chars().take(500)` 硬截断：`task.rs` 主路径（Completed summary / Failed message / partial_result）、`run_script.rs`、`rlm/pipeline.rs`、`task/transcript.rs::save_minimal_transcript`。mailbox 分层机制（`SubagentResultMailbox::offload_if_large`：≤4000 `Inline` 全量 / 4000-8000 `Offloaded` 全量+落盘 / >8000 `Summarized` 头部摘要+落盘）已存在但只作用于 `task.rs` 的 content 通道，从未作用于 summary 通道。下游 `sanitize_child_result` 的 summary 上限（本次提升至 `MAX_FULL_INLINE_LEN`=8000）远大于 500，500 是纯粹的人为瓶颈。诊断详见 proposal.md。

## Goals / Non-Goals

**Goals**
- 5 个交付构造点（4 个 `ChildTerminal` 构造点 + 模型回退 `attempt_model_fallback`）的 summary / 失败诊断统一走 mailbox 分层语义
- 截断必须显式（带标记）且可恢复（带落盘路径）
- 落盘失败降级全量 inline（完整性 > token 控制）

**Non-Goals**
- 不改 `ChildResult` 契约字段集（分层语义表达在 `summary: String` 文本内，不改 JSON 结构）
- 不实现父代理自动 `file_read` 恢复循环（summary 文本自带路径与提示，模型按需自取——与现有 `Summarized` 契约一致）
- 不动 `<child-results>` 格式、TUI/web 渲染（`sanitize_child_result` 的 summary 上限提升至 8000 见 D5）
- 不动 `subagent-interaction-visibility` change 的设计（正交）

## Decisions

### D1: 复用 `offload_if_large` 分层，新增 summary 通道入口

**选择**：在 `SubagentResultMailbox` 上新增一个 summary 专用方法（如 `tiered_summary`），返回 `(summary_text: String)`——分层判定复用现有三个常量阈值，落盘格式复用现有 JSONL entry。

**理由**：content 通道的 `to_content()` 把分层压平成纯文本，会丢失「Offloaded 时也该全量 inline」的语义差异（`to_content` 对 `Summarized` 返回头部摘要文本；对 `Offloaded`/`Inline` 返回全文——恰好符合本需求），但 summary 通道需要附加「已截断 + 磁盘路径」标记文本。单独方法让标记格式一处可测。

**替代方案**：直接对 `SubagentResponse::to_content()` 结果加标记后缀——被否，`to_content` 的 `Summarized` 分支不带路径，且标记拼接逻辑会散落在 5 个调用点。

### D2: 标记格式

**选择**：`Summarized` 档（>8000）summary 文本尾部追加固定格式块：

```
…[truncated at {n} chars — full result at {path}; read with file_read]
```

`Offloaded` 档（4000-8000）全量 inline 不加标记（内容完整，无信息丢失）；`Inline` 档同现状。

**理由**：单一后缀格式，父代理（LLM）可解析出「文件存在 + 工具名 + 动作」三要素；与现有 `Summarized` mailbox 注释中 `recoverable via file_read` 的措辞一致。

**替代方案**：结构化 JSON 嵌入 summary——被否，summary 是纯文本字段，嵌入 JSON 会让 TUI/web 渲染出现转义噪声。

### D3: `run_script.rs` / `rlm/pipeline.rs` / `save_minimal_transcript` 的 mailbox 接线

**选择**：三处各自实例化 `SubagentResultMailbox::default_location()`（与 `task.rs` 的 `TaskToolConfig` 初始化一致）。

**理由**：`default_location()` 是全局根（`~/.wgenty-code/…` 语义），5 处共用同一恢复根目录，父代理无需知道调用来源即可按路径恢复。这三处都是低频路径（后台脚本/RLM/兜底 transcript），额外一次 `Mailbox::new` 无成本（惰性目录创建）。

**替代方案**：把 mailbox 提升为 5 处共享的进程级单例——被否，超出本修复范围（架构调整），且现有 `task.rs` 已是自持实例模式。

### D4: 500 上限直接删除，不保留配置项

**选择**：删除 `take(500)`，全部交给分层阈值；不引入 `summary_max_chars` 类配置。

**理由**：500 从未是需求，是写死的防御值；分层阈值（4000/8000）已是既有契约。留配置项意味着两条上限并存，运维心智负担。

**替代方案**：`take(500)` → `take(MAX_INLINE_RESULT_LEN)` 机械替换——被否（用户已裁决选项 2 完整分层），且 >8000 场景仍会静默丢失。

### D5: `sanitize_child_result` 的 summary 上限提升至 8000，三档全部原样通过

**选择**：把 `sanitize_child_result` 的 summary 上限从 `MAX_INLINE_RESULT_LEN`（4000）提升至 `MAX_FULL_INLINE_LEN`（8000）——与 `partial_result` 既有上限对称，`ChildResult` 契约字段不变。

**理由**：上游三档中，`Inline` 档（≤4000）与 `Summarized` 档（头部 1500 + 标记块 ≈1600）均在 4000 以下，只有 `Offloaded` 档（4000-8000 全量 inline、无标记）会被 4000 边界截为无标记前缀——那正是本次要消灭的「静默截断」。提升到 8000 后三档全部原样通过 sanitize，「截断在任何交付层必须显式」的 SHALL 与实现完全一致。

**替代方案**：保留 4000 并接受 `Offloaded` 档静默截断——被否（与 delta spec 的 SHALL 自相矛盾，且父代理无从凭 summary 发现落盘副本）。

## Risks / Trade-offs

- [父代理上下文 token 成本上升（500 → 最高 8000 inline）] → 4000-8000 档带落盘副本，`Summarized` 档仍封顶头部摘要；与 mailbox 原始设计意图一致
- [`Summarized` 标记块里的绝对路径暴露宿主目录] → mailbox 路径本就在 `~/.wgenty-code` 下，与现有 content 通道 `Summarized.mailbox_path` 行为一致，无新增暴露面
- [5 处构造点行为漂移（某处漏接线）] → delta spec 场景逐条对应；wiring guard 测试覆盖每个构造点
- [落盘 I/O 在 terminal 构造的关键路径上] → 落盘仅对 >4000 结果发生（长报告本来就是低频事件）；失败降级 inline 不阻塞

## Migration Plan

单 PR 落地，无数据迁移。回滚 = revert commit（mailbox JSONL 是追加写，旧条目不受影响；新写入的 entry 若回滚后无人读取，仅是惰性磁盘残留，`retention_days` 清理机制覆盖）。

## Open Questions

（无——阈值、标记格式、接线模式均已在诊断阶段收敛）
