# Proposal

## Why

飞书 connector 内的会话目前只能在创建时一次性决定 permission mode（来自 `integrations.connectors.feishu.permission_mode`，缺省 Propose），用户在聊天里无法查看或切换当前会话的权限模式，也不知道有哪些 slash 命令可用。这使 unattended 场景下想临时放宽到 `accept_edits` 必须切到 Web/TUI 操作，且 `yolo` 级别的提权缺少管理员门禁与二次确认。

## What Changes

- 新增飞书 connector 保留命令 `/mode`：查询当前 session 的 permission mode；`/mode <normal|accept_edits|propose>` 切换当前 session；`/mode --all <mode>` 批量切换该用户全部 connector 会话；`/mode yolo` 需要显式 `/mode yolo --confirm` 二次确认。
- 新增保留命令 `/help`，列出框架保留命令及用法。
- 新增配置 `integrations.connectors.feishu.admin_users`（缺省空数组 = 无人可切 mode）。只有 `admin_users` 中的发送者可执行 `/mode`；`allow_users` 只决定谁可以对话，不再等同于管理员。
- connector 会话的 mode 最高只到 `accept_edits`；`yolo` 必须由 `admin_users` 成员带 `--confirm` 触发。
- 新增 `admin_users` 纳入 connector 配置指纹（变更后热重启生效）。
- `/status` 输出补充当前 permission mode，便于用户确认切换结果。

## Capabilities

### New Capabilities

- （无新增 capability；改动落在既有 connector capability 的需求上）

### Modified Capabilities

- `im-connector-framework`: 「Reserved slash commands in the IM」增加 `/mode` 与 `/help` 需求、管理员门禁（`admin_users`）、`yolo` 二次确认与 `--all` 作用域约束。
- `feishu-connector`: 配置需求补充 `admin_users` 字段语义（缺省为空；仅列出的 open_id 可切换 permission mode）。

## Impact

- **配置**：`src/config/services.rs` 的 `FeishuConnectorConfig` 新增 `admin_users: Vec<String>`（serde default）；`src/daemon/state.rs` 的 connector 配置指纹纳入该字段。
- **身份**：`src/daemon/connectors/identity.rs` 新增管理员判定（基于 `admin_users`）。
- **命令**：`src/daemon/connectors/context.rs` 扩展 `ReservedCommand` 与 `parse_reserved_command`，新增 `/mode`、`/help` 分发；`/mode` 经既有 `set_session_mode_internal` 落库。
- **向后兼容**：`admin_users` 未配置时 `/mode` 对所有人返回拒绝提示，既有 `/new` `/status` `/stop` `/needs` `/model` 行为不变；除飞书外的其他平台（当前无）不涉及。
- **安全**：不改变 Propose 的审批模型与缓存语义；`yolo` 需管理员 + `--confirm`；`/mode` 仅在 allowlist 通过后才会到达命令分发。
