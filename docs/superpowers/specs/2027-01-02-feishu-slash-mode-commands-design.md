---
comet_change: feishu-slash-mode-commands
role: technical-design
canonical_spec: openspec
archived-with: 2027-01-02-feishu-slash-mode-commands
status: final
---

# 飞书 connector 的 `/mode` 与 `/help` 保留命令 技术设计

> Canonical requirements 在 `openspec/changes/feishu-slash-mode-commands/specs/`；
> 本文记录实现设计、已核实的代码事实、取舍与测试策略。

## 1. 目标与边界

在既有 IM connector 保留命令框架内加入 `/mode`（查询/切换/批量/提权确认）与 `/help`，并用 `admin_users` 门禁保护权限模式切换；改动的写入路径全部复用既有 `set_session_mode_internal`，不新增持久化写路径。

本 change 不做：Propose 审批模型/缓存改动、`plan` 模式支持、Web/TUI 的 mode 切换改动、非飞书平台。

## 2. 已核实的代码事实

- 保留命令入口：`src/daemon/connectors/context.rs` 的 `parse_reserved_command`（`ReservedCommand{New,Status,Stop,Needs,Model}`，`split_whitespace` + 首 token `to_ascii_lowercase` 匹配）与 `ConnectorContext::handle_command`（`Arc<Self>`，参数 `state, cmd, key, channel, msg`）。
- 会话映射：`src/daemon/connectors/session_map.rs` 的 `SessionMapEntry { session_id, platform, chat_id, thread_id, created_at, last_used_at, last_message_id }`（`last_message_id` 用 `#[serde(default)]` 向后兼容）；`SessionMap` 有 `load/get/insert/remove/by_session`，**无**按平台或用户列出的方法。构造点：`context.rs` 的 `/new` 分支（约 531 行）与 `handle_inbound` 首条消息建会话（约 433 行），以及若干测试。
- 权限模式写入：`src/daemon/handlers/permissions.rs:401` `pub(crate) async fn set_session_mode_internal(state: &DaemonState, id: &str, mode: RootPermissionMode) -> Result<Value, (StatusCode, Json<Value>)>`，内部 `apply_session_mode` 做锁内定向更新/主 store upsert + `ModeChanged` 广播；已有测试 `set_session_mode_internal_bumps_version_and_persists_override`。
- 模式快照：`handlers/permissions.rs:524` `fn permission_mode_snapshot(state, session_id, session) -> (PermissionModeEntry, bool)` —— 有 `session.permission_override` 返回 `(entry, true)`，否则按 workdir/默认项目 root 取 `state.permission_modes.get(&root)` 并 `false`。目前是 `handlers` 模块私有。
- 身份：`src/daemon/connectors/identity.rs` 的 `IdentityMap::new(allow_users, allow_chats, display_names)`（去空白、滤空串）；调用点：`connectors/mod.rs:141`（`build_context`）、`connectors/feishu/mod.rs:1191`、`connectors/cards.rs:633` 测试夹具，及 `identity.rs` 内单测。
- 配置：`FeishuConnectorConfig`（`src/config/services.rs`）；`src/daemon/state.rs:3423` `connector_config_fingerprint_of` 用 `serde_json::json!` 规范化 `allow_users`/`allow_chats`（已排序）、`display_names`（BTreeMap）、`permission_mode` 等，`settings_change_decision` 据此决定 `reconcile_connectors` 热重启。
- `RootPermissionMode { Normal, AcceptEdits, Yolo, Propose }`（`src/config/agent.rs:146`）。
- `/status` 现有回复：`会话 X 运行中（run Y）` / `会话 X 空闲` / `当前没有绑定会话`；`/model` 无绑定时的既有提示语为「当前没有绑定会话，先发一条消息或 /new」。

## 3. 设计

### 3.1 配置与身份（Admin gate）

**配置字段.** `FeishuConnectorConfig` 增加：

```rust
#[serde(default)]
pub admin_users: Vec<String>,
```

`Default` 保持空数组。`admin_users` 为空 → 无人可执行 `/mode`（fail-closed）。`allow_users` 仍只决定「谁可以对话」。

**身份图.** `IdentityMap` 增加 `admin_users: HashSet<String>` 与：

```rust
pub fn is_admin(&self, user_id: &str) -> bool {
    self.admin_users.contains(user_id)
}
```

- `new` 增加 `admin_users: Vec<String>` 参数（同 `allow_users` 一样 trim + 滤空串），所有调用点（`build_context`、`feishu/mod.rs`、`cards.rs` 测试夹具、`identity.rs` 单测）统一更新。
- 只按 `msg.user_id`（open_id）精确匹配；`*` 不作通配处理。
- `build_context` 传入 `cfg.admin_users.clone()`。

**配置热更新.** `connector_config_fingerprint_of` 的 `normalized` JSON 增加：

