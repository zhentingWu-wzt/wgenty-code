## 1. 检测器

- [x] 1.1 `src/utils/stuck_detector.rs`：`value_fragment` 对 >80 字符的字符串改用 `DefaultHasher` 稳定哈希（短字符串保留原文）；新增 `#[cfg(test)] mod tests`，覆盖：① 两条仅在第 81 字符后不同的 `command` 连续 10 轮 **不**触发 Abort；② 完全相同的长参数连续 10 轮 **仍**触发 Abort；③ 短参数签名与改前一致（`{"path":"a"}` 重复 10 轮触发 Abort，与 `loop_tests.rs:656` 语义一致）；④ 第 8 轮返回 `Warn`、第 10 轮返回 `Abort`，且文案含工具名与轮次。
- [x] 1.2 `src/utils/stuck_detector.rs`：`Warn` / `Abort` 文案附带去重后的工具名列表与重复轮次（保持含 `Stuck in loop` 以维持 `classify_stream_error` 分类）。
- [x] 1.3 验证：`cargo test -p wgenty_code stuck` 全绿（含 `agent::runtime::loop_tests::stuck_detector_aborts_on_repeat`）；`cargo fmt -- --check`、`cargo clippy -p wgenty_code --all-targets -- -D warnings` 零 warning。
  - 实测：8 passed（5 新 + 3 既有）；fmt 零差异；clippy 零 warning。
  - 实现注记：`stale_rounds` 在首次调用为 0、每次相同 +1，故 Abort 实际发生在第 11 次调用（= 10 次重复）；文案改为报 `stale_rounds` 本身（真实重复次数），而非 `+1`。
