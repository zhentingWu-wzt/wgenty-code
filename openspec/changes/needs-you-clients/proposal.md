# Proposal

## Why

`needs-you-core` 交付了持久化的待人工决策收件箱（存储、读取端点、变更事件），但目前没有任何**本地客户端 UI** 能展示它——TUI 用户看不到"有哪些事等我决定"，Web 用户也没有未读提醒。IM connector（`im-connector-framework-feishu`）会是收件箱的一个前端，但 TUI 与 Web 仍是主要工作界面，需要一个原生入口。本 change 在 TUI 与 Web 各补一个收件箱面板，复用 core 的端点与事件。这是从原 `needs-you-inbox` 拆分出的客户端部分（2026-12-27）。

## What Changes

- **Web 面板**：`web/src/api/types.ts` 新增 `NeedsYouEntry`、`NeedsYouChangedEvent`；`client.ts` 新增 `listNeedsYou(status?, sessionId?)`、`needsYouCount()`；订阅全局事件在收到 `NeedsYouChanged` 时刷新列表/计数。新增 `web/src/features/needs-you/NeedsYouPanel.tsx` + 顶栏 bell（`App.tsx`），列表项点击后把 `payload` 推入现有 `QuestionModal` / `PermissionModal` store；对 `kind == permission` 且原请求已超时的条目显示提示。
- **TUI 面板**：新增 `/needs-you` 命令与面板（列出 pending，显示 kind/session/summary/时间），回车跳转 session 并触发与实时场景相同的弹窗；状态栏显示 pending 计数徽标（>0 时）。`locales/en.ftl`、`zh.ftl` 补文案。
- **不变**：core 的存储、端点、事件、bridge 语义；IM connector 的回答路径（它独立消费同一端点）。

## Capabilities

### New Capabilities

（无新能力域——本 change 向既有 `needs-you-inbox` capability 追加客户端 requirement。）

### Modified Capabilities

- `needs-you-inbox`: 新增「Clients render and answer the inbox」requirement——TUI 与 Web 面板列出 pending 条目、实时未读数、点击打开对应弹窗并回答（复用 core 的 resolve 端点与 409 语义）。

## Impact

- **前端**：`web/src/api/{types,client}.ts`、`web/src/features/needs-you/`、`web/src/App.tsx`；TUI 新增面板与 `/needs-you` 命令、状态栏徽标、`locales/{en,zh}.ftl`。
- **依赖**：`needs-you-core` 的 `GET /needs-you`、`GET /needs-you/count`、`NeedsYouChanged` 事件、`payload` 可反序列化契约。
- **风险**：无后端改动；主要是前端状态同步（事件刷新 vs 手动刷新竞态）与弹窗复用的边界（超时权限条目的展示）。
