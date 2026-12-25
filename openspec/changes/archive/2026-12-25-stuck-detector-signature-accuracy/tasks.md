## 1. 检测器

- [x] 1.1 `src/utils/stuck_detector.rs`：`value_fragment` 对 >80 字节的字符串改用 `DefaultHasher` 稳定哈希（短字符串保留原文）；新增 `#[cfg(test)] mod tests`，覆盖：① 两条仅在第 81 字节后不同的 `command` 连续多轮 **不**触发 Abort；② 完全相同的长参数 **仍**触发 Abort；③ 短参数签名与改前一致（`{"path":"a"}` 重复触发 Abort，与 `loop_tests.rs:656` 语义一致）；④ 第 8 次重复返回 `Warn`、第 10 次返回 `Abort`，且文案含工具名与轮次。
  - 审查后追加：⑤ CJK 多字节字符串共享被截断的前缀仍判不同；⑥ 等长但内容不同的数组参数判不同（原 `[len=N]` 折叠漏洞）；⑦ 80/81 字节阈值边界 + 哈希片段带长度前缀；⑧ JSON 字面字符串 `"[1,2]"` 与数组 `[1,2]` 不撞（类型标签）；数组/对象值改为序列化后走 `string_fragment`。
  - 红绿验证：临时还原旧 `value_fragment`，3 个回归测试（长命令前缀 / CJK 前缀 / 等长数组）均 **RED**；恢复后 12 passed 全 **GREEN**。
- [x] 1.2 `src/utils/stuck_detector.rs`：`Warn` / `Abort` 文案附带去重后的工具名列表与重复轮次（保持含 `Stuck in loop` 以维持 `classify_stream_error` 分类）。
- [x] 1.3 验证：`cargo test -p wgenty_code stuck` 全绿（含 `agent::runtime::loop_tests::stuck_detector_aborts_on_repeat`）；`cargo fmt -- --check`、`cargo clippy -p wgenty_code --all-targets -- -D warnings` 零 warning。
  - 实测：8 passed（5 新 + 3 既有）；fmt 零差异；clippy 零 warning。
  - 实现注记：`stale_rounds` 在首次调用为 0、每次相同 +1，故 Abort 实际发生在第 11 次调用（= 10 次重复）；文案改为报 `stale_rounds` 本身（真实重复次数），而非 `+1`。
