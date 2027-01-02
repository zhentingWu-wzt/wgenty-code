# Design

## Context

- 保留命令入口在 `src/daemon/connectors/context.rs`：`parse_reserved_command` 把文本解析为 `ReservedCommand`（已有 `New/Status/Stop/Needs/Model`），`ConnectorContext::handle_command` 分发。`/mode`、`/help` 需要接入同一处。
- 会话 permission mode 通过 `crate::daemon::handlers::set_session_mode_internal(state, session_id, mode)` 落库（与 HTTP `POST /api/v1/permission-mode` 共用 `apply_session_mode`），创建 connector 会话时也走它。
- connector 配置在 `src/config/services.rs` 的 `FeishuConnectorConfig`；`build_context`（`connectors/mod.rs`）构造 `ConnectorContext` 持有 `IdentityMap` 与 `permission_mode`。配置变更经 `connector_config_fingerprint_of`（`daemon/state.rs`）+ settings watcher 触发 `reconcile_connectors` 热重启。
- 会话映射 `SessionMap` 持久化 `sessions.json`，有 `get` / `insert` / `by_session`，但**没有**「按 connector 列出全部条目」的方法；`--all` 需要新增。

## Goals / Non-Goals

**Goals:**
- 在既有保留命令框架内加入 `/mode`（查询/切换/批量/二次确认）与 `/help`，行为由 `admin_users` 门禁保护。
- 管理员名单随配置热更新生效；复用既有 `set_session_mode_internal` 不新增写路径。
- 保持非管理员、空 `admin_users` 时 fail-closed。

**Non-Goals:**
- 不改变 Propose 门禁、审批缓存或 `propose:` 规则语义。
- 不支持切换到 `plan`（connector 会话 plan mode 是既有 Non-Goal）。
- 不改 Web/TUI 的 mode 切换。

## Decisions

### D1 `admin_users` 作为独立配置字段，而非复用 `allow_users`

`FeishuConnectorConfig` 新增 `#[serde(default)] pub admin_users: Vec<String>`。
- 理由：`allow_users` 是「谁可以对话」，admin 是「谁能提权」，混用会让白名单内任何人可切 mode。
- 缺省空 → `IdentityMap::is_admin` 恒 false（fail-closed）。
- 替代方案：把 `allow_users` 当管理员 —— 被否决，与提案安全模型冲突。

### D2 管理员判定放在 `IdentityMap`

`IdentityMap` 增加 `admin_users: HashSet<String>` 与 `pub fn is_admin(&self, user_id: &str) -> bool`。
- `build_context` 从 `cfg.admin_users` 传入；`IdentityMap::new` 增加第四个参数（或新增构造器）。考虑改动所有调用点（含测试），统一更新。
- 判定只按 `msg.user_id`（open_id）精确匹配，`*` 不特殊处理（管理员名单不接受通配）。
- 替代方案：在 `handle_command` 里直接读 settings —— 被否决，会让热更新路径与运行中的 `IdentityMap` 不一致，且测试隔离更差。

### D3 `/mode` 解析为结构化参数

`ReservedCommand` 增加：
```
Mode(ModeArgs)
Help
```
其中 `ModeArgs { mode: Option<String>, all: bool, confirm: bool }`，或等价枚举（`Show` / `Set { mode, all, confirm }`）。
- 解析规则：`/mode` → Show；`/mode --all <mode>` → Set{all:true}；`/mode yolo --confirm` / `/mode --all yolo --confirm` → Set{confirm:true}。参数顺序不敏感（先收集 flag 再取首个非 flag token）。
- 未知 flag 或多余 token → 返回用法提示而不是误判。
- 替代方案：把整串参数交给 handler 自行解析 —— 被否决，解析逻辑应可单测（`parse_reserved_command` 现有测试风格）。

### D4 `yolo` 需 `--confirm`，且不限 `--all`

- 规则：`mode == yolo` 且 `confirm == false` → 回复「需要 `/mode yolo --confirm`」，不改模式。
- 其余 `normal|accept_edits|propose` 直接生效。
- 其它值 → 回复可用模式列表。
- `--all` 与 `yolo + --confirm` 组合允许（批量提权）：由 admin 显式确认即可。
- 理由：提案要求「connector 会话最高只到 accept_edits；yolo 需显式 admin_users + 二次确认」。由于 admin_users 是独立门禁，`yolo --confirm` 已满足双向约束。

### D5 `--all` 的作用域实现

- `SessionMap` 新增 `pub async fn entries_for_user(...)` 无法从映射直接知道「user 拥有」，因为 `SessionMapEntry` 无 user 字段。
- 方案：在 `SessionMapEntry` 增加 `#[serde(default)] pub requested_by: Option<String>`（首次创建时写入 `msg.user_id`；旧文件为 None）。`--all` 取 `requested_by == user_id && platform == self.platform` 的条目。
- 旧条目（`requested_by = None`）不参与 `--all`（保守），只影响默认当前 session。
- 替代方案：按 chat 归属推断 —— 被否决，SessionMap 只有 chat_id 无 owner 概念。
- 影响：`SessionMapEntry` 结构体字段变更需更新所有构造点（`context.rs` 两处 + 测试）。

### D6 写入复用 `set_session_mode_internal`

- `/mode` 成功后调用 `set_session_mode_internal(state, &sid, mode)`（`RootPermissionMode`），与 HTTP `/permission-mode` 和创建时应用同一路径（含版本 bump 与 `ModeChanged` 广播），Web/TUI 会同步看到。
- 批量 `--all` 逐条调用；单条失败记录 warn 并在回复中报告成功/失败数。
- 替代方案：直接写 `permission_modes` store —— 被否决，会绕过持久化与广播。

### D7 `/help` 输出从同一份命令表生成

- 用一个常量/函数生成命令列表（`/new`, `/status`, `/stop`, `/needs`, `/model`, `/mode`, `/help`）供 `/help` 回复与测试共用，避免两处漂移。

### D8 `/status` 补充 mode

- 现有 `/status` 回复 `会话 X 运行中/空闲`；追加当前 permission mode（查询用 `state.effective_permission(&sid)` 或 `permission_modes` + override）。实现时读取与 `get_permission_mode` 一致的快照逻辑（可抽小 helper）。

### D9 `admin_users` 纳入配置指纹

- `connector_config_fingerprint_of` 的规范化 JSON 增加 `admin_users`（排序后）。
- 修改 `admin_users` 触发 fingerprint 变化 → 热重启 → 新 `IdentityMap` 生效。已有 `profile: permission_mode` 同路径，添加字段零额外机制。

## Risks / Trade-offs

- [旧 `sessions.json` 无 `requested_by`] → `--all` 跳过旧条目；用户可 `/new` 重建或单独 `/mode` 当前会话。文档说明。
- [`admin_users` 区分大小写、非通配] → 配置需填精确 open_id；文档/回复里给明确提示。
- [批量 `--all` 中途部分失败] → 逐条报告成功/失败，不整体回滚（模式切换幂等，可重试）。
- [热重启导致连接短暂断开] → 已有 fingerprint 机制通用行为，非本次新增风险。
- [权限错误匹配] → 所有 `/mode` 参数解析失败均回用法提示，不泄露内部状态；仅 admin 能进 handler。

## Migration Plan

- 纯增量配置：`admin_users` 缺省空数组，旧配置不变行为（但 `/mode` 不可用，符合预期）。
- 回滚：移除字段与命令分支即可；已切换的会话 mode 存在 `permission_override`，无需迁移。
- 无数据库/文件格式破坏性变更（`SessionMapEntry.requested_by` 为 `#[serde(default)]` 可选字段）。
