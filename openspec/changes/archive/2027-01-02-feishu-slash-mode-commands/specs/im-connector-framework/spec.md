# Spec Delta

## MODIFIED Requirements

### Requirement: Reserved slash commands in the IM

框架 SHALL 处理以下保留命令且不送入 session：`/new`（新建并绑定 session）、`/status`（当前 session 是否有活跃 run 及 permission mode）、`/stop`（取消当前 run）、`/needs`（列出该 session 关联的 pending Needs you 条目数与摘要）、`/model [provider/name]`（查看或切换该会话模型）、`/mode [args]`（查看或切换该会话的 permission mode）、`/help`（列出保留命令）。其他 `/` 文本 SHALL 透传给 session。

#### Scenario: /new 新建 session

- **WHEN** 用户发送 `/new`
- **THEN** 新 session 被创建并替换该 chat 的映射
- **AND** 回复确认

#### Scenario: /stop 取消

- **WHEN** session 有活跃 run 且用户发送 `/stop`
- **THEN** 调用 cancel，IM 收到"已取消"

#### Scenario: /help 列出命令

- **WHEN** 用户发送 `/help`
- **THEN** 回复列出 `/new` `/status` `/stop` `/needs` `/model` `/mode` `/help` 及各自用法

#### Scenario: 未知斜杠命令透传

- **WHEN** 用户发送 `/comet build`
- **THEN** 该文本作为普通消息进入 session，而非被框架拦截

## ADDED Requirements

### Requirement: Permission mode slash command is admin-gated

`/mode` SHALL 仅在发送者位于 connector 配置的 `admin_users` 内时执行；`admin_users` 为空时 SHALL 拒绝所有 `/mode` 调用并回复无权限。`allow_users` 仅决定谁可以对话，MUST NOT 被视为管理员。`/mode` 无参数 SHALL 回复当前会话的 permission mode（含是否为会话级 override）。

#### Scenario: 非管理员被拒绝

- **WHEN** 不在 `admin_users` 内的 allowlist 用户发送 `/mode accept_edits`
- **THEN** 权限模式不变
- **AND** 回复说明无权限执行 `/mode`

#### Scenario: 管理员查询当前模式

- **WHEN** `admin_users` 内的用户发送 `/mode`
- **THEN** 回复当前会话的 permission mode 及来源（会话 override / 全局默认）

### Requirement: Mode switching caps at accept_edits and requires confirmation for yolo

connector 会话 SHALL 只允许切换到 `normal`、`accept_edits`、`propose` 三种模式；`yolo` SHALL 必须由 `admin_users` 成员以 `/mode yolo --confirm` 显式二次确认后才生效，缺少 `--confirm` 时 SHALL 提示需确认且不切换。不允许的模式值 SHALL 返回用法提示且不改变当前模式。

#### Scenario: yolo 缺少确认被拒绝

- **WHEN** 管理员发送 `/mode yolo`
- **THEN** 当前模式保持不变
- **AND** 回复提示需要 `/mode yolo --confirm` 二次确认

#### Scenario: yolo 二次确认生效

- **WHEN** 管理员发送 `/mode yolo --confirm`
- **THEN** 当前会话切换到 `yolo`

#### Scenario: 非法模式被拒绝

- **WHEN** 管理员发送 `/mode crazy`
- **THEN** 当前模式保持不变
- **AND** 回复列出可用模式

### Requirement: Mode switching scope defaults to current session with --all batch

`/mode <mode>` SHALL 只修改当前 chat 映射的 session；`/mode --all <mode>` SHALL 批量修改该发送者拥有的全部 connector 会话。未绑定会话时执行 `/mode` SHALL 回复先发消息或 `/new` 的提示，且 MUST NOT 创建 session。

#### Scenario: 默认只改当前会话

- **WHEN** 管理员在当前 chat 发送 `/mode accept_edits`
- **THEN** 只有当前 chat 映射的 session 的 permission mode 变为 `accept_edits`
- **AND** 其他 chat 映射的 session 保持不变

#### Scenario: --all 批量修改

- **WHEN** 管理员发送 `/mode --all accept_edits`
- **THEN** 该发送者全部 connector 会话的 permission mode 变为 `accept_edits`

#### Scenario: 无会话时提示绑定

- **WHEN** 用户在尚未建立映射的 chat 发送 `/mode`
- **THEN** 回复提示先发一条消息或 `/new`
- **AND** 不创建新 session