```rust
let mut admin_users = cfg.admin_users.clone();
admin_users.sort();
// ...
"admin_users": admin_users,
```

仅 `admin_users` 变化 → 指纹变化 → settings watcher `reconcile_connectors` 热重启 → 新 `IdentityMap` 生效。无新机制。

### 3.2 结构化 `/mode` 解析与 `/help`

```rust
pub enum ReservedCommand {
    New, Status, Stop, Needs,
    Model(Option<String>),
    Mode(ModeArgs),
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModeArgs {
    pub mode: Option<String>,
    pub all: bool,
    pub confirm: bool,
}
```

`parse_reserved_command` 对 `/mode`：
- 首 token 大小写不敏感（沿用现有 `to_ascii_lowercase` 匹配）。
- 剩余 token 收集：`--all` → `all = true`；`--confirm` → `confirm = true`；其它 token 中首个非 flag 作为 `mode`；再出现多余非 flag 或未知 flag → 返回 `Mode(ModeArgs)` 且由 handler 统一回用法提示（不静默丢弃）。参数顺序不敏感。
- 无 token → `Mode(ModeArgs::default())`（查询）。
- `/help` → `ReservedCommand::Help`。
- `/modes`、`/modex` 不命中（精确 token 匹配）；`/comet build` 等未知命令仍返回 `None` 透传。
- `/model` 现有行为不变。

**命令表单一来源.** 新增常量/函数（如 `const COMMAND_USAGE: &[(&str, &str)]` 或 `fn command_usage_text() -> String`），列出 `/new /status /stop /needs /model /mode /help` 及用法；`/help` 回复与单测共用。

```
/new   新建并绑定会话
/status 查看当前会话状态与权限模式
/stop  取消当前 run
/needs 查看待你决定的事项
/model [provider/name] 查看或切换当前会话模型
/mode [mode] | /mode --all <mode> | /mode yolo --confirm 查看或切换权限模式
/help  查看本帮助
```

### 3.3 `handle_command` 的 `Mode` 分支顺序

1. **门禁**：`!self.identity.is_admin(&msg.user_id)` → 回复「无权限执行 /mode（需要管理员）」；不改模式。即使 `admin_users` 为空也走此分支。
2. **解析校验**（先于业务分支，免得非法参数被误当查询）：
   - 未知 flag / 多余 token → 回复用法。
   - `mode` 为 `Some` 且不在 `normal|accept_edits|propose|yolo`（大小写不敏感归一）→ 回复可用模式列表。
   - `mode == yolo` 且 `!confirm` → 回复「yolo 需要 `/mode yolo --confirm` 二次确认」；不切换。
   - `confirm` 搭配非 yolo 合法 mode 可忽略（或同样接受，无副作用）。
3. **查询**（`mode == None`）：需要当前 chat 映射；无映射 → 提示「当前没有绑定会话，先发一条消息或 /new」；有映射 → 用当前 mode helper 输出 `当前权限模式：<mode>（会话级 / 跟随全局默认）`。
4. **`--all` 分支**（`all == true`）：
   - 不要求当前 chat 有映射。
   - `let entries = self.sessions.entries_for_user(&self.platform, &msg.user_id).await;`
   - 为空 → 回复「没有属于你的会话」。
   - 逐条 `set_session_mode_internal(state, &entry.session_id, mode)`，统计成功/失败数，回复「已切换 N 个会话（失败 M）」。逐条失败记 `warn`，不整体回滚。
5. **单会话切换**（`all == false`, `mode == Some`）：
   - 取当前 chat 映射；无 → 提示先发消息或 `/new`，不创建 session。
   - 调用 `set_session_mode_internal(state, &sid, mode)`；错误 → 回复失败原因（`short_reason`）。
   - 成功 → 回复「已切换为 <mode>」。

`yolo` 门禁规则：管理员 + `--confirm` 两者齐备即可（`/mode yolo --confirm` 与 `/mode --all yolo --confirm` 均允许）；非 `--all` 无额外限制。

### 3.4 会话映射支持 `--all`

`SessionMapEntry` 增加：

```rust
#[serde(default)]
pub requested_by: Option<String>,
```

- `context.rs` 两处生产构造点写入 `msg.user_id.clone()`（`/new` 新建与首条消息建会话）。
- 旧 `sessions.json` 无该字段 → `None`，`--all` 跳过（保守；用户可 `/new` 或单会话 `/mode`）。
- `SessionMap` 新增：

```rust
pub async fn entries_for_user(&self, platform: &str, user_id: &str) -> Vec<SessionMapEntry>
```

筛选 `entry.platform == platform && entry.requested_by.as_deref() == Some(user_id)`。

### 3.5 当前 mode 查询 helper（`/status` 与 `/mode` 共用）

