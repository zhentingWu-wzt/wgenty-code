# Spec Delta

## Purpose

IM connector 作为 Needs you 的合法回答端：IM 上的回答与 TUI/Web 等价。

## ADDED Requirements

### Requirement: IM clients can answer inbox items

当 Needs you 收件箱（`needs-you-core` change）中的 `question` / `permission` 条目所属 session 由 connector 映射时，connector SHALL 在对应 chat 渲染可回答卡片；按钮回调 SHALL 调用与 TUI/Web 相同的 resolve 端点，SHALL NOT 另建回答通道。回答结果 SHALL 经收件箱的 `NeedsYouChanged` 事件同步到所有客户端。`/needs` 命令 SHALL 列出当前 chat 映射 session 的 pending 条目摘要。

#### Scenario: IM 回答同步到其他端

- **WHEN** 用户在飞书卡片上回答了一个提问
- **THEN** TUI/Web 的 Needs you 面板中该条目变为 resolved
- **AND** agent 收到答案继续运行

#### Scenario: /needs 列出待办

- **WHEN** 用户发送 `/needs`
- **THEN** 回复列出该 session 的 pending 条目数与每条的 kind/summary
