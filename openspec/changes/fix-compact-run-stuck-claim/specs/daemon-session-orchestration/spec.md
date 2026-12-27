# Spec Delta

## Purpose

手动 compact（`POST /sessions/:id/compact`）占用会话的 run claim 直到摘要完成。摘要依赖外部模型，必须有界且可取消，否则一次慢速或卡死的总结会把会话永久锁在 409 `already has an active run`。

## ADDED Requirements

### Requirement: 手动 compact 有界且可取消

daemon SHALL 为每次手动 compact 的摘要阶段设置上限；超过上限或收到取消时 MUST 结束该 turn、发布终结事件、保留原始 history 并释放会话的 run claim。上限 MUST 低于 Web 客户端对该端点的 watchdog，使 daemon 的结构化结果先于客户端超时到达。

#### Scenario: 摘要卡死时到达上限自动释放

- **WHEN** 手动 compact 的摘要请求在 daemon 侧上限内未返回
- **THEN** daemon 发布 `phase_changed(thinking)` 与带 `reason: "timeout"` 的 `turn_error`
- **AND** `POST /compact` 返回 200、`compacted: false`、`reason: "timeout"`
- **AND** 原始 history 不变，会话 run claim 已释放，后续 `POST /run` 可直接 claim

#### Scenario: 用户 Stop 解锁卡住的 compact

- **WHEN** 手动 compact 正在等待摘要，用户对该会话调用 `POST /sessions/:id/cancel`
- **THEN** 该 turn 在有界时间内结束，`POST /compact` 返回 `compacted: false`、`reason: "cancelled"`
- **AND** 原始 history 不变，会话 run claim 已释放

#### Scenario: 客户端 watchdog 超时提示 daemon 仍在压缩

- **WHEN** Web 客户端对 `POST /compact` 的 watchdog 先于 daemon 到期
- **THEN** 客户端显示的提示 SHALL 说明 daemon 可能仍在压缩、可等待重试或按 Stop 释放会话
- **AND** 不得把该超时呈现为普通传输错误

#### Scenario: daemon 结构化中止原因不被当作无需压缩

- **WHEN** `POST /compact` 返回 `compacted: false` 且 `reason` 为 `cancelled` 或 `timeout`
- **THEN** Web 客户端将其呈现为"压缩已中止、history 保留"
- **AND** 不落入"无需压缩"的良性提示分支
