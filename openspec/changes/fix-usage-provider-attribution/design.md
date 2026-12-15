## Context

`UsageRecorder` 与 `ApiClient` 都用协议探测名（openai/anthropic/deepseek）作为账本 provider。配置里真正的厂商信息在两处：provider group 的 host（`vendor_for_host` 可映射 opencode/kimi/zhipu/deepseek/openai/anthropic）和 `models.active_model.provider`（group key，对自建中转是唯一可靠线索）。

## Goals / Non-Goals

**Goals:**

- 流式与非流式记录使用同一个厂商归因函数。
- 已知厂商 host 直接映射；未知 host 用 active_model group key（小写）；两者皆无时保持协议名。

**Non-Goals:**

- 不回填历史 `openai` 行。
- 不改 pricing 查找逻辑（`normalize_provider` 已处理 zhipu→zai 等别名）。

## Decisions

归因优先级：`vendor_for_host(main.endpoint_base_url())` → `active_model.provider`（小写）→ `effective_provider`（现状）。host 优先是因为 subagent tier 端点可能与 active_model 不同组，host 是实际请求目标，最不易错。

## Risks / Trade-offs

- [自建中转且 active_model 缺失时退化为 "openai"] → 与现状一致，不劣化。
- [group key 大小写] → 统一小写，pricing 归一化不受影响。
