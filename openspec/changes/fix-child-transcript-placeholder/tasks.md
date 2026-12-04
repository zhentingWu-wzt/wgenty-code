## 1. 修复

- [x] 1.1 `get_child_transcript`（src/daemon/handlers/agents.rs:399-436）：保留 `read_transcript` 授权调用（忽略桩返回值），接 `state.transcript_store.get_by_id(resolved.target.as_str())`——None store 或未命中 → 404；成功返回完整 transcript JSON
- [x] 1.2 `cargo build` + 相关测试（store get_by_id roundtrip 既有覆盖确认）+ 手动 curl 验证真实子代理 id 返回完整 JSON（含 events）

## 2. 收尾

- [x] 2.1 根因消除检查：桩返回字符串不再出现在该端点响应中
- [x] 2.2 提交 `fix: wire child transcript endpoint to transcript store`
