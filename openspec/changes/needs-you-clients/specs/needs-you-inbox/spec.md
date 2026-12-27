# Spec Delta

## Purpose

TUI 与 Web 客户端渲染并回答 Needs you 收件箱：列出 pending、实时未读数、点击打开弹窗并回答。

## ADDED Requirements

### Requirement: Clients render and answer the inbox

系统 SHALL 在 TUI 与 Web 各提供一个收件箱面板，列出 `pending` 条目（`kind` / `session_id` / `summary` / `created_at`）并显示实时未读数。面板 SHALL 通过 `GET /needs-you` 与 `GET /needs-you/count` 获取数据，并在收到 `NeedsYouChanged` 事件时失效重读。点击条目 SHALL 反序列化 `payload` 并打开与实时场景相同的提问/权限弹窗；回答 SHALL 调用 core 的 resolve 端点并遵循同一 409 语义。IM connector 的回答路径与本地面板等价的，互不占先。

#### Scenario: Web 未读数与回答

- **WHEN** 收件箱新增一条 `pending` 条目
- **THEN** Web 顶栏 bell 的未读数加一并可点击展开列表
- **AND** 点击条目打开对应弹窗，回答后该条目变为 resolved、未读数减一

#### Scenario: TUI 面板与跳转

- **WHEN** 存在 `pending` 条目时用户执行 `/needs-you`
- **THEN** 面板列出所有 pending 条目，状态栏显示数量徽标
- **AND** 回车跳转对应 session 并弹出与实时场景相同的提问/权限弹窗

#### Scenario: 事件驱动刷新

- **WHEN** 面板打开期间收到 `NeedsYouChanged` 事件
- **THEN** 列表与未读数经 `GET` 端点重读后保持一致（不错误残留 resolved/pruned 条目）
