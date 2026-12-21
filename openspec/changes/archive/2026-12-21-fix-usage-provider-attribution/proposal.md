## Why

Usage ledger 的 provider 字段全部记录为 `openai`。根因：归因使用 `resolve_provider(...).name()`（API 协议探测名），该函数只识别 anthropic/openai/deepseek 三种协议，kimi/zhipu/opencode 等 OpenAI 兼容端点全部回落到默认的 `OpenAIProvider`，于是 kimi/zhipu/opencode/中转的调用都被记成 `openai`。

## What Changes

- 新增 `attribution_provider(settings)`：优先从 endpoint host 推导厂商（`vendor_for_host`：deepseek/kimi/zhipu/opencode/openai/anthropic），未识别的主机回落到 `models.active_model.provider`（小写），最后回落到现有协议探测名。
- 流式（`UsageRecorder`）与非流式（`ApiClient::record_usage_if_any`）两条记录路径统一使用该归因。
- 补充单测覆盖 z.ai/kimi/未知主机中转三种场景。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。修复归因字段取值，不改变验收场景。

## Impact

- `src/usage/mod.rs`：归因函数与 `UsageRecorder::from_settings_with_ledger`。
- `src/api/mod.rs`：非流式 `record_usage_if_any` 的 provider 取值。
- 历史已写入的 `openai` 行不回填（无可靠映射），仅新调用生效。
