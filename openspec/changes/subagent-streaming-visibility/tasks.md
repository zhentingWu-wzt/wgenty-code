## 1. 配置与流式开关

- [x] 1.1 `SubagentLimits`（`src/config/agent.rs`）新增 `streaming: bool` 字段，serde 默认 `true`；模板 `settings.json.template` 与 README/README.zh 配置表同步（含并发闸容量公式说明）
- [x] 1.2 单测：默认 true / 显式 false / 旧 settings.json 省略字段时反序列化兼容（`src/config/tests.rs`）

## 2. 运行时流式化

- [ ] 2.1 `RoundObserver`（`src/agent/runtime/ports.rs`）新增默认空实现 `on_text_delta(&self, delta: &str)`；既有实现者零改动验证（编译 + 既有测试）
- [ ] 2.2 `StreamStyle::subagent()` 翻转 `prefer_non_stream` 为可配置：`src/teams/subagent_loop.rs:1354` 装配点按 `settings.agent.subagent.streaming` 构造（false 时恢复旧值）；`stream_max_retries`/超时设置透传不变（守 `subagent_runtime_inherits_stream_resilience_settings` 测试）
- [ ] 2.3 共享 loop（`src/agent/runtime/loop_.rs`）在流式路径把 `ContentDelta`/`ReasoningDelta` 桥接到 `RoundObserver::on_text_delta`（经 EventSink 的事件分发不新增子代理侧放行，见 design D2）；`StreamStyle` 增加对应 gating 字段（如 `forward_deltas`）避免主 agent 路径行为改变

## 3. 进度事件与 trace 载荷

- [ ] 3.1 `SubagentProgress`（`src/progress.rs`）新增 `#[serde(default)] text_delta: Option<String>`；构造点补 `None`；终态 `text_snapshot` 语义与既有测试不变
- [ ] 3.2 `SubagentObserver` 实现 `on_text_delta`：250ms / 200 字符节流聚合后发非终态 `SubagentProgress`（delta 事件 `text_snapshot=None`）；单测覆盖节流与聚合逻辑
- [ ] 3.3 `TraceSink::from_progress`（`src/teams/trace_sink.rs`）映射 delta 事件为非终态 trace 事件（新 delta 载荷，`result=None`），过既有脱敏管线；单测覆盖 delta 载荷与脱敏
- [ ] 3.4 SSE 端点/WS push 透传 delta 事件：`src/daemon/handlers.rs` 无需新端点，验证集成测试 `tests/integration/daemon_ws_push.rs` 扩展 delta 场景

## 4. UI 渲染

- [ ] 4.1 TUI 子代理状态栏/聚焦视图渲染实时文字增量（增量 append，终态收口替换快照）；非流式 fallback 下保持轮次边界快照（对应 spec 场景）
- [ ] 4.2 Web 前端（`web/src/**`）子代理节点/聚焦视图消费 delta 事件类型（`web/src/api/types.ts` 补类型）；增量渲染 + 终态收口；长文字折叠交互按实现时判断（design Open Question）

## 5. 验证与收口

- [ ] 5.1 端到端验证：开 streaming 派发一个子代理，SSE/WS 观察 delta 事件流；关 streaming 验证回退行为（轮次边界快照）
- [ ] 5.2 全量测试：`cargo test`（重点 `subagent_*`、`loop_tests`、`trace_sink`、`daemon_ws_push`）+ web 侧构建/测试
- [ ] 5.3 README/README.zh 更新：子代理流式说明、`agent.subagent.streaming` 与 `max_concurrent_llm_requests` 容量关系
