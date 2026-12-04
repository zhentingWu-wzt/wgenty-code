## Why

Web 端子代理详情面板的"查看完整 transcript"按钮只显示一行占位文本（`transcript for <uuid> (session xxx): authorized`），无任何实际内容。根因：`AgentCoordinator::read_transcript`（src/agent/coordinator.rs:1215-1228）是占位桩——注释明言"持久化检索在后续任务接线"，但从未接线。而真实 transcript 数据已完整存在于 `~/.wgenty-code/subagent_transcripts.db`（`subagent_transcripts.id` = 子代理 agent_id），且 `DaemonState.transcript_store` 共享连接已在（SSE 冷启动回放使用）。

## What Changes

- `src/daemon/handlers/agents.rs` `get_child_transcript`：coordinator 授权调用保留（授权边界不变），持久化读取直连 `state.transcript_store`——按 `resolved.target`（即 transcript 主键 id）`get_by_id`，返回完整 `SubagentTranscript` JSON（含 events 事件流）。
- store 不可用（None）或 id 未命中时返回 404（与既有授权拒绝同形，不泄漏存在性）。
- 前端零改动（已有 `JSON.stringify` 兜底渲染；结构化 JSON 自然可读）。

## Capabilities

### New Capabilities
（无——行为修复，不新增 capability）

### Modified Capabilities
（无——现有 spec 未对此端点定义验收场景；本次补齐实现而非改 spec）

## Impact

- 仅 `src/daemon/handlers/agents.rs` 一个文件的函数体改动（+测试）。
- 授权语义不变：capability 解析 + coordinator 二次授权照旧；只是授权后的数据来源从桩换成真实存储。
