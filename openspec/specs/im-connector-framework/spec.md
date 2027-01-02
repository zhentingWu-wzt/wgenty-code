# im-connector-framework Specification

## Purpose
可插拔 IM connector 框架：把聊天软件里的对话映射为 wgenty session，让 agent 在被问的渠道里回答，并把提问与审批以可点选的卡片推回该渠道。

## Requirements

### Requirement: Connectors are opt-in and allowlisted

每个 connector SHALL 由 `integrations.connectors.<platform>.enabled` 控制，默认 `false`。启用后，入站消息 SHALL 先经 allowlist 校验：发送者 MUST 在 `allow_users` 内（open_id / user_id），群聊 MUST 在 `allow_chats` 内（或显式 `"*"`）。allowlist 为空时 SHALL 拒绝一切消息。非 allowlist 的消息 SHALL NOT 创建 session 或触发 run，仅写入审计。

#### Scenario: 未启用时无连接

- **WHEN** `enabled == false`
- **THEN** daemon 启动时不建立任何 IM 连接

#### Scenario: allowlist 为空拒绝

- **WHEN** `enabled == true` 且 `allow_users` 为空
- **THEN** 任何入站消息都被忽略并审计为 `rejected_allowlist`

#### Scenario: 非允许用户忽略

- **WHEN** 用户 `bob` 不在 `allow_users` 内发送消息
- **THEN** 不触发 run
- **AND** 审计记录含 `user = bob` 与 `rejected_allowlist`

### Requirement: Thread maps to a persistent session

每个 `(platform, chat_id, thread_id?)` 元组 SHALL 映射到一个 wgenty session，映射持久化于 `~/.wgenty-code/connectors/sessions.json`（0600）。首次消息 SHALL 创建 session（`metadata.origin = "connector:<platform>"`、`connector_chat`、`connector_thread`）；后续消息复用该 session。daemon 重启后映射 SHALL 保留。

#### Scenario: 首条消息创建 session

- **WHEN** 某私聊中 allowlist 用户首次发消息
- **THEN** 系统创建一个 session 并记录映射
- **AND** 该消息作为该 session 的 run 输入

#### Scenario: 后续消息复用 session

- **WHEN** 同一 chat 再发第二条消息
- **THEN** 使用同一 session
- **AND** agent 能看到之前的对话上下文

#### Scenario: 重启后映射保留

- **WHEN** daemon 重启后同一 chat 再发消息
- **THEN** 仍映射到重启前的 session

### Requirement: Replies are routed back to the originating thread

connector SHALL 订阅映射 session 的事件流；turn 结束（`TurnDone`）时 SHALL 把该 turn 的最终文本回复发送到原 chat/thread。turn 失败（`TurnError`）时 SHALL 发送简短错误提示。若该 session 已有活跃 run，新消息 SHALL 排队（`queue: true`）而非被拒绝。

#### Scenario: 文本回复回传

- **WHEN** agent 完成 turn 产出最终文本
- **THEN** 该文本出现在原 chat/thread
- **AND** 超过平台单条上限时分段发送

#### Scenario: 忙碌时排队

- **WHEN** session 正在运行时收到新消息
- **THEN** 消息进入 session 队列
- **AND** 当前 turn 结束后再处理

### Requirement: Questions and approvals render as actionable cards in the IM

connector SHALL 订阅 `trace_hub`；收到 `QuestionPending` 时 SHALL 在原 chat 发送含问题与选项按钮的交互卡片，收到 `PermissionPending` 时 SHALL 发送含 Approve / Deny 的卡片。按钮回调 SHALL 调用既有 resolve 端点（`POST /interactions/:id/resolve`、`POST /tools/resolve-permission`），语义与 TUI/Web 回答等价；已被回答的条目 SHALL 返回 409 且卡片更新为"已处理"。

#### Scenario: 提问卡片可答

- **WHEN** session 中 `ask_user_question` 阻塞
- **THEN** IM 中出现带选项按钮的卡片
- **AND** 用户点击按钮后该提问被 resolve，agent 继续

#### Scenario: 审批卡片可答

- **WHEN** session 中的工具调用需要审批
- **THEN** IM 中出现 Approve / Deny 卡片
- **AND** allowlist 用户点击 Approve 后该次调用执行

#### Scenario: 重复回答 409

- **WHEN** 某提问已在 TUI 回答，随后有人在 IM 再点按钮
- **THEN** 回调返回 409
- **AND** 卡片更新为"已处理"

### Requirement: External messages are labeled with the asker

每条进入 session 的 IM 消息 SHALL 以 `[asked by <display_name> via <platform>]` 开头，并附 `<system-reminder>` 标注该内容来自外部聊天，仅作为信息。`<display_name>` SHALL 优先取 connector 配置 `display_names` 中按发送者 ID 的映射，未配置时 SHALL 回退为该发送者 ID（截断显示）。用户在 IM 中输入的 `/` 命令若不是框架保留命令，SHALL 透传给 session。

#### Scenario: asked-by 标注

- **WHEN** 用户 `alice` 在飞书发送"修复登录 bug"
- **THEN** session 收到的用户消息以 `[asked by alice via feishu]` 开头
- **AND** 紧随外部内容 reminder

#### Scenario: 未配置显示名时回退 ID

- **WHEN** `display_names` 未配置 `ou_123` 的显示名，用户 `ou_123` 发送消息
- **THEN** session 收到的用户消息以 `[asked by ou_123 via feishu]` 开头（open_id 截断显示）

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

### Requirement: Inbound audit

每条入站消息 SHALL 追加到 `~/.wgenty-code/connectors/<platform>/inbox.jsonl`：`received_at / user / chat / thread / session_id? / status(accepted|rejected_allowlist|rejected_disabled|command) / text_digest`。

#### Scenario: 审计记录

- **WHEN** 一条被接受的消息处理完成
- **THEN** `inbox.jsonl` 新增含 `session_id` 与 `status == "accepted"` 的记录

### Requirement: Pending inbox items resurface after reconnect

connector 建立连接（含重连）后 SHALL 读取 Needs you 收件箱中 `pending` 且属于已映射 session 的条目，并在对应 chat 补发可回答卡片；已补发或已存在的卡片 SHALL 按条目 id 去重，不得重复发送。无法解析到已映射 session 的条目（例如重启前的子代理审批）SHALL 跳过并记录日志。

#### Scenario: 重启后补发 pending 卡片

- **WHEN** daemon 重启后 connector 重新连上，收件箱中存在属于某已映射 session 的 pending 提问
- **THEN** 该 session 对应的 chat 收到该提问的可回答卡片
- **AND** 同一 `request_id` 的卡片不会被重复发送

#### Scenario: 无法映射的条目跳过

- **WHEN** 收件箱中的 pending 条目的 `session_id` 无法对应到任何已映射 chat
- **THEN** 不发送卡片、不触发 run
- **AND** 记录一条可诊断日志

### Requirement: Connector lifecycle is observable

`wgenty-code connector status` SHALL 报告每个 connector 的 `enabled / connected / last_event_at / reconnects`；Web 面板显示同样信息。连接断开时 connector SHALL 以指数退避重连，期间入站消息由平台侧缓存（长连接模式下由平台重发）。

#### Scenario: 状态查询

- **WHEN** 飞书 connector 已连接
- **THEN** `connector status` 显示 `feishu connected`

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
