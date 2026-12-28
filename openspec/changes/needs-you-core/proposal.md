# Proposal

## Why

无人值守场景下，agent 的 `ask_user_question` 与策略 `Ask` 审批必须"**等得到人**"。目前 `InteractionBridge`（`src/daemon/interaction_bridge.rs`）与 `PermissionBridge`（`src/teams/permission_bridge.rs`）都是**纯内存**：daemon 重启即丢；提问没有列表端点（`pending()` 注释写明"for a future list endpoint"），Web/TUI 刷新后一个阻塞中的问题可能再也无人看见，turn 永久挂起；权限审批虽有 `GET /tools/pending-permissions` 补捞，但 `PermissionBridge` 默认超时后**拒绝**（fail closed），睡眠/离线期间无人应答会导致任务被静默否定。参考 `docs/design/2026-12-27-orca-bots-reference.md` Phase A.3。

## What Changes

- **Needs you 收件箱**：新增持久化的待办项存储 `~/.wgenty-code/needs-you.json`，统一承载两类条目——`question`（来自 `InteractionBridge`）与 `permission`（来自 `PermissionBridge`）。每项含 `id / kind / session_id / project / summary / payload / created_at / resolved_at / resolution`。
- **写入时机**：bridge 注册 pending 时写入（`pending` 状态）；resolve 时更新为 `resolved` 并记录 `resolution`；已解决项保留 7 天后由既有周期清理任务删除；未解决项永不过期。
- **重启恢复**：daemon 启动时读取 `needs-you.json`，把 `pending` 条目重新注册为可见待办（等待者已丢失的，resolve 时幂等成功并写入 resolution，使 TUI/Web 可以"补答"——补答结果进入该 session 的下一条用户消息上下文，而非直接唤醒旧 turn）。
- **补答投递（verify 阶段修订）**：补答**不经 session 内存消息队列**（深度上限 8、重启即丢），而是作为 `resolved` + `delivered_at` 为空的条目持久保存在收件箱；该 session 下一次 turn 启动时按 `resolved_at` 升序注入模型输入、start save 成功后标记 `delivered_at`。未投递条目永不过期；7 天保留期自 `delivered_at` 起算。
- **读取端点**：`GET /api/v1/needs-you?status=pending|resolved|all&session_id=`；`GET /api/v1/needs-you/count`（未读数）。
- **实时推送**：全局事件流新增 `NeedsYouChanged { id, kind, status, session_id, summary }` 事件（`daemon-event-stream` 的全局信封），前端据此刷新列表。
- **回答复用现有端点**：`POST /interactions/:id/resolve` 与 `POST /tools/resolve-permission` 不变，resolve 后额外更新收件箱。
- **不变**：bridge 的阻塞语义、409 重复 resolve 语义、`trace_hub` 推送、`/tools/pending-permissions` 端点。

> **范围说明（2026-12-27 拆分）**：本 change（`needs-you-core`）只交付核心存储、bridge 接入、读取端点与变更事件。TUI 侧栏与 Web 面板等客户端 UI 拆分到后续 change `needs-you-clients`，不属于本 change。IM connector（`im-connector-framework-feishu`）将直接消费本 change 的端点与事件。

## Capabilities

### New Capabilities

- `needs-you-inbox`: 跨 session 的待人工决策收件箱——pending 条目持久化、重启可恢复、全局列表/计数端点、变更事件广播、TUI/Web 可见并可回答。

### Modified Capabilities

- `daemon-event-stream`: 全局事件流新增 `NeedsYouChanged` 事件种类；沿用单调 `seq` 与"重连后重读 GET 端点对齐"的契约。
- `server-interaction-tools`: 「Interaction resolve endpoint」补充——resolve 幂等语义扩展到"等待者已不在但收件箱有 pending 记录"的情形，此时 SHALL 返回 200 并把答案写入该 session 的下一条用户消息上下文，而非 404。
- `subagent-tool-permissions`: 补充场景——`PermissionBridge` 超时前若收件箱存在该 `request_id` 的 pending 记录，超时后条目 SHALL 保留在收件箱中（不因 bridge 超时删除），人仍可补答。

## Impact

- **后端**：新增 `src/daemon/needs_you.rs`（存储 + 清理 + 启动恢复）；`interaction_bridge.rs`、`teams/permission_bridge.rs` 增加 pending/resolved 回调钩子（避免 `teams` 依赖 `daemon`，通过 trait 或 `Arc<dyn NeedsYouSink>` 注入）；`global_events.rs` 新增事件种类；`routes.rs` 新增 2 个端点；`handlers/` 新增对应 handler。
- **数据**：`~/.wgenty-code/needs-you.json`（0600，与 `settings.json` 同目录）；写入用临时文件 + rename 原子替换。
- **风险**：pending 条目含问题文本与工具参数摘要，可能含敏感内容——文件权限 0600，payload 中 `command` 字段只存摘要不存完整命令行（与 `StructuredApproval.command` 现状对比需确认）。
- **客户端 UI**（Web 面板、TUI 侧栏）：拆分到 `needs-you-clients`，不在本 change。
