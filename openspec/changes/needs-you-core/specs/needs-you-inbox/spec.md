# Spec Delta

## Purpose

跨 session 的待人工决策收件箱：agent 在无人值守时提出的提问与权限审批被持久化、可重启恢复、在任何客户端可见并回答。

## ADDED Requirements

### Requirement: Pending items are persisted

当 `ask_user_question` 或策略 `Ask` 审批开始等待人工决定时，系统 SHALL 在收件箱中写入一条 `pending` 条目，包含唯一 `id`（即 `request_id`）、`kind`（`question` / `permission`）、`session_id`、所属项目、人可读 `summary`、回答所需的 `payload` 与 `created_at`。存储 MUST 位于用户数据目录下单一文件，文件权限 MUST 为 0600，写入 MUST 采用临时文件 + 原子替换。`permission` 条目的 `payload.command` SHALL 只保留命令摘要（截断），不得写入完整命令行中的潜在敏感片段。

#### Scenario: 提问阻塞时写入收件箱

- **WHEN** server-side loop 调度 `ask_user_question` 并开始等待
- **THEN** 收件箱新增一条 `kind == "question"`、`status == "pending"` 的条目
- **AND** `payload` 含问题全文与选项列表，足以在另一客户端原样渲染

#### Scenario: 权限审批阻塞时写入收件箱

- **WHEN** 子代理工具调用经策略解析为 `Ask` 且升级到用户
- **THEN** 收件箱新增一条 `kind == "permission"`、`status == "pending"` 的条目
- **AND** `summary` 为 `human_summary`，`payload` 含工具名、路径、风险等渲染所需字段

### Requirement: Inbox survives daemon restart

daemon 启动时 SHALL 读取收件箱并把所有 `pending` 条目重新注册为可见的待办项。重启后对某条目的回答 SHALL 被接受（幂等），回答结果 SHALL 写入条目的 `resolution` 并标记为 `resolved`；系统 SHALL NOT 因原等待者已丢失而拒绝回答。

#### Scenario: 重启后仍能看到待答问题

- **WHEN** 一个 `ask_user_question` 正在阻塞时 daemon 重启
- **THEN** 任一客户端读取收件箱 SHALL 看到该问题仍为 `pending`
- **AND** 客户端可据此渲染与原始一致的提问卡片

#### Scenario: 重启后补答被接受

- **WHEN** 用户对重启前遗留的 `pending` 提问提交答案
- **THEN** resolve 端点返回成功（非 404）
- **AND** 条目变为 `resolved` 并记录 `resolution`
- **AND** 答案作为该 session 的下一条用户输入上下文提供给后续 turn（SHALL NOT 尝试唤醒已不存在的旧 turn）

### Requirement: Resolved items are retained then pruned

已解决条目 SHALL 保留 7 天（自 `resolved_at` 起），由周期清理任务删除；`pending` 条目 SHALL 永不因时间过期被删除。

#### Scenario: 已解决条目过期清理

- **WHEN** 清理任务运行且某条目 `resolved_at` 早于 7 天前
- **THEN** 该条目被删除
- **AND** 其他 `pending` 条目不受影响

### Requirement: Inbox list and count endpoints

系统 SHALL 提供 `GET /api/v1/needs-you`（支持 `status=pending|resolved|all` 与可选 `session_id` 过滤，按 `created_at` 降序）与 `GET /api/v1/needs-you/count`（返回 `pending` 数量）。两个端点 MUST 位于受保护路由。

#### Scenario: 列出全部待办

- **WHEN** 客户端请求 `GET /api/v1/needs-you?status=pending`
- **THEN** 返回全部 session 的 `pending` 条目
- **AND** 每条含 `id / kind / session_id / project / summary / payload / created_at`

#### Scenario: 未读计数

- **WHEN** 客户端请求 `GET /api/v1/needs-you/count`
- **THEN** 返回 `{ "pending": <n> }`

### Requirement: Inbox changes are broadcast

条目新增、解决、清理时系统 SHALL 在全局事件流发布 `NeedsYouChanged { id, kind, status, session_id, summary }` 事件；客户端重连后 SHALL 通过重读列表端点对齐，不依赖事件重放。

#### Scenario: 新提问实时推送

- **WHEN** 某 session 的 agent 发起 `ask_user_question`
- **THEN** 全局流订阅者收到 `status == "pending"` 的 `NeedsYouChanged`
- **AND** Web 顶栏未读数 +1，TUI 面板即时出现该条目

#### Scenario: 回答后事件同步

- **WHEN** 任一客户端回答了一条提问
- **THEN** 全部订阅者收到 `status == "resolved"` 的 `NeedsYouChanged`
- **AND** 其他客户端上该条目从待办列表移除

### Requirement: Clients can act on inbox items

TUI SHALL 提供 `/needs-you` 面板列出 `pending` 条目并能跳转到对应 session；Web SHALL 在顶栏提供未读计数与列表入口。选择某条目时 SHALL 打开与实时场景一致的提问/权限弹窗（复用 `QuestionModal` / `PermissionModal` 或 TUI 等价物），回答走既有 resolve 端点。

#### Scenario: TUI 从面板回答

- **WHEN** 用户在 TUI 打开 `/needs-you` 并选择一条 `permission` 条目
- **THEN** 弹出该审批的结构化弹窗
- **AND** 用户选择 Allow/Deny 后条目变为 `resolved`

#### Scenario: Web 从顶栏回答

- **WHEN** Web 顶栏显示未读数且用户点击展开列表后选择一条 `question`
- **THEN** 显示该问题的完整选项卡片
- **AND** 用户选择后条目从列表消失、未读数减一
