# Tasks

## 1. 配置与身份

- [x] 1.1 `src/config/services.rs`：`FeishuConnectorConfig` 新增 `#[serde(default)] pub admin_users: Vec<String>`；`Default` 保持空。验证：配置单测（默认解析 `admin_users == []`；JSON 解析含 `admin_users: ["ou_admin"]` 往返一致）。
- [x] 1.2 `src/daemon/state.rs`：`connector_config_fingerprint_of` 的规范化 JSON 加入排序后的 `admin_users`；`connector_specs` 传入 `admin_users`（如有需要）。验证：指纹单测——仅 `admin_users` 变化时 fingerprint 不同；`allow_users` 排序同样稳定。
- [x] 1.3 `src/daemon/connectors/identity.rs`：`IdentityMap` 增加 `admin_users: HashSet<String>`（`new` 增参数或新构造函数，更新所有调用点）与 `pub fn is_admin(&self, user_id: &str) -> bool`；`build_context`（`connectors/mod.rs`）传 `cfg.admin_users`。验证：单测——admin 列表含 user → true；空 admin_users → false；`allow_users` 中但不在 `admin_users` → false；`*` 不通配。

## 2. 会话映射与模式写入

- [x] 2.1 `src/daemon/connectors/session_map.rs`：`SessionMapEntry` 增加 `#[serde(default)] pub requested_by: Option<String>`；新增 `pub async fn entries_for_user(&self, platform: &str, user_id: &str) -> Vec<SessionMapEntry>`（筛选 `platform` 匹配且 `requested_by == Some(user_id)`）；`context.rs` 两处构造 `SessionMapEntry` 时写入 `msg.user_id`（旧文件字段缺失 → None，`--all` 跳过）。验证：单测——往返读写保留/缺省字段；`entries_for_user` 只返回该用户该平台条目；旧格式（无 `requested_by`）load 不报错。
- [x] 2.2 抽取/复用读取当前 mode 的小 helper（如 `context.rs` 内 `current_mode_snapshot(state, sid) -> (RootPermissionMode, bool)`，与 `permission_mode_snapshot` 语义一致），供 `/status` 与 `/mode` 查询使用。验证：单测——session 有 override 时返回 override 且 is_override=true；否则返回全局/项目默认且 false。

## 3. `/mode` 与 `/help` 命令

- [x] 3.1 `src/daemon/connectors/context.rs`：`ReservedCommand` 增加 `Mode(ModeArgs)` 与 `Help`；`parse_reserved_command` 支持 `/mode`（无参）、`/mode <mode>`、`/mode --all <mode>`、`/mode <mode> --confirm`、`/mode --all <mode> --confirm`（flag 顺序不敏感，未知 flag/多余 token 容忍或回用法）；`/help`。验证：单测覆盖所有形式、大小写、前缀不匹配（`/modes`、`/modex` 不命中）、未知命令仍透传（`/comet build` → None）。
- [x] 3.2 `handle_command` 实现 `Help`：回复列出 `/new` `/status` `/stop` `/needs` `/model` `/mode` `/help` 及用法（命令表单一来源）。验证：单测——`/help` 回复包含全部命令字样与 `/mode yolo --confirm` 提示。
- [x] 3.3 `handle_command` 实现 `Mode`：
  - 门禁：`!self.identity.is_admin(&msg.user_id)` → 回复无权限，不改变模式。
  - 无参数 → 回复当前 mode（含 override 来源）。
  - 无映射且非 `--all` → 提示先发消息或 `/new`（不创建 session）。
  - 非法 mode → 回复可用模式列表。
  - `yolo` 无 `--confirm` → 提示需 `/mode yolo --confirm`，不切换。
  - 默认/`--all` 调用 `set_session_mode_internal`；批量逐条成功/失败计数回报。
  - `--all` 且无绑定会话时仍需工作（从 `entries_for_user` 取）。
  验证：单测（复用 `context.rs` 测试 harness）——非 admin 拒绝；admin `/mode` 显示；admin `/mode accept_edits` 生效；`/mode yolo` 拒绝、`/mode yolo --confirm` 生效；`/mode --all accept_edits` 改多个会话且不改他人/其他平台；无映射提示不建会话；非法模式提示。
- [x] 3.4 `/status` 回复追加当前 permission mode（复用 2.2 helper）。验证：单测——会话有 override/默认时 `/status` 文本含对应 mode。

## 4. 文档与集成验证

- [x] 4.1 更新 `docs/CONNECTORS.md`：新增 `/mode`（含 `admin_users` 门禁、`yolo --confirm`、`--all`）与 `/help` 说明，以及 `admin_users` 配置示例与安全说明。验证：文档内容与实现一致（人工检查）。
- [x] 4.2 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test --lib connectors` 全绿。验证：命令输出无 error/warning。
- [x] 4.3 集成行为验证：daemon 启 connector（测试 harness）——admin 在飞书（fake sink）/`handle_inbound` 路径发送 `/mode accept_edits` 后，`state.effective_permission(session_id)` 反映新 mode；`/mode yolo --confirm` 同理；非 admin 不改变。验证：新增 `tests/integration/connectors.rs` 或 `context.rs` harness 用例通过。
- [x] 4.4 `openspec validate feishu-slash-mode-commands --strict` 通过。验证：命令输出 valid。
