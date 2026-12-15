# fix-usage-provider-attribution 验证报告

## 结论

| 维度 | 结果 |
| --- | --- |
| Completeness | 3/3 tasks 完成 |
| Correctness | 归因优先级（host 厂商 → active group → 协议名）有单测覆盖 |
| Coherence | 流式 `UsageRecorder` 与非流式 `ApiClient` 同一归因函数 |

## 证据

- TDD：先写 `attribution_provider` 两个单测（编译失败 RED），实现后通过（GREEN）。
- `cargo test --lib usage::`：38 通过。
- `cargo test --lib api::`：74 通过。
- `cargo test --lib teams::subagent_loop`：39 通过。
- `cargo test --lib daemon::run_loop::tests`：63 通过（合并后含新用例）。
- `cargo fmt -- --check`：通过。
- 改动仅 2 个代码文件：`src/usage/mod.rs`、`src/api/mod.rs`。

## 已知限制

- 历史已写入的 `provider="openai"` 行不做回填（无可靠映射），仅新调用按厂商归因。
