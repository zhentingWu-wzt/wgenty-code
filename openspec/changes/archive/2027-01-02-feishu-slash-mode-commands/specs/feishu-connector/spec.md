# Spec Delta

## ADDED Requirements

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