`handlers/permissions.rs` 的 `permission_mode_snapshot` 目前私有且需要 `Session` 参数。在 `context.rs` 内增加异步小 helper：

```rust
async fn current_mode_snapshot(
    state: &Arc<DaemonState>,
    sid: &str,
) -> (crate::permissions::PermissionModeEntry, bool) {
    let session = state.resolve_session(sid).await.map(|(_, s)| s);
    // 语义等价于 permission_mode_snapshot: 有 override → (entry, true)
    // 否则按 workdir/默认项目 root 从 state.permission_modes 取 (entry, false)
}
```

实现时尽量直接调用/暴露 `permission_mode_snapshot`（例如 `handlers/permissions.rs` 中提供 `pub(crate) async fn permission_mode_snapshot_for(state, sid)`），避免复制一份取 workdir 的逻辑导致漂移；`/status` 与 `/mode` 查询共用它。

- `/status` 在既有文本后追加 `（权限模式：<root_mode>）`（或 `，权限模式：<mode>`），需在 session 存在时读取。
- 无会话时 `/status` 保持「当前没有绑定会话」不变。

### 3.6 数据流

```
飞书消息 → allowlist check(IdentityMap) → parse_reserved_command
  ├─ Mode(args) → handle_command:
  │     is_admin? ──No──▶ 无权限回复
  │     args 校验 ──invalid──▶ 用法/模式列表
  │     yolo && !confirm ──▶ 提示 --confirm
  │     all? ──▶ sessions.entries_for_user(platform, user)
  │                └─▶ 逐条 set_session_mode_internal(state, sid, mode)
  │     否则 ──▶ sessions.get(key) → set_session_mode_internal(state, sid, mode)
  └─ Help → command_usage_text() 回复
```

批量/单条写入走 `set_session_mode_internal` → `apply_session_mode` → 锁内 `permission_override` upsert + 版本 bump + `ModeChanged` 广播（Web/TUI 同步）。

## 4. 取舍与风险

- **旧 `sessions.json` 无 `requested_by`** → `--all` 跳过；文档说明，用户可 `/new` 重建或单会话 `/mode`。
- **`admin_users` 精确匹配、区分大小写、不接受通配 `*`** → 与 `allow_users` 的 `*` 语义明确区分；文档/回复给出提示。
- **`--all` 中途部分失败** → 逐条报告成功/失败数，不整体回滚（模式切换幂等，可重试）。
- **配置热重启** → 修改 `admin_users` 触发 connector 重连的既有通用行为，非新增风险。
- **`permission_mode_snapshot` 可见性** → 若不抽为 `pub(crate)`，则 helper 复制取 workdir 逻辑有漂移风险；采用抽 `pub(crate)` 方案。
- **`/status` 文本变化** → 既有测试若做精确字符串断言需同步更新；追加而非替换，保持前缀兼容。
- **`allow_users` 与 `admin_users` 关系**：管理员仍需在 `allow_users` 内才能到达命令分发；`admin_users` 只是额外的 `/mode` 门禁。

## 5. 测试策略

- `identity.rs`：`is_admin`（命中/空名单/allow_users 但非 admin/`*` 不通配/空白过滤）；`IdentityMap::new` 新参数在各调用点编译通过。
- `session_map.rs`：`requested_by` 往返读写；旧格式无字段 load 为 `None`；`entries_for_user` 只返回该平台该用户条目。
- `services.rs`：`admin_users` 默认空；JSON 往返。
- `state.rs`：`connector_config_fingerprint_of` 对 `admin_users` 变化敏感，排序稳定。
- `context.rs`（`parse_reserved_command`）：`/mode`、`/mode accept_edits`、`/mode --all accept_edits`、`/mode yolo --confirm`、`/mode --all yolo --confirm`、flag 顺序、未知 flag、`/modes` 不命中、`/comet build` 透传、`/help`。
- `context.rs`（`handle_command` harness）：非 admin 拒绝；admin 查询；admin 单会话切换生效；`yolo` 无 confirm 拒绝 / 有 confirm 生效；`--all` 改多个且不改他人/其他平台；无映射提示不建 session；非法模式；`/help` 含全部命令；`/status` 含 mode。
- 集成：`handle_inbound` + fake sink 路径验证 `state.effective_permission(session_id)` 反映切换结果（含非 admin 不变）。
- 收尾：`cargo fmt`、`cargo clippy --all-targets -- -D warnings`、`cargo test --lib connectors`、`openspec validate feishu-slash-mode-commands --strict`。

## 6. 迁移与回滚

- 纯增量配置：`admin_users` 缺省空数组，旧配置行为不变（`/mode` 不可用）。
- `SessionMapEntry.requested_by` 为 `#[serde(default)]` 可选字段，旧文件兼容。
- 回滚：移除字段/命令分支即可；已切换的会话 mode 以 `permission_override` 持久化，无需迁移。
