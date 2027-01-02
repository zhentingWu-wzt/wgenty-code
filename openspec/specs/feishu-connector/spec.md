# feishu-connector Specification

## Purpose
飞书/Lark 平台 connector：经长连接订阅消息事件、以应用身份回复、以卡片承载提问与审批。

## Requirements

### Requirement: Feishu connector uses an outbound long connection

启用后 connector SHALL 以 `app_id` / `app_secret`（经 `env:`/`file:` 间接引用）向飞书开放平台建立 **WebSocket 长连接**，订阅 `im.message.receive_v1` 与卡片交互回调；daemon MUST NOT 为此开放任何入站端口。凭证解析失败 SHALL 记录错误且不启动连接，daemon 其余功能不受影响。

#### Scenario: 出站长连接建立

- **WHEN** `enabled == true` 且凭证可解析
- **THEN** daemon 启动日志显示 `feishu connector connected`
- **AND** `connector status` 报告 `connected`

#### Scenario: 凭证缺失不致命

- **WHEN** `app_secret_ref` 指向的环境变量不存在
- **THEN** daemon 正常启动，日志记录 `feishu connector: app_secret_ref unresolved`
- **AND** 其他 connector 与 daemon 功能不受影响

### Requirement: Group chats require a mention; DMs do not

群聊消息 SHALL 仅在 @机器人 时处理；私聊消息 SHALL 直接处理。回复 SHALL 发送到与入站消息相同的 chat，并在有 `thread_id`（话题）或被回复消息时 SHALL 以回复该消息的形式发送以维持线程。

#### Scenario: 群聊 @ 触发

- **WHEN** 允许的群中用户发送 `@bot 帮我看下 CI`
- **THEN** 消息进入该群的映射 session
- **AND** 回复出现在同一群

#### Scenario: 群聊未 @ 忽略

- **WHEN** 允许的群中用户发送不含 @机器人 的消息
- **THEN** 不触发 run
- **AND** 审计记录 `status == "ignored_no_mention"`

### Requirement: Long replies are chunked and formatted

回复 SHALL 以飞书 `post` 或 `interactive`（markdown）消息发送；单条超过 4000 字符时 SHALL 分段发送并保持顺序；代码块 SHALL 使用卡片 markdown 元素渲染。

#### Scenario: 长回复分段

- **WHEN** agent 回复 9000 字符
- **THEN** IM 依次收到 3 条消息且拼接后与原文一致

### Requirement: Card actions resolve pending items

提问卡片的选项按钮 SHALL 携带 `request_id` 与选项值；审批卡片的 Approve/Deny SHALL 携带 `request_id` 与 `approved`。点击后 connector SHALL 调用对应 resolve 端点并更新卡片（成功 → "已回答"/"已批准"/"已拒绝"；409 → "已处理"；404 → "已过期"）。

#### Scenario: 按钮点击回答

- **WHEN** 用户点击提问卡片上的选项 B
- **THEN** connector 调用 `POST /interactions/<request_id>/resolve` 携带选项 B 的值
- **AND** 卡片更新为"已回答：B"

### Requirement: Bot identity is resolved for mention detection

connector SHALL 在启动时以应用凭证向飞书 `bot/v3/info` 获取并缓存机器人自身的 `open_id`，用于判定群聊消息是否 @机器人。获取失败 SHALL NOT 阻断连接，但 SHALL 记录告警并降级为「消息含 mention 即视为 @机器人」的宽松判定。

#### Scenario: 自动获取 bot open_id

- **WHEN** connector 启动且凭证有效
- **THEN** connector 缓存 bot 的 `open_id`
- **AND** 群聊消息仅在 `mentions[].id.open_id` 等于该 `open_id` 时视为 @机器人

#### Scenario: 获取失败降级

- **WHEN** `bot/v3/info` 请求失败
- **THEN** connector 仍建立长连接并记录告警
- **AND** 群聊消息按「存在任何 mention 即视为 @机器人」处理

### Requirement: Multi-select questions use a form submission

多选提问卡片 SHALL 以表单形式提供多选控件与提交按钮；提交后 SHALL 把选中项按 `", "` 拼接作为答案 resolve 该提问，并把卡片更新为已回答。

#### Scenario: 多选提交

- **WHEN** 多选提问卡片中用户勾选 JSON 与 YAML 并提交
- **THEN** connector 以 `"JSON, YAML"` 调用提问 resolve
- **AND** 卡片更新为已回答

### Requirement: Reconnect with backoff

长连接断开时 connector SHALL 以指数退避重连（初始 1s，上限 60s，成功后重置）；`reconnects` 计数经 `connector status` 可见。飞书要求的心跳/ping SHALL 按协议发送，超时未收到 pong 视为断开。

#### Scenario: 断线重连

- **WHEN** 与飞书的 WebSocket 被对端关闭
- **THEN** connector 在退避后重连
- **AND** `connector status` 的 `reconnects` 增加

### Requirement: Admin users gate permission mode changes

飞书 connector 配置 SHALL 支持 `integrations.connectors.feishu.admin_users`（open_id 列表，缺省为空数组）。`admin_users` 为空时 SHALL 视为无人可执行 `/mode`；`allow_users` 仅决定谁可以对话，MUST NOT 自动授予管理员权限。修改 `admin_users` SHALL 使 connector 配置指纹变化并热重启生效。

#### Scenario: 缺省 admin_users 无人可切 mode

- **WHEN** 配置未设置 `admin_users` 且用户发送 `/mode accept_edits`
- **THEN** 拒绝执行并回复无权限

#### Scenario: 配置 admin_users 后可切 mode

- **WHEN** `admin_users` 含该用户 open_id 且该用户发送 `/mode accept_edits`
- **THEN** 该会话 permission mode 切换到 `accept_edits`

#### Scenario: 修改 admin_users 触发配置生效

- **WHEN** 运行中修改 `settings.json` 的 `admin_users`
- **THEN** connector 配置指纹变化并热重启，新的管理员名单立即生效
