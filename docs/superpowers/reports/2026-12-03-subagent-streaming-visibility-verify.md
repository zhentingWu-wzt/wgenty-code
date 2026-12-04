# Verification Report: subagent-streaming-visibility

**Date**: 2026-12-03
**Mode**: full（14 tasks / 3 capabilities / 38 files +2282−67）
**Result**: PASS（1 WARNING 记录在案，无 CRITICAL）

## Summary Scorecard

| Dimension    | Status |
|--------------|--------|
| Completeness | tasks 14/14 `[x]`；3 capabilities 全部 Requirement 有实现证据 |
| Correctness  | Requirement 实现 M/N：全对照；Scenario 覆盖：全部有测试断言（含 2 轮 final fix 补强） |
| Coherence    | OpenSpec design ↔ Design Doc D1-D7 ↔ 实现一致；Round 1 修了 fallback 措辞后 D4 已同步 |

## Completeness（14/14）

| tasks.md 项 | 实现证据 |
|---|---|
| 1.1 streaming 配置 | 2e534389（SubagentLimits.streaming，serde 默认 true + template + README ×2） |
| 1.2 配置三态测试 | 2e534389（subagent_streaming_defaults_true_and_parses_false） |
| 1.3 trace 载荷 | 313e746e（TraceEvent.text_delta + from_progress 映射 + web 类型） |
| 1.4 SSE/WS 验证 | 6283f617（ws push 帧级断言 ×2：非终态含 delta、终态无键） |
| 1.5 全量测试 | 2346→2128 lib / 221 integration / 338 web 全绿 |
| 2.1 RoundObserver | db865f2e（on_text_delta 默认空实现，仅子代理 observer 实装） |
| 2.2 StreamStyle 可配置 | cdd2b475（assembly_stream_style：true→false / false→true，非重言测试） |
| 2.3 delta 桥接 | bcebee0e（LoopHooks::emit 白名单：ContentDelta→节流→observer；其余丢弃） |
| 3.1 progress 字段 | db865f2e（#[serde(default)] text_delta，16 构造点补 None） |
| 3.2 节流聚合 | ee8269c3（DeltaThrottle 250ms/200chars 双阈值 + 4 测试）+ bcebee0e 接线 |
| 3.3 TraceSink 映射 | 313e746e（非终态透传、终态 None、skip_serializing_if） |
| 3.4 SSE/WS 透传 | 313e746e + 6283f617（端点零改动，事件即普通 trace 字段） |
| 4.1 TUI 渲染 | f12d81a7（状态栏末尾 ~80 chars 摘要 + 聚焦视图 live 流 + 终态收口，15 新测试） |
| 4.2 Web 折叠+展开 | 0ec70e0e（liveText 增量合并 + LiveTextCard 折叠/展开 + 终态 result 权威收口，10 新测试） |
| 5.1 端到端 | 6283f617（WS delta 帧集成验证；手动 SSE 观察由帧级断言替代） |
| 5.2 全量测试 | 本报告"测试现状"节 |
| 5.3 README 容量公式 | b1b1b3bb 前置提交（max_concurrent_llm_requests 计费说明更新） |

## Correctness（Scenario 核对）

3 个 capability 全部 Scenario（含 final fix 修正后的 fallback 语义）逐条有实现 + 测试断言：

- **流式默认/并发闸计费**：assembly_stream_style + README 公式；闸语义未改（D6）
- **实时转发/终态快照并存**：bcebee0e 白名单 + db865f2e 终态 emit 传 None
- **脱敏**：delta 为正文直通（非参数，不涉 redact_params 键值）；Task 5 审查判定合规，trace 管线不变
- **非流式回退（Round 1 修正后语义）**：连接级失败→complete_non_stream 完成当前轮（stream_fallback_on_connect_failure_completes_non_stream）；mid-stream 重试耗尽→维持失败+提示（stream_mid_failure_after_deltas_fails_round）
- **配置关闭**：assembly_stream_style(false) + NullEventSink observer:None 双保险（assembly_streaming_config_flips_prefer_non_stream 非重言断言）
- **reasoning 不转发**：hooks 丢弃 ReasoningDelta（loop_.rs:1173 emit → NullEventSink `_ => {}`）
- **状态栏摘要/WS 等价**：f12d81a7 / 6283f617

## Coherence

- OpenSpec design.md D1-D6 ↔ Design Doc D1-D7 ↔ 实现：一致（D4 经 Round 1 修正后如实）
- Build 阶段 spec 增量（fallback 措辞修正）：Design Doc D4 已同步记录 ✅
- Pattern consistency：新代码沿用仓库既有模式（LoopHooks 结构、TraceSink 映射、zustand store、组件测试风格）

## Issues

### CRITICAL
无。

### WARNING（接受记录）
1. **TUI SubagentTree.upsert delta 帧整帧覆盖**：delta 事件 `messages:[]` 会覆盖 TUI 树节点既有 messages（`rebuild` 时可能灌入聚焦视图）。web 侧不受影响（messages 走轮询 API）。**用户已明确接受**（final review 决策点），归后续 change 处理。
2. **Flaky 测试（非本 change）**：`daemon::handlers::tests::await_task_group_delivers_ready_group_without_waiting` 在 verify 期间偶发失败 1 次；复现 6 次全过（该文件不在本 change diff 内，最后触达为 change 之前提交）。判定为时序敏感的既有 flaky，建议后续观察/加 retry 容忍。

### SUGGESTION
- `chars().count()`（Unicode 字符）与测试 `s.len()`（bytes）阈值语义差异（ASCII 一致，多字节下 200 chars ≠ 200 bytes）——记录备查。

## Final Assessment

无 CRITICAL。2 WARNING（均已记录接受理由与影响范围）。**Ready for archive**（with noted improvements）。
