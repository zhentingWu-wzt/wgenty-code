## 1. Mailbox summary 通道入口

- [x] 1.1 在 `SubagentResultMailbox` 新增 `tiered_summary` 方法：复用三档阈值（4000/8000/`SUMMARY_HEAD_LEN`），`Summarized` 档返回「头部摘要 + `…[truncated at N chars — full result at PATH; read with file_read]`」标记块，`Offloaded`/`Inline` 返回全量；落盘失败降级全量 inline + warn 日志。带单元测试覆盖三档 + 降级
- [x] 1.2 固化不变式测试：`Summarized` 档产出的标记块总长度 ≤ `MAX_INLINE_RESULT_LEN`（保证下游 `sanitize_child_result` 4000 截断永不触发）

## 2. 四个构造点接线

- [x] 2.1 `task.rs` 主路径：Completed summary、Failed message、Failed partial_result 三处 `take(500)` 替换为 `tiered_summary` 调用（mailbox 实例已存在）
- [x] 2.2 `run_script.rs`：两处 `take(500)`（Completed summary / Failed message）替换 + `SubagentResultMailbox::default_location()` 接线
- [x] 2.3 `rlm/pipeline.rs`：Completed summary 处 `take(500)` 替换 + mailbox 接线
- [x] 2.4 `task/transcript.rs::save_minimal_transcript`：summary 处 `take(500)` 替换 + mailbox 接线（兜底 transcript 路径，与主 transcript 的 summary 语义对齐）

## 3. 回归与验证

- [x] 3.1 修复受影响的既有测试（若有对 500 截断行为的断言，更新为分层语义断言）
- [x] 3.2 新增端到端验证：子代理返回 >500 且 ≤4000 的报告 → `<child-results>` summary 全量；>8000 → 摘要+路径标记且落盘文件可读
- [x] 3.3 全量回归：`cargo test`（lib + integration）+ `cargo clippy -- -D warnings` + `cargo fmt -- --check` 全绿
