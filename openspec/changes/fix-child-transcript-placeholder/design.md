# Design: fix-child-transcript-placeholder

## Context

见 proposal。占位桩位于 coordinator，但真实读取不需要穿过 coordinator——`DaemonState.transcript_store`（SSE 冷启动回放的共享连接）已可达，且 `resolved.target` 与 transcript 主键 id 是同一标识（`build_transcript(bg_node_id, ...)`，bg_node_id = child agent_id）。

## 修复方案（唯一方案）

`get_child_transcript` handler 内，coordinator 授权调用之后：

```rust
let transcript = match state.transcript_store.as_ref() {
    Some(store) => store
        .get_by_id(resolved.target.as_str())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?,
    None => return Err(StatusCode::NOT_FOUND),
};
Ok(Json(serde_json::json!({ "transcript": transcript })))
```

- coordinator 的 `read_transcript` 桩保留不动（其授权调用仍执行——self/direct-child 边界照旧；桩本身后续单独清理，不在本 hotfix 范围）。
- `SubagentTranscript` 已 `Serialize`（含 events），JSON 直出；前端 pre + stringify 兜底已兼容。
- 测试：handler 层无法轻量集成测试（需完整 daemon 起动），以 store 层既有测试 + 手动 curl 验证为主；补一个 store `get_by_id` roundtrip 断言（若既有覆盖不足）。

## 取舍

- 不动 coordinator（避免向纯内存授权层注入持久化依赖，保持抽象边界）；handler 直连 store 与"daemon handlers 直连 state 资源"既有模式一致。
- 不做 CLI call-tree 渲染复用（前端 JSON 直出已可读；渲染优化留后续）。
