# Design

## Context

`needs-you-core` 已交付：`NeedsYouStore`（持久化收件箱）、`GET /api/v1/needs-you`（列表）、`GET /api/v1/needs-you/count`（未读数）、`NeedsYouChanged` 全局事件、`payload` 为 `QuestionPayload` / `StructuredApproval` 的可反序列化 JSON、两个 resolve 端点（含 store 兜底）。

前端现状：
- Web 端 `web/src/hooks/usePermissionTrace.ts` 经 `trace_hub` 收实时 `question_pending`/权限事件，`GET /tools/pending-permissions` 补捞权限；`QuestionModal`/`PermissionModal` 已有弹窗与回答逻辑。
- TUI 经 `AppEvent::PermissionRequired` / `ServerPermissionRequired` 弹窗；状态栏可显示徽标。

## Goals / Non-Goals

**Goals:**
- TUI 与 Web 各有"看到所有待我决定的事"的入口，未读数实时。
- 点击条目复用现有弹窗回答，走 core 的 resolve 端点。
- 与 IM connector 的回答互不冲突（同一 resolve 端点、同一 409）。

**Non-Goals:**
- 不改 core 的存储/端点/事件。
- 不做条目转派、筛选之外的高级检索。
- 不做 IM 内面板（属 `im-connector-framework-feishu`）。

## Decisions

### D1. 数据获取 = core 端点 + 事件驱动刷新

**选择**：面板初始 `GET /needs-you?status=pending` + `GET /needs-you/count`；订阅 `NeedsYouChanged` 事件增量刷新（pending→resolved/pruned 移除、新 pending 插入）。断线重连后重读 GET 端点对齐（沿用 core 的事件契约）。

**理由**：core 已定义"live-only、重连后重读 GET"语义，客户端无需自建同步逻辑。

### D2. 打开条目 = 反序列化 payload 推入现有弹窗

**选择**：`payload` 反序列化为 `QuestionPayload` / `StructuredApproval`，推入现有弹窗 store（Web：`pushQuestion` / permissions store；TUI：构造 `AppEvent::ServerPermissionRequired` 等价事件）。回答调现有 resolve 端点。

**理由**：零新 UI 交互路径；core 已保证 payload 可反序列化。

### D3. TUI 状态栏徽标与 `/needs-you` 命令

**选择**：状态栏在 `count_pending > 0` 时显示数量徽标；`/needs-you` 打开面板列出 pending（kind/session/summary/created_at），回车跳转对应 session 并触发与实时场景相同的弹窗。

**理由**：与 TUI 现有命令/面板模式一致；不引入新交互范式。

## Risks / Trade-offs

- [事件刷新与手动刷新竞态导致列表闪烁] → 事件只触发"失效重读"，不做增量 patch；重读由 core 端点保证一致。
- [超时权限条目已无 waiter，点击后 resolve 返回的语义] → core 的 store 兜底保证返回 200 并标记 resolved；面板对超时权限条目显示"原请求已超时"提示。

## Migration Plan

纯前端新增，无数据迁移。core 的端点与事件已就绪（依赖 `needs-you-core` 先归档）。
