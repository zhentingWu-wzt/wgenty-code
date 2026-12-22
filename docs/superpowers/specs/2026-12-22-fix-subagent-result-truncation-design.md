---
comet_change: fix-subagent-result-truncation
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-22-fix-subagent-result-truncation
status: final
---

# Design Doc: fix-subagent-result-truncation

## 问题与目标

子代理最终回复在 `ChildTerminal` 构造点被 `chars().take(500)` 硬截断且无标记，导致长报告（审查明细、诊断报告）静默丢失，并曾引发误诊。目标：5 个交付构造点统一走 mailbox 分层语义，截断显式且可恢复。动机与范围详见 OpenSpec 产物（canonical）：`openspec/changes/fix-subagent-result-truncation/`。

## 技术方案

### 新增 `tiered_summary`（`src/teams/subagent_mailbox.rs`）

```
tiered_summary(subagent_type, description, session_id, content) -> String
```

三档分层，复用现有常量（不改）：

| 档位 | 条件 | 返回 | 落盘 |
|------|------|------|------|
| `Inline` | len ≤ 4000（`MAX_INLINE_RESULT_LEN`） | 全量 | 否 |
| `Offloaded` | 4000 < len ≤ 8000（`MAX_FULL_INLINE_LEN`） | 全量 | 是 |
| `Summarized` | len > 8000 | 头部 1500（`SUMMARY_HEAD_LEN`）+ 标记块 | 是 |

落盘复用现有 `store()` JSONL entry 格式（同一 mailbox 根、同一 `SubagentResultMailbox` 实例方法），落盘失败降级为全量 inline 并 `tracing::warn!`（与 `offload_if_large` 的降级契约一致：完整性优先于 token 控制）。

### 标记块格式（`Summarized` 档专用）

```
…[truncated at {content_len} chars — full result at {mailbox_path}; read with file_read]
```

`Offloaded` 档不加标记（内容完整，无信息丢失）。父代理（LLM）可从标记解析出「文件存在 + 工具 + 动作」三要素；`file_read` 是其既有工具。

### 五个交付构造点接线

| 位置 | 截断点 | 改法 |
|------|--------|------|
| `src/tools/meta/task.rs:1179/1194/1198` | Completed summary / Failed message / partial_result | `take(500)` → `tiered_summary`（mailbox 实例已有，`self.mailbox`） |
| `src/tools/meta/run_script.rs:274/281` | Completed summary / Failed message | 替换 + 新建 `SubagentResultMailbox::default_location()` |
| `src/tools/meta/rlm/pipeline.rs:511/795` | Completed summary（Ok 分支） | 替换 + mailbox 接线 |
| `src/tools/meta/rlm/pipeline.rs:514/798`（Err 分支） | 静态 `"sub-task failed"` 丢弃真实内容 | **设计裁决：Err 分支同样走 `tiered_summary`，用真实错误内容（`full_message` 语义）替代静态串** |
| `src/tools/meta/task/transcript.rs` | `save_minimal_transcript` summary | 替换 + mailbox 接线 |
| `src/teams/subagent_loop.rs:1004`（`attempt_model_fallback`） | 模型回退成功后的 `ChildResult.summary` | `take(500)` → `tiered_summary`（`default_location()`，5 处第 5 个交付层） |

### 变更的部分

- `sanitize_child_result` 的 summary 上限提升至 `MAX_FULL_INLINE_LEN`（8000，与 `partial_result` 既有上限对称）——三档（`Inline` / `Offloaded` / `Summarized`）均原样通过，不再二次截断

### 不变的部分

- `ChildResult` 契约字段集（`summary: String`）——分层语义表达在文本内
- `<child-results>` JSON 格式、TUI/web 渲染层
- `offload_if_large`（content 通道）原行为

## 边界与并发

- **不变式**：`SUMMARY_HEAD_LEN(1500) + 标记块(~100) ≈ 1600 < MAX_INLINE_RESULT_LEN(4000) ≤ MAX_FULL_INLINE_LEN(8000)`，三档进入 `sanitize_child_result` 均不被二次截断；测试固化
- **`Offloaded` 档**：4000-8000 全量 inline + 落盘副本，无标记（内容完整、无信息丢失），经 sanitize（上限 8000）原样送达父代理
- **落盘 I/O**：仅 len > 4000 触发（长报告低频）；失败降级 inline 不阻塞 terminal 构造
- **并发**：mailbox JSONL 是追加写（文件名含 uuid），多子代理并发落盘不互踩；与 content 通道共用同一机制
- **UTF-8 边界**：沿用 `chars().take()` 语义（与现有 `SUMMARY_HEAD_LEN` 处理一致），无字节切半风险

## 测试策略

（用户裁决：单测 + 不变式，非 exhaustive）

1. `tiered_summary` 单测 4 例：三档返回形态 + 堵目录降级（全量 inline + 不 panic）
2. 不变式测试：`Summarized` 档产出总长 ≤ `MAX_INLINE_RESULT_LEN`
3. 端到端：>500 且 ≤4000 报告 → `<child-results>` summary 全量；>8000 → 摘要 + 标记 + 落盘文件内容可读回
4. 全量回归：`cargo test`（lib + integration）+ `cargo clippy -- -D warnings` + `cargo fmt -- --check`

## 风险与缓解

- [父代理 token 成本上升（500 → 最高 8000）] → `Summarized` 档封顶 ~1600；与 mailbox 原始设计意图一致
- [5 处接线漂移] → delta spec 场景逐点对应测试矩阵
- [标记块路径暴露宿主目录] → 与 content 通道 `Summarized.mailbox_path` 行为一致，无新增暴露面
- [既有测试断言 500 截断] → 任务 3.1 专项排查更新为分层语义断言

## 回滚

单 PR revert。mailbox JSONL 追加写，旧条目不受影响；新写入 entry 若无人读取仅是惰性磁盘残留，`retention_days` 清理机制覆盖。
