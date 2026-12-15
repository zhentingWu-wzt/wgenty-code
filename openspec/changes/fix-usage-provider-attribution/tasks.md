## 1. 归因修复

- [x] 1.1 添加 `attribution_provider` 单测（z.ai→zhipu、kimi host→kimi、未知中转+active_model→组名小写、无线索→协议名），先失败。
- [x] 1.2 实现 `attribution_provider` 并接入 `UsageRecorder` 与 `ApiClient::record_usage_if_any`。

## 2. 验证

- [x] 2.1 运行 usage/api 相关 Rust 测试与 fmt。
