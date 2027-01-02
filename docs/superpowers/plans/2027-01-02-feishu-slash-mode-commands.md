---
change: feishu-slash-mode-commands
design-doc: docs/superpowers/specs/2027-01-02-feishu-slash-mode-commands-design.md
base-ref: 43f17ed9c3a66b3b8166ebdee11926e211873554
archived-with: 2027-01-02-feishu-slash-mode-commands
---

# 飞书 connector `/mode` 与 `/help` 保留命令 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在既有 IM connector 保留命令框架内交付 `/mode`（查询 / 单会话切换 / `--all` 批量 / `yolo --confirm` 二次确认）与 `/help`，并用新配置 `admin_users` 门禁保护权限模式切换，写入路径全部复用既有 `set_session_mode_internal`。

**Architecture:** 配置层给 `FeishuConnectorConfig` 加 `admin_users` 并纳入 `connector_config_fingerprint_of`（复用既有 settings watcher → `reconcile_connectors` 热重启链路，零新机制）；身份层 `IdentityMap` 增加 `admin_users` 集合与 `is_admin`；会话映射层 `SessionMapEntry` 增加 `requested_by` 并提供 `entries_for_user(platform, user_id)` 支撑 `--all`；命令层把 `ReservedCommand` 扩展为 `Mode(ModeArgs)` 与 `Help`，`parse_reserved_command` 做结构化解析（未知 flag / 多余 token 不丢弃），`handle_command` 按「门禁 → 参数校验 → 查询 → 批量 → 单会话」顺序分发，写入复用 `handlers::set_session_mode_internal`；读取当前 mode 复用抽为 `pub(crate)` 的 `permission_mode_snapshot_for`，`/status` 追加同一份快照。

**Tech Stack:** Rust 2021、tokio、axum 0.7、serde/serde_json、chrono、`async-trait`、`tempfile`（测试）；无新 crate 依赖、无 Cargo 变更。

**设计文档：** `docs/superpowers/specs/2027-01-02-feishu-slash-mode-commands-design.md`（canonical spec：`openspec/changes/feishu-slash-mode-commands/specs/`；任务边界：`openspec/changes/feishu-slash-mode-commands/tasks.md`，13 项 / 4 组；背景：`proposal.md`、`design.md`）。

## Global Constraints

- **无新依赖、无 Cargo.toml 变更**；不新增持久化写路径——`/mode` 的一切写入都必须走 `crate::daemon::handlers::set_session_mode_internal(state, id, mode)`（它已含锁内定向更新 / upsert + 版本 bump + `ModeChanged` 广播）。
- **fail-closed 门禁**：`admin_users` 为空 → 任何人执行 `/mode` 都回「无权限」。`allow_users` 只决定「谁能对话」，**MUST NOT** 被当作管理员；`admin_users` 精确匹配 `msg.user_id`（open_id），**区分大小写、`*` 不作通配**。
- **`yolo` 双约束**：必须是 admin **且** 带 `--confirm`（`/mode yolo --confirm` 与 `/mode --all yolo --confirm` 都允许）；缺 `--confirm` 时提示且**不改模式**。
- **允许的模式值只有** `normal` | `accept_edits` | `propose` | `yolo`（比较大小写不敏感，落库用 `RootPermissionMode` 枚举）。不支持的 `plan`、拼写错误、未知 flag、多余 token 一律回用法提示且不改模式。
- **作用域**：`/mode <mode>` 只改当前 chat 映射的 session；`/mode --all <mode>` 只改 `platform == self.platform && requested_by == Some(user_id)` 的条目。**无映射时 `/mode` 不得创建 session 或映射**。
- **命令解析不得静默丢弃参数**：未知 flag / 多余 token 必须落到 `ModeArgs` 并被 handler 回成用法提示（而不是被忽略、也不是让它变成查询）。
- **保留命令必须是精确首 token 匹配**：`/modes`、`/modex`、`/helper` 不命中；`/comet build`、`hello /new`、`/` 仍返回 `None` 透传进 session。`/new` `/status` `/stop` `/needs` `/model` 既有行为不变。
- **前向/向后兼容**：`SessionMapEntry.requested_by` 与 `FeishuConnectorConfig.admin_users` 都必须 `#[serde(default)]`；旧 `sessions.json`（无 `requested_by`）load 后为 `None`，`--all` 保守跳过它，且**不在 touch/读取路径回填** `requested_by`。
- **不改的东西**：Propose 审批模型与 `propose_cache` 语义、`plan` 模式支持、Web/TUI 的 mode 切换 UI、非飞书平台。
- **`/status` 是追加不是替换**：无绑定时的「当前没有绑定会话」保持不变；有绑定时在既有文本**后**追加 `（权限模式：<mode>）`，因此 `src/daemon/connectors/context.rs` 里两条既有精确字符串断言（`会话 X 空闲` / `会话 X 运行中（run Y）`）必须同步更新。
- **工作树当前有 19 个与本 change 无关的已修改文件**（`src/api/mod.rs`、`src/daemon/handlers/permissions.rs`、`src/permissions/*`、`web/src/*` 等，属 `propose-readonly-shell-classifier`）。因此：每个 Task 的 commit 只 `git add` 本 Task 「Files」里列出的文件，**禁止 `git add -A` / `git add .`**；`src/daemon/handlers/permissions.rs` 已被无关改动污染，必须用 `git add -p` 只暂存本 Task 的 hunk（更推荐在执行期先 `superpowers:using-git-worktrees` 开一个基于 `43f17ed9` 的干净 worktree）。
- **测试必须 hermetic**：一律用 `tempfile::tempdir()` + `AppState::with_paths`（`context.rs` 既有 `harness*` 已如此），禁止触碰真实 `~/.wgenty-code`。
- **提交信息用英文 Conventional Commits**（如 `feat(connectors): ...`）；代码注释与聊天回复文案可用中文（与既有 connector 一致）。
- **最终质量门**：`cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test --lib connectors` 与 `cargo test --test integration connectors::` 全绿；`openspec validate feishu-slash-mode-commands --strict` 通过（若本机无 `openspec` CLI，见 Task 12 的替代人工校验清单）。

## File Structure

| 文件 | 职责 | 操作 |
|---|---|---|
| `src/config/services.rs` | `FeishuConnectorConfig` 新增 `admin_users: Vec<String>`；配置解析单测 | Modify |
| `src/daemon/state.rs` | `connector_config_fingerprint_of` 的规范化 JSON 纳入排序后的 `admin_users`；指纹单测 | Modify |
| `src/daemon/connectors/identity.rs` | `IdentityMap` 新增 `admin_users` 集合 + `pub fn is_admin(&self, &str) -> bool`；`new` 增第 4 个参数；单测 | Modify |
| `src/daemon/connectors/mod.rs` | `build_context` 传 `cfg.admin_users.clone()`；测试假 ctx 传 `vec![]` | Modify |
| `src/daemon/connectors/session_map.rs` | `SessionMapEntry` 新增 `requested_by: Option<String>`；新增 `entries_for_user(platform, user_id)`；单测 + 既有 10 处构造更新 | Modify |
| `src/daemon/connectors/context.rs` | `ReservedCommand::Mode(/*ModeArgs*/)` + `Help` 与 `ModeArgs`；`parse_mode_args`；`COMMAND_USAGE` / `MODE_USAGE` / `command_usage_text`；`handle_command` 的 `Help` / `Mode` 分支；`/status` 追加 mode；`current_mode_snapshot`；`parse_mode_arg` / `mode_label`；两处生产 `SessionMapEntry` 写 `requested_by`；harness 支持 `admin_users`；单测 | Modify |
| `src/daemon/handlers/permissions.rs` | 抽出 `pub(crate) async fn permission_mode_snapshot_for(state, sid)`，`get_permission_mode` 复用它 | Modify |
| `src/daemon/connectors/cards.rs` | 2 处测试 `SessionMapEntry` 构造补 `requested_by: None`；1 处 `IdentityMap::new` 补第 4 参数 | Modify |
| `src/daemon/connectors/feishu/mod.rs` | 1 处测试 `SessionMapEntry` 构造 + 1 处 `IdentityMap::new` 补参数 | Modify |
| `docs/CONNECTORS.md` | `/mode` `/help` 命令说明、`admin_users` 配置示例与安全说明、热更新字段清单 | Modify |
| `tests/integration/connectors.rs` | 经 `build_context` + `handle_inbound` 的端到端 mode 切换断言（admin / 非 admin / yolo 确认） | Modify |

---

## 共享接口契约（后续任务不得改名）

```rust
// src/config/services.rs — FeishuConnectorConfig 新字段
pub admin_users: Vec<String>,                       // #[serde(default)]，缺省空

// src/daemon/connectors/identity.rs
pub struct IdentityMap { allow_users, allow_chats, display_names, admin_users: HashSet<String> }
impl IdentityMap {
    // 第 4 个参数追加在末尾
    pub fn new(
        allow_users: Vec<String>,
        allow_chats: Vec<String>,
        display_names: std::collections::HashMap<String, String>,
        admin_users: Vec<String>,
    ) -> Self;
    pub fn is_admin(&self, user_id: &str) -> bool;   // 精确匹配；空集合 → 恒 false
}

// src/daemon/connectors/session_map.rs
pub struct SessionMapEntry { /* 既有 7 个字段 */ , #[serde(default)] pub requested_by: Option<String> }
impl SessionMap {
    /// `platform` 匹配且 `requested_by == Some(user_id)`；按 map key 升序（结果确定）。
    pub async fn entries_for_user(&self, platform: &str, user_id: &str) -> Vec<SessionMapEntry>;
}

// src/daemon/handlers/permissions.rs
pub(crate) async fn permission_mode_snapshot_for(
    state: &DaemonState,
    session_id: &str,
) -> (crate::permissions::PermissionModeEntry, bool);

// src/daemon/connectors/context.rs
pub enum ReservedCommand { New, Status, Stop, Needs, Model(Option<String>), Mode(ModeArgs), Help }

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModeArgs { pub mode: Option<String>, pub all: bool, pub confirm: bool }

pub const MODE_USAGE: &str = "/mode [mode] | /mode --all <mode> | /mode yolo --confirm";
pub const COMMAND_USAGE: &[(&str, &str)] = &[ /* 7 条：/new /status /stop /needs /model /mode /help */ ];
pub fn command_usage_text() -> String;              // 「可用命令：」+ 每条 "\n{cmd}  {desc}"

fn parse_mode_arg(raw: &str) -> Option<crate::config::agent::RootPermissionMode>; // 大小写不敏感
fn mode_label(mode: crate::config::agent::RootPermissionMode) -> &'static str;    // normal|accept_edits|yolo|propose
async fn current_mode_snapshot(
    state: &crate::daemon::state::DaemonState,
    sid: &str,
) -> (crate::permissions::PermissionModeEntry, bool);   // 转发 permission_mode_snapshot_for
```

**固定聊天回复文案（单测按这些字符串断言，不要临场改字）：**

| 场景 | 回复 |
|---|---|
| 非 admin 执行 `/mode` | `无权限执行 /mode（仅 admin_users 中的用户可切换权限模式）` |
| 无绑定映射（查询 / 单会话 / `/status`） | `当前没有绑定会话，先发一条消息或 /new`（`/status` 仍是既有的 `当前没有绑定会话`） |
| 查询 | `当前权限模式：<mode>（会话级）` 或 `当前权限模式：<mode>（跟随全局默认）` |
| 非法模式 / 未知 flag / 多余 token | `用法：{MODE_USAGE}；可用模式：normal \| accept_edits \| propose \| yolo` |
| `yolo` 缺 `--confirm` | `yolo 需要二次确认，请发送 /mode yolo --confirm` |
| `--all` 无属主会话 | `没有属于你的会话` |
| `--all` 执行结果 | `已切换 {ok} 个会话（失败 {failed}）` |
| 单会话成功 | `已切换为 <mode>` |
| 单会话失败 | `切换失败：<short_reason>` |

## 与 design / tasks.md 的偏差（实施时以本表为准）

1. `ModeArgs` **保持** design §3.2 的三字段（不新增 `invalid: bool`）。未知 flag 与多余非 flag token 都按原样并入 `mode`（多 token 用单空格 join），于是 `/mode --force accept_edits` → `mode = Some("--force accept_edits")`、`/mode accept_edits extra` → `mode = Some("accept_edits extra")`：既不静默丢弃、也不会被误当成查询，随后统一落到「非法模式」那一条用法回复（`parse_mode_arg` 返回 `None`）。
2. `current_mode_snapshot` 返回 `(PermissionModeEntry, bool)`（design §3.5），**不是** tasks.md 2.2 写的 `(RootPermissionMode, bool)`：design 明确要求复用 `permission_mode_snapshot` 避免复制取 workdir 逻辑；调用方取 `entry.root_mode`。
3. `/mode --all` 而**没有**给 mode 时走「查询」分支（design §3.3 的分支顺序：`mode == None` 即查询），此时 `all` / `confirm` 被忽略。
4. `yolo` 判定的 `--confirm` 是**必须**：`confirm` 搭配 `normal` / `accept_edits` / `propose` 时被忽略（无副作用，design §3.3 允许）。
5. `/status` 后缀统一为 `（权限模式：<mode>）`（design §3.5 的第一种写法），运行中与空闲两种回复都加。

---

## tasks.md 与 Task 的对应关系

| tasks.md | 本计划 Task | 一句话产出 |
|---|---|---|
| 1.1 | Task 1 | `FeishuConnectorConfig::admin_users` + 配置单测 |
| 1.2 | Task 2 | 指纹纳入 `admin_users` + 指纹单测 |
| 1.3 | Task 3 | `IdentityMap::is_admin` + 全部调用点 + `harness_admin` |
| 2.1 | Task 4 | `SessionMapEntry::requested_by` + `entries_for_user` |
| 2.2 | Task 5 | `permission_mode_snapshot_for` + `current_mode_snapshot` |
| 3.1 | Task 6 | `Mode(ModeArgs)` / `Help` 解析 + 命令表 |
| 3.2 | Task 7 | `/help` 回复（`command_usage_text()`） |
| 3.3 | Task 8 | `handle_command` 的 `Mode` 分支（门禁/校验/查询/批量/单会话） |
| 3.4 | Task 9 | `/status` 追加 `（权限模式：<mode>）` |
| 4.1 | Task 10 | `docs/CONNECTORS.md` |
| 4.2 | Task 12 | `cargo fmt` / `clippy -D warnings` / 测试 |
| 4.3 | Task 11 | `tests/integration/connectors.rs` 端到端用例 |
| 4.4 | Task 12 | `openspec validate --strict`（或人工清单） |

---

### Task 1: `admin_users` 配置字段（tasks.md 1.1）

**Files:**
- Modify: `src/config/services.rs`（`FeishuConnectorConfig` 结构体 117-136 行；`mod tests` 内 `connectors_config_defaults_are_disabled_and_propose` 之后追加新测试）

**Interfaces:**
- Consumes: 既有 `FeishuConnectorConfig`（`#[derive(Debug, Clone, Serialize, Deserialize, Default)]`，逐字段 `#[serde(default)]`）。
- Produces: `FeishuConnectorConfig::admin_users: Vec<String>`（缺省空数组；`Default` 派生已给出空 `Vec`，**不要**手写 `Default`）。

- [x] **Step 1: 写失败测试**

在 `src/config/services.rs` 的 `mod tests` 里（`connectors_config_defaults_are_disabled_and_propose` 之后）加入：

```rust
    /// `admin_users` 缺省为空（fail-closed：没人能切 `/mode`），且能往返。
    #[test]
    fn admin_users_defaults_to_empty_and_roundtrips() {
        let settings: crate::config::Settings =
            serde_json::from_value(serde_json::json!({})).unwrap();
        let feishu = &settings.integrations.connectors.feishu;
        assert!(!feishu.enabled);
        assert!(
            feishu.admin_users.is_empty(),
            "缺省 admin_users 必须是空数组（fail-closed）"
        );

        let parsed: crate::config::services::FeishuConnectorConfig =
            serde_json::from_value(serde_json::json!({"admin_users": ["ou_admin"]})).unwrap();
        assert_eq!(parsed.admin_users, vec!["ou_admin".to_string()]);
        let back = serde_json::to_value(&parsed).unwrap();
        assert_eq!(back["admin_users"], serde_json::json!(["ou_admin"]));
    }
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --lib config::services::tests::admin_users_defaults_to_empty_and_roundtrips`
Expected: FAIL — `no field \`admin_users\` on type \`FeishuConnectorConfig\``（编译错误）。

- [x] **Step 3: 加字段**

在 `src/config/services.rs` 的 `FeishuConnectorConfig` 中、`allow_chats` 字段之后加入：

```rust
    /// 管理员 open_id 白名单：只有这些发送者可以执行 `/mode`（查看/切换权限
    /// 模式）。缺省空数组 = 无人可切（fail-closed）。与 `allow_users` 相互
    /// 独立：`allow_users` 只决定谁可以对话，不会自动授予管理员权限。
    /// 精确匹配（区分大小写），`*` 在这里不作通配符。
    #[serde(default)]
    pub admin_users: Vec<String>,
```

同时更新结构体上方的文档注释（把 `admin_users` 的语义写进去，例如把「`Default` keeps every platform disabled with `permission_mode: None`」改成把 `admin_users` 一起说清）。

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test --lib config::services::tests`
Expected: PASS（既有 `connectors_config_defaults_are_disabled_and_propose` 不回归）。

- [x] **Step 5: Commit（只加本 Task 的文件）**

```bash
git add src/config/services.rs
git commit -m "feat(config): add admin_users to the Feishu connector config"
```

---

### Task 2: `admin_users` 纳入 connector 配置指纹（tasks.md 1.2）

**Files:**
- Modify: `src/daemon/state.rs`（`connector_config_fingerprint_of` 3423-3452 行；`connector_config_fingerprint` 的文档注释 1957-1963 行；`mod tests` 里 `connector_fingerprint_ignores_allowlist_and_display_name_order` 之后追加）

**Interfaces:**
- Consumes: Task 1 的 `FeishuConnectorConfig::admin_users`；既有 `DaemonState::connector_config_fingerprint(settings) -> String`（`pub(crate)`，`state.rs:1964`）与 `settings_change_decision(previous, next)`（`state.rs:3458`）。
- Produces: 指纹对 `admin_users` 的增删敏感、对顺序不敏感。`connector_specs` **不需要**改动（它已经用 `connector_config_fingerprint_of(cfg)` 现算 Fingerprint，`state.rs:2020`）——tasks.md 1.2 的「如有需要」结论是**不需要**。

- [x] **Step 1: 写失败测试**

在 `src/daemon/state.rs` 的 `mod tests` 里（`connector_fingerprint_ignores_allowlist_and_display_name_order` 之后）加入：

```rust
    /// 改动 `admin_users` 必须让指纹变化（→ settings watcher 触发
    /// `reconcile_connectors` 热重启 → 新 `IdentityMap` 生效）；仅顺序变化
    /// 不重连（与 `allow_users` 同样的规范化规则）。
    #[test]
    fn connector_fingerprint_detects_admin_users_change_and_is_order_stable() {
        let mut base = crate::config::Settings::default();
        base.integrations.connectors.feishu.admin_users = vec!["ou_a".into(), "ou_b".into()];

        let mut reversed = base.clone();
        reversed.integrations.connectors.feishu.admin_users.reverse();
        assert_eq!(
            DaemonState::connector_config_fingerprint(&base),
            DaemonState::connector_config_fingerprint(&reversed),
            "admin_users 排序后参与指纹 → 仅顺序变化不得触发重连"
        );

        let mut extended = base.clone();
        extended.integrations.connectors.feishu.admin_users =
            vec!["ou_a".into(), "ou_b".into(), "ou_c".into()];
        assert_ne!(
            DaemonState::connector_config_fingerprint(&base),
            DaemonState::connector_config_fingerprint(&extended),
            "admin_users 变化必须让指纹变化（否则改名单不会热重启）"
        );

        let mut emptied = base.clone();
        emptied.integrations.connectors.feishu.admin_users.clear();
        assert_ne!(
            DaemonState::connector_config_fingerprint(&base),
            DaemonState::connector_config_fingerprint(&emptied),
            "清空 admin_users 同样是名单变化"
        );
    }
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --lib daemon::state::tests::connector_fingerprint_detects_admin_users_change_and_is_order_stable`
Expected: FAIL — 断言失败（指纹对 `admin_users` 无感，`assert_ne!` 失败）。

- [x] **Step 3: 把 `admin_users` 加进规范化 JSON**

在 `src/daemon/state.rs` 的 `connector_config_fingerprint_of` 里，`let mut allow_chats = ...; allow_chats.sort();` 之后加入：

```rust
    let mut admin_users = cfg.admin_users.clone();
    admin_users.sort();
```

并在 `serde_json::json!({ ... })` 中、`"allow_chats": allow_chats,` 之后加入：

```rust
        "admin_users": admin_users,
```

同时更新 `connector_config_fingerprint`（1957 行附近）的文档注释，把 `admin_users` 排序纳入规范化规则列表。

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test --lib daemon::state::tests::connector_fingerprint`
Expected: PASS（含既有的 `connector_fingerprint_ignores_irrelevant_settings_and_detects_enable_flip`、`connector_fingerprint_normalizes_none_permission_mode_to_propose`、`connector_fingerprint_ignores_allowlist_and_display_name_order`）。

- [x] **Step 5: Commit**

```bash
git add src/daemon/state.rs
git commit -m "feat(daemon): include admin_users in the connector config fingerprint"
```

---

### Task 3: `IdentityMap::is_admin` 与全部调用点（tasks.md 1.3）

**Files:**
- Modify: `src/daemon/connectors/identity.rs`（结构体 14-18 行、`new` 21-39 行、新增 `is_admin`、单测 89-156 行）
- Modify: `src/daemon/connectors/mod.rs:141`（`build_context` 生产调用点）与 `mod.rs:462`（测试假 ctx）
- Modify: `src/daemon/connectors/cards.rs:633`（测试夹具）
- Modify: `src/daemon/connectors/feishu/mod.rs:1191`（测试夹具）
- Modify: `src/daemon/connectors/context.rs:819`（`test_ctx`）与 `context.rs:956-1014`（`harness` / `harness_with` → 新增 `harness_admin`）

**Interfaces:**
- Consumes: Task 1 的 `FeishuConnectorConfig::admin_users`。
- Produces:
  - `IdentityMap::new(allow_users: Vec<String>, allow_chats: Vec<String>, display_names: HashMap<String, String>, admin_users: Vec<String>) -> Self`（第 4 参数，末尾追加）
  - `IdentityMap::is_admin(&self, user_id: &str) -> bool`
  - `context.rs` 测试夹具：`async fn harness_admin() -> Harness`（`allow_users = ["ou_alice", "ou_bob"]`、`admin_users = ["ou_alice"]`），Task 8 的测试全部用它。

- [x] **Step 1: 写失败测试**

在 `src/daemon/connectors/identity.rs` 的 `mod tests` 末尾加入：

```rust
    /// 管理员判定：精确匹配、区分大小写、不接受通配、空白被过滤；空名单
    /// 恒 false（fail-closed）；在 `allow_users` 里不等于管理员。
    #[test]
    fn is_admin_is_exact_fail_closed_and_never_wildcarded() {
        let no_admins = IdentityMap::new(
            vec!["ou_alice".into()],
            vec![],
            Default::default(),
            vec![],
        );
        assert!(!no_admins.is_admin("ou_alice"), "allow_users ≠ admin_users");
        assert!(!no_admins.is_admin("*"), "`*` 在 admin 名单里也不算命中");

        let admins = IdentityMap::new(
            vec!["ou_alice".into(), "ou_admin".into()],
            vec![],
            Default::default(),
            vec![" ou_admin ".into(), "   ".into()],
        );
        assert!(admins.is_admin("ou_admin"), "trim 后精确命中");
        assert!(!admins.is_admin("ou_alice"), "白名单内但非管理员 → false");
        assert!(!admins.is_admin("OU_ADMIN"), "区分大小写");
        assert!(!admins.is_admin("*"), "不接受通配符");
        assert!(!admins.is_admin(""), "空白项被过滤，空串不命中");
    }
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --lib connectors::identity`
Expected: FAIL — `IdentityMap::new` 参数个数不符 / `no method named is_admin`。

- [x] **Step 3: 实现 `admin_users` 与 `is_admin`**

`src/daemon/connectors/identity.rs`：

```rust
/// Allowlist-backed identity map for one connector platform.
pub struct IdentityMap {
    allow_users: HashSet<String>,
    allow_chats: HashSet<String>,
    display_names: HashMap<String, String>,
    /// 管理员 open_id（`/mode` 门禁）。空集合 → 无人可切（fail-closed）。
    admin_users: HashSet<String>,
}
```

`new` 增加第 4 个参数（trim + 滤空串，与 `allow_users` 同规则）：

```rust
    pub fn new(
        allow_users: Vec<String>,
        allow_chats: Vec<String>,
        display_names: HashMap<String, String>,
        admin_users: Vec<String>,
    ) -> Self {
        let clean = |items: Vec<String>| -> HashSet<String> {
            items
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        Self {
            allow_users: clean(allow_users),
            allow_chats: clean(allow_chats),
            display_names,
            admin_users: clean(admin_users),
        }
    }

    /// Whether `user_id` may run `/mode`.
    ///
    /// Exact `open_id` match only: no wildcard, case-sensitive. An empty
    /// `admin_users` denies everyone (fail-closed) — and being in
    /// `allow_users` never implies admin.
    pub fn is_admin(&self, user_id: &str) -> bool {
        self.admin_users.contains(user_id)
    }
```

- [x] **Step 4: 更新所有调用点**

逐处把 `IdentityMap::new(a, b, c)` 改成 `IdentityMap::new(a, b, c, admin_users)`：

| 位置 | 第 4 参数 |
|---|---|
| `src/daemon/connectors/mod.rs:141`（`build_context`） | `cfg.admin_users.clone()` |
| `src/daemon/connectors/mod.rs:462`（测试假 ctx） | `vec![]` |
| `src/daemon/connectors/cards.rs:633` | `vec![]` |
| `src/daemon/connectors/feishu/mod.rs:1191` | `vec![]` |
| `src/daemon/connectors/context.rs:819`（`test_ctx`） | `vec![]` |
| `src/daemon/connectors/context.rs:992`（`harness_full`，见下） | `admin_users` 形参 |
| `src/daemon/connectors/identity.rs` 单测 7 处 | `vec![]` |

同时把 `context.rs` 的 harness 重构为带 admin 名单的版本（**保持 `harness` / `harness_with` 两个既有函数签名不变**，19 个既有用例零改动）：

```rust
    async fn harness(allow_users: Vec<String>) -> Harness {
        harness_full(allow_users, vec![], |_settings| {}).await
    }

    /// `harness` with a hook to seed model providers before the state is built.
    async fn harness_with(
        allow_users: Vec<String>,
        seed: impl FnOnce(&mut crate::config::Settings),
    ) -> Harness {
        harness_full(allow_users, vec![], seed).await
    }

    /// allowlist = [ou_alice, ou_bob]，其中**只有 ou_alice 是管理员**。
    /// `/mode` 的门禁与切换用例都基于它：ou_bob 用来证明「在白名单内但不是
    /// 管理员」，`/new` 用 ou_alice 发（两者共用同一个 chat 映射）。
    async fn harness_admin() -> Harness {
        harness_full(
            vec!["ou_alice".into(), "ou_bob".into()],
            vec!["ou_alice".into()],
            |_settings| {},
        )
        .await
    }

    async fn harness_full(
        allow_users: Vec<String>,
        admin_users: Vec<String>,
        seed: impl FnOnce(&mut crate::config::Settings),
    ) -> Harness {
        // …既有 harness_with 的函数体原样搬过来，只把
        // IdentityMap::new(allow_users, vec![], Default::default())
        // 改成 IdentityMap::new(allow_users, vec![], Default::default(), admin_users)
    }
```

- [x] **Step 5: 运行测试确认通过**

Run: `cargo test --lib connectors`
Expected: PASS（`identity` 新用例 + 既有 connector 用例全绿；若编译报其他 `IdentityMap::new` 调用点参数不足，说明有调用点漏改，补齐到上表覆盖为止）。

- [x] **Step 6: Commit**

```bash
git add src/daemon/connectors/identity.rs src/daemon/connectors/mod.rs \
        src/daemon/connectors/cards.rs src/daemon/connectors/feishu/mod.rs \
        src/daemon/connectors/context.rs
git commit -m "feat(connectors): add admin_users gate to IdentityMap"
```

---

### Task 4: `SessionMapEntry::requested_by` 与 `entries_for_user`（tasks.md 2.1）

**Files:**
- Modify: `src/daemon/connectors/session_map.rs`（结构体 22-35 行、`by_session` 之后新增 `entries_for_user`、`mod tests` 的 10 处 `SessionMapEntry` 构造）
- Modify: `src/daemon/connectors/context.rs`（**两处生产构造**：433 行 `handle_inbound` 首条消息建会话、531 行 `/new`；另有 7 处测试构造补 `requested_by`）
- Modify: `src/daemon/connectors/cards.rs`（661、729 行测试构造）
- Modify: `src/daemon/connectors/feishu/mod.rs:1252`（测试构造）

**Interfaces:**
- Consumes: `InboundMessage::user_id`（open_id）、既有 `SessionMap::{key, load, get, insert, remove, by_session}`、`SessionMap::key(platform, chat_id, thread_id)`。
- Produces:
  - `SessionMapEntry::requested_by: Option<String>`（`#[serde(default)]`，与 `last_message_id` 同样的向后兼容写法）
  - `SessionMap::entries_for_user(&self, platform: &str, user_id: &str) -> Vec<SessionMapEntry>`（`platform` 相等 且 `requested_by == Some(user_id)`；按 map key 升序返回，结果确定）。

- [x] **Step 1: 写失败测试**

在 `src/daemon/connectors/session_map.rs` 的 `mod tests` 末尾加入：

```rust
    /// `requested_by` 随文档往返；**旧文件**没有该字段时读成 `None`
    /// （`--all` 保守跳过它，不报错、不丢条目）。
    #[tokio::test]
    async fn requested_by_roundtrips_and_old_documents_load_as_none() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sessions.json");
        let map = SessionMap::new(&path);
        map.load().await.unwrap();
        let now = chrono::Utc::now();
        map.insert(SessionMapEntry {
            session_id: "s-1".into(),
            platform: "feishu".into(),
            chat_id: "oc_1".into(),
            thread_id: None,
            created_at: now,
            last_used_at: now,
            last_message_id: None,
            requested_by: Some("ou_alice".into()),
        })
        .await
        .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("\"requested_by\": \"ou_alice\""),
            "requested_by 必须落盘：{raw}"
        );
        let reloaded = SessionMap::new(&path);
        reloaded.load().await.unwrap();
        assert_eq!(
            reloaded.get("feishu:oc_1").await.unwrap().requested_by.as_deref(),
            Some("ou_alice")
        );

        // 旧文档（连 requested_by 字段都没有）
        let legacy = temp.path().join("legacy_owner.json");
        std::fs::write(
            &legacy,
            serde_json::json!({
                "version": 1,
                "sessions": {
                    "feishu:oc_legacy": {
                        "session_id": "s-legacy",
                        "platform": "feishu",
                        "chat_id": "oc_legacy",
                        "thread_id": null,
                        "created_at": now,
                        "last_used_at": now
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let legacy_map = SessionMap::new(&legacy);
        legacy_map.load().await.unwrap();
        let entry = legacy_map
            .get("feishu:oc_legacy")
            .await
            .expect("legacy entry must survive the load");
        assert_eq!(entry.session_id, "s-legacy");
        assert_eq!(entry.requested_by, None);
    }

    /// `--all` 的取数口径：只返回该平台、该用户、且写明了归属的条目。
    #[tokio::test]
    async fn entries_for_user_returns_only_that_platform_and_owner() {
        let temp = tempfile::tempdir().unwrap();
        let map = SessionMap::new(temp.path().join("sessions.json"));
        map.load().await.unwrap();
        let now = chrono::Utc::now();
        let mut entry = |sid: &str, platform: &str, chat: &str, owner: Option<&str>| SessionMapEntry {
            session_id: sid.into(),
            platform: platform.into(),
            chat_id: chat.into(),
            thread_id: None,
            created_at: now,
            last_used_at: now,
            last_message_id: None,
            requested_by: owner.map(str::to_string),
        };
        map.insert(entry("s-a", "feishu", "oc_a", Some("ou_alice"))).await.unwrap();
        map.insert(entry("s-b", "feishu", "oc_b", Some("ou_alice"))).await.unwrap();
        map.insert(entry("s-bob", "feishu", "oc_bob", Some("ou_bob"))).await.unwrap();
        map.insert(entry("s-legacy", "feishu", "oc_legacy", None)).await.unwrap();
        map.insert(entry("s-other", "slack", "sc_a", Some("ou_alice"))).await.unwrap();

        let owned: Vec<String> = map
            .entries_for_user("feishu", "ou_alice")
            .await
            .into_iter()
            .map(|e| e.session_id)
            .collect();
        assert_eq!(
            owned,
            vec!["s-a".to_string(), "s-b".to_string()],
            "只返回本平台 + 本用户；他人条目、无归属的旧条目、其他平台条目都不在内"
        );
        assert!(map.entries_for_user("feishu", "ou_nobody").await.is_empty());
        assert!(map.entries_for_user("slack", "ou_alice").await.len() == 1);
    }
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --lib connectors::session_map`
Expected: FAIL — `no field \`requested_by\`` / `no method named entries_for_user`。

- [x] **Step 3: 加字段与取数方法**

`src/daemon/connectors/session_map.rs`，结构体末尾（`last_message_id` 之后）加：

```rust
    /// 创建这条映射的**发送者** open_id（首个为这个 chat 建会话 / `/new` 的
    /// 那个人）。`/mode --all` 用它判定「属于你的会话」；旧文件没有这个字段
    /// → `None`，`--all` 保守跳过（用户可 `/new` 重建或单会话 `/mode`）。
    #[serde(default)]
    pub requested_by: Option<String>,
```

在 `by_session` 之后新增（`SessionMap` 内）：

```rust
    /// Every entry on `platform` that `user_id` created, ordered by map key.
    ///
    /// Entries written before `requested_by` existed (`None`) are deliberately
    /// excluded: `/mode --all` must never touch a session whose owner is unknown.
    pub async fn entries_for_user(&self, platform: &str, user_id: &str) -> Vec<SessionMapEntry> {
        let entries = self.entries.lock().await;
        let mut matched: Vec<(String, SessionMapEntry)> = entries
            .iter()
            .filter(|(_, e)| e.platform == platform && e.requested_by.as_deref() == Some(user_id))
            .map(|(key, e)| (key.clone(), e.clone()))
            .collect();
        matched.sort_by(|left, right| left.0.cmp(&right.0));
        matched.into_iter().map(|(_, e)| e).collect()
    }
```

- [x] **Step 4: 两处生产构造写入 `requested_by`**

`src/daemon/connectors/context.rs`：

1. `handle_inbound` 首条消息建会话（约 433 行的 `SessionMapEntry { … }`）——在 `last_message_id: msg.message_id.clone(),` 之后加：

```rust
                            // 谁建的会话 → `/mode --all` 的归属依据。
                            requested_by: Some(msg.user_id.clone()),
```

2. `/new` 分支（约 531 行的 `SessionMapEntry { … }`）——同样在 `last_message_id` 之后加：

```rust
                            requested_by: Some(msg.user_id.clone()),
```

**不要**改动 416-427 行「已有映射 touch」那段：它只更新 `last_used_at` / `last_message_id`，`requested_by` 必须保持原值（旧条目尤其不得被回填）。

- [x] **Step 5: 补齐所有测试构造**

以下 10 处 `SessionMapEntry { … }` 字面量都需要补 `requested_by` 字段（`None` 即可，除非用例本身要测归属）：

- `src/daemon/connectors/session_map.rs`（10 处，其中 Step 1 新增的两处已写好）
- `src/daemon/connectors/context.rs` 测试中的 7 处（1244、1537、1626、1757、1834、1936、2028 行附近）
- `src/daemon/connectors/cards.rs` 661、729 行
- `src/daemon/connectors/feishu/mod.rs` 1252 行

- [x] **Step 6: 运行测试确认通过**

Run: `cargo test --lib connectors`
Expected: PASS（`session_map` 两个新用例 + 既有全部用例）。

- [x] **Step 7: Commit**

```bash
git add src/daemon/connectors/session_map.rs src/daemon/connectors/context.rs \
        src/daemon/connectors/cards.rs src/daemon/connectors/feishu/mod.rs
git commit -m "feat(connectors): track session ownership and list a user's sessions"
```

---
### Task 5: 可复用的当前 mode 快照（tasks.md 2.2）

**Files:**
- Modify: `src/daemon/handlers/permissions.rs`（`get_permission_mode` 500-522 行、`permission_mode_snapshot` 524-540 行；新增 `permission_mode_snapshot_for`）
- Modify: `src/daemon/connectors/context.rs`（新增 `current_mode_snapshot`；单测）

**Interfaces:**
- Consumes: 既有 `permission_mode_snapshot(state, session_id, session) -> (PermissionModeEntry, bool)`（`permissions.rs:524`，模块私有）、`DaemonState::resolve_session`、`DaemonState::session_workdir`、`DaemonState::session_project_root`、`DaemonState::projects.main_root`、`DaemonState::permission_modes.get(&PathBuf)`。
- Produces: `pub(crate) async fn permission_mode_snapshot_for(state: &DaemonState, session_id: &str) -> (PermissionModeEntry, bool)`，并在 `context.rs` 内 `async fn current_mode_snapshot(state: &DaemonState, sid: &str) -> (PermissionModeEntry, bool)` 转发它。语义与 `GET /api/v1/permission-mode` 完全一致：有 `session.permission_override` → `(entry, true)`；否则按 workdir / 项目 root 查 `permission_modes` → `(entry, false)`。

- [x] **Step 1: 写失败测试**

在 `src/daemon/connectors/context.rs` 的 `mod tests` 末尾加入：

```rust
    /// 会话级 override 与跟随项目默认两种来源都要能读出来（与
    /// `GET /api/v1/permission-mode` 同一快照语义）。
    #[tokio::test]
    async fn current_mode_snapshot_reports_override_and_project_default() {
        let h = harness_admin().await;
        let session = crate::daemon::handlers::create_session_internal(
            &h.state,
            Some("mode-snap"),
            None,
            Default::default(),
        )
        .await
        .expect("create session");
        let sid = session.id.clone();

        // 没有 override → 跟随项目默认（未设置时为 Normal）
        let (entry, is_override) = current_mode_snapshot(&h.state, &sid).await;
        assert_eq!(entry.root_mode, crate::config::RootPermissionMode::Normal);
        assert!(!is_override, "未写 override 时必须标记为跟随默认");

        // 写入 override → 读回 override 且标记为会话级
        crate::daemon::handlers::set_session_mode_internal(
            &h.state,
            &sid,
            crate::config::RootPermissionMode::AcceptEdits,
        )
        .await
        .expect("set_session_mode_internal");
        let (entry, is_override) = current_mode_snapshot(&h.state, &sid).await;
        assert_eq!(
            entry.root_mode,
            crate::config::RootPermissionMode::AcceptEdits
        );
        assert!(is_override, "有 override 时必须标记为会话级");
    }
```

> 本用例只依赖本 Task 引入的 `current_mode_snapshot`，不依赖 Task 6 的 `mode_label`；两个 Task 可按任意顺序实施。

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --lib connectors::context::tests::current_mode_snapshot_reports_override_and_project_default`
Expected: FAIL — `no function or associated item named current_mode_snapshot`。

- [x] **Step 3: 抽出 `permission_mode_snapshot_for`**

`src/daemon/handlers/permissions.rs`，在 `permission_mode_snapshot` 之后加入：

```rust
/// Session-scoped snapshot for callers that only have a session id (the IM
/// connector's `/mode` and `/status` replies). Same semantics as the
/// `permission_mode_snapshot` used by `GET /api/v1/permission-mode` — the
/// workdir/project-root resolution lives in ONE place so the two can't drift.
pub(crate) async fn permission_mode_snapshot_for(
    state: &DaemonState,
    session_id: &str,
) -> (crate::permissions::PermissionModeEntry, bool) {
    let session = state
        .resolve_session(session_id)
        .await
        .map(|(_, session)| session);
    permission_mode_snapshot(state, session_id, session)
}
```

并把 `get_permission_mode` 里那三行（`let session = state.resolve_session(...)` … `let (entry, is_override) = permission_mode_snapshot(&state, session_id, session);`）替换为：

```rust
    let (entry, is_override) = permission_mode_snapshot_for(&state, session_id).await;
```

（`handlers/mod.rs:64` 的 `pub use permissions::*;` 会把 `pub(crate)` 项一并带出，因此 `crate::daemon::handlers::permission_mode_snapshot_for` 可直接调用。）

- [x] **Step 4: 在 `context.rs` 内加转发 helper**

`src/daemon/connectors/context.rs`，放在 `handle_command` 之前（`impl ConnectorContext` 之外，作为模块级私有函数）：

```rust
/// The session's permission-mode snapshot for chat replies: `(entry, true)`
/// when the session carries its own override, else the project default with
/// `false`. Delegates to the handler so there is one resolution path.
async fn current_mode_snapshot(
    state: &crate::daemon::state::DaemonState,
    sid: &str,
) -> (crate::permissions::PermissionModeEntry, bool) {
    crate::daemon::handlers::permission_mode_snapshot_for(state, sid).await
}
```

- [x] **Step 5: 运行测试确认通过**

Run: `cargo test --lib connectors::context::tests::current_mode_snapshot_reports_override_and_project_default`
Expected: PASS。

再跑 `cargo test --lib daemon::handlers::tests` 确认 `get_permission_mode` 的重构无回归。

- [x] **Step 6: Commit（`permissions.rs` 已被无关改动污染 → 用 `git add -p`）**

```bash
git add -p src/daemon/handlers/permissions.rs   # 只暂存本 Task 的 hunk（permission_mode_snapshot_for + get_permission_mode 那三行）
git add src/daemon/connectors/context.rs
git commit -m "refactor(daemon): expose a session-id permission mode snapshot"
```

> 若 `git add -p` 太易出错，可在执行期先开 worktree（见 Global Constraints）再按本计划实施，这样 `git add src/daemon/handlers/permissions.rs` 就是干净的。

---

### Task 6: `ModeArgs`、`/mode` 与 `/help` 解析 + 命令表单一来源（tasks.md 3.1、3.2 的解析与表部分）

**Files:**
- Modify: `src/daemon/connectors/context.rs`（`ReservedCommand` 29-38 行、`parse_reserved_command` 42-57 行；新增 `ModeArgs`、`parse_mode_args`、`parse_mode_arg`、`mode_label`、`COMMAND_USAGE`、`MODE_USAGE`、`command_usage_text`；`mod tests` 内 `reserved_commands_are_exact_and_case_insensitive` 之后追加测试）

**Interfaces:**
- Consumes: 既有 `parse_reserved_command(text: &str) -> Option<ReservedCommand>`（`split_whitespace` + 首 token `to_ascii_lowercase`）、`crate::config::agent::RootPermissionMode`。
- Produces:
  - `ReservedCommand::Mode(ModeArgs)`、`ReservedCommand::Help`
  - `pub struct ModeArgs { pub mode: Option<String>, pub all: bool, pub confirm: bool }`（`#[derive(Debug, Clone, PartialEq, Eq, Default)]`）
  - `pub const MODE_USAGE: &str = "/mode [mode] | /mode --all <mode> | /mode yolo --confirm"`
  - `pub const COMMAND_USAGE: &[(&str, &str)]`（7 条，含 `/new /status /stop /needs /model /mode /help`）
  - `pub fn command_usage_text() -> String`
  - `fn parse_mode_arg(raw: &str) -> Option<RootPermissionMode>`（大小写不敏感）
  - `fn mode_label(mode: RootPermissionMode) -> &'static str`（`normal` / `accept_edits` / `yolo` / `propose`）

- [x] **Step 1: 写失败测试**

在 `src/daemon/connectors/context.rs` 的 `mod tests` 里、`reserved_commands_are_exact_and_case_insensitive` 之后加入：

```rust
    fn mode(mode: Option<&str>, all: bool, confirm: bool) -> ReservedCommand {
        ReservedCommand::Mode(ModeArgs {
            mode: mode.map(str::to_string),
            all,
            confirm,
        })
    }

    /// `/mode` 的全部合法形式：大小写不敏感、flag 顺序不敏感。
    #[test]
    fn mode_command_parses_every_valid_form_regardless_of_flag_order() {
        assert_eq!(parse_reserved_command("/mode"), Some(mode(None, false, false)));
        assert_eq!(parse_reserved_command(" /MODE "), Some(mode(None, false, false)), "首 token 大小写不敏感");
        assert_eq!(
            parse_reserved_command("/mode accept_edits"),
            Some(mode(Some("accept_edits"), false, false))
        );
        assert_eq!(
            parse_reserved_command("/mode --all accept_edits"),
            Some(mode(Some("accept_edits"), true, false))
        );
        assert_eq!(
            parse_reserved_command("/mode accept_edits --all"),
            Some(mode(Some("accept_edits"), true, false)),
            "flag 顺序不敏感"
        );
        assert_eq!(
            parse_reserved_command("/mode yolo --confirm"),
            Some(mode(Some("yolo"), false, true))
        );
        assert_eq!(
            parse_reserved_command("/mode --confirm yolo"),
            Some(mode(Some("yolo"), false, true)),
            "flag 顺序不敏感"
        );
        assert_eq!(
            parse_reserved_command("/mode --all yolo --confirm"),
            Some(mode(Some("yolo"), true, true))
        );
        assert_eq!(
            parse_reserved_command("/mode   --all    accept_edits   "),
            Some(mode(Some("accept_edits"), true, false)),
            "多余空白不影响解析"
        );
        // 参数值不做大小写归一（由 handler 的 parse_mode_arg 归一）
        assert_eq!(
            parse_reserved_command("/mode YOLO --confirm"),
            Some(mode(Some("YOLO"), false, true))
        );
    }

    /// 未知 flag / 多余 token 不得静默丢弃：它们被原样并进 `mode`，由 handler
    /// 统一回用法提示（也不会因此退化成「查询」）。
    #[test]
    fn mode_command_keeps_unexpected_tokens_so_the_handler_can_reply_usage() {
        assert_eq!(
            parse_reserved_command("/mode --force accept_edits"),
            Some(mode(Some("--force accept_edits"), false, false))
        );
        assert_eq!(
            parse_reserved_command("/mode accept_edits extra"),
            Some(mode(Some("accept_edits extra"), false, false))
        );
        assert_eq!(
            parse_reserved_command("/mode --all accept_edits extra"),
            Some(mode(Some("accept_edits extra"), true, false))
        );
    }

    /// 前缀不是命令；`/help` 命中；未知斜杠命令仍然透传。
    #[test]
    fn help_command_parses_and_mode_prefixes_do_not_match() {
        assert_eq!(parse_reserved_command("/help"), Some(ReservedCommand::Help));
        assert_eq!(parse_reserved_command(" /HELP "), Some(ReservedCommand::Help));
        assert_eq!(parse_reserved_command("/modes"), None);
        assert_eq!(parse_reserved_command("/modex"), None);
        assert_eq!(parse_reserved_command("/helper"), None);
        assert_eq!(parse_reserved_command("/comet build"), None);
        assert_eq!(parse_reserved_command("hello /mode"), None);
    }

    /// 可用模式值的归一：只认四种，大小写不敏感，`plan` 与乱写都拒绝。
    #[test]
    fn mode_arg_parses_only_the_four_supported_modes() {
        use crate::config::agent::RootPermissionMode as M;
        assert_eq!(parse_mode_arg("normal"), Some(M::Normal));
        assert_eq!(parse_mode_arg("ACCEPT_EDITS"), Some(M::AcceptEdits));
        assert_eq!(parse_mode_arg("Accept_Edits"), Some(M::AcceptEdits));
        assert_eq!(parse_mode_arg("propose"), Some(M::Propose));
        assert_eq!(parse_mode_arg("YoLo"), Some(M::Yolo));
        assert_eq!(parse_mode_arg("plan"), None, "connector 不支持 plan");
        assert_eq!(parse_mode_arg("crazy"), None);
        assert_eq!(parse_mode_arg(""), None);
        assert_eq!(parse_mode_arg("--force accept_edits"), None);

        assert_eq!(mode_label(M::Normal), "normal");
        assert_eq!(mode_label(M::AcceptEdits), "accept_edits");
        assert_eq!(mode_label(M::Yolo), "yolo");
        assert_eq!(mode_label(M::Propose), "propose");
    }

    /// 命令表是 `/help` 与测试共用的单一来源：7 条命令都在，`/mode` 那条必须
    /// 带上 `--all` 与 `yolo --confirm` 的用法提示。
    #[test]
    fn command_usage_text_lists_every_reserved_command() {
        let text = command_usage_text();
        for (cmd, _) in COMMAND_USAGE {
            assert!(text.contains(cmd), "命令表漏了 {cmd}：{text}");
        }
        for required in [
            "/new", "/status", "/stop", "/needs", "/model", "/mode", "/help",
            "--all", "yolo --confirm",
        ] {
            assert!(text.contains(required), "`/help` 输出缺少 {required}：{text}");
        }
        assert_eq!(COMMAND_USAGE.len(), 7, "保留命令共 7 条");
        assert!(
            COMMAND_USAGE.iter().any(|(cmd, _)| *cmd == "/mode"),
            "命令表必须含 /mode"
        );
    }
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --lib connectors::context::tests::mode_command`
Expected: FAIL — `no variant named Mode` / `cannot find struct ModeArgs`。

- [x] **Step 3: 扩展枚举与解析**

`src/daemon/connectors/context.rs`：

```rust
/// Parsed arguments of `/mode`. `mode: None` means "show the current mode".
///
/// Unknown flags and extra non-flag tokens are **not** dropped: they are
/// folded into `mode` (joined by a single space) so the handler can reply with
/// the usage text instead of silently ignoring input — and so they can never
/// be mistaken for a plain query.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModeArgs {
    pub mode: Option<String>,
    pub all: bool,
    pub confirm: bool,
}

/// Reserved chat commands handled by the connector itself instead of being
/// forwarded to a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReservedCommand {
    New,
    Status,
    Stop,
    Needs,
    /// `/model [provider/name]` — show or switch this chat's session model.
    Model(Option<String>),
    /// `/mode [mode] [--all] [--confirm]` — show or switch this session's
    /// permission mode (admin-gated).
    Mode(ModeArgs),
    /// `/help` — list the reserved commands.
    Help,
}
```

`parse_reserved_command` 的 `match` 增加两个分支（保留 `split_whitespace` 与首 token `to_ascii_lowercase` 的既有做法）：

```rust
        "/mode" => Some(ReservedCommand::Mode(parse_mode_args(tokens.collect()))),
        "/help" => Some(ReservedCommand::Help),
```

并新增私有函数：

```rust
/// Collect `/mode`'s remaining tokens: flags anywhere, first other token is the
/// mode. Any further non-flag token is appended to it (so `--force` or a
/// trailing word lands in `mode` and the handler replies with the usage text).
fn parse_mode_args(rest: Vec<&str>) -> ModeArgs {
    let mut args = ModeArgs::default();
    for token in rest {
        match token {
            "--all" => args.all = true,
            "--confirm" => args.confirm = true,
            other => {
                args.mode = Some(match args.mode.take() {
                    None => other.to_string(),
                    Some(existing) => format!("{existing} {other}"),
                });
            }
        }
    }
    args
}

/// The only permission modes `/mode` accepts (case-insensitive). `plan` is
/// deliberately absent — connector sessions never use it.
fn parse_mode_arg(raw: &str) -> Option<crate::config::agent::RootPermissionMode> {
    use crate::config::agent::RootPermissionMode;
    match raw.trim().to_ascii_lowercase().as_str() {
        "normal" => Some(RootPermissionMode::Normal),
        "accept_edits" => Some(RootPermissionMode::AcceptEdits),
        "propose" => Some(RootPermissionMode::Propose),
        "yolo" => Some(RootPermissionMode::Yolo),
        _ => None,
    }
}

/// Wire/docs spelling of a permission mode (`normal|accept_edits|yolo|propose`).
fn mode_label(mode: crate::config::agent::RootPermissionMode) -> &'static str {
    use crate::config::agent::RootPermissionMode;
    match mode {
        RootPermissionMode::Normal => "normal",
        RootPermissionMode::AcceptEdits => "accept_edits",
        RootPermissionMode::Yolo => "yolo",
        RootPermissionMode::Propose => "propose",
    }
}

/// `/mode`'s own usage line — shared by the handler's replies and the tests.
pub const MODE_USAGE: &str = "/mode [mode] | /mode --all <mode> | /mode yolo --confirm";

/// Single source of truth for `/help` and its tests: every reserved command
/// with a one-line description.
pub const COMMAND_USAGE: &[(&str, &str)] = &[
    ("/new", "新建并绑定会话"),
    ("/status", "查看当前会话状态与权限模式"),
    ("/stop", "取消当前 run"),
    ("/needs", "查看待你决定的事项"),
    ("/model [provider/name]", "查看或切换当前会话模型"),
    (MODE_USAGE, "查看或切换权限模式（需管理员）"),
    ("/help", "查看本帮助"),
];

/// The `/help` reply body, generated from [`COMMAND_USAGE`].
pub fn command_usage_text() -> String {
    let mut body = String::from("可用命令：");
    for (usage, description) in COMMAND_USAGE {
        body.push_str(&format!("\n{usage}  {description}"));
    }
    body
}
```

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test --lib connectors::context::tests`
Expected: PASS（含既有 `reserved_commands_are_exact_and_case_insensitive` 与 `/model` 解析用例）。注意 `parse_reserved_command` 现在对 `/mode`/`/help` 返回 `Some(...)`，但 `handle_command` 还没有对应分支 → `match cmd` 会编译失败。**因此本 Step 需同时给 `handle_command` 加两个占位分支**，否则无法编译（Task 7 / Task 8 会把占位替换成真实实现）：

```rust
            // 占位：真实实现在 Task 7（Help）与 Task 8（Mode）。
            ReservedCommand::Help => {
                reply("帮助".to_string()).await;
                InboundOutcome::CommandHandled
            }
            ReservedCommand::Mode(_) => {
                reply(format!("用法：{MODE_USAGE}")).await;
                InboundOutcome::CommandHandled
            }
```

（两个占位都**不是**最终实现：`Help` 在 Task 7 换成 `command_usage_text()`，`Mode` 在 Task 8 换成完整分支。这样 Task 7 / Task 8 的「先看到 FAIL」步骤才是真的。）

- [x] **Step 5: Commit**

```bash
git add src/daemon/connectors/context.rs
git commit -m "feat(connectors): parse /mode and /help reserved commands"
```

---

### Task 7: `/help` 回复（tasks.md 3.2）

**Files:**
- Test: `src/daemon/connectors/context.rs`（`mod tests` 末尾追加 `help_command_*` 用例）
- 实现：已在 Task 6 Step 4 完成（`ReservedCommand::Help` → `reply(command_usage_text())`）

**Interfaces:**
- Consumes: Task 6 的 `command_usage_text()` / `COMMAND_USAGE`；`context.rs` 既有 `Harness`（`h.replies()` / `h.ctx.handle_inbound`）、`inbound(user, text, is_group, mentions_bot)`。
- Produces: `/help` 在聊天里回出 7 条命令及用法；`InboundOutcome::CommandHandled`；审计状态 `Command`（`handle_inbound` 的命令分支已统一写）。

- [x] **Step 1: 写失败测试**

```rust
    #[tokio::test]
    async fn help_command_lists_every_reserved_command_and_is_audited_as_command() {
        let h = harness(vec!["ou_alice".into()]).await;
        let outcome = h
            .ctx
            .handle_inbound(inbound("ou_alice", "/help", false, false))
            .await;
        assert_eq!(outcome, InboundOutcome::CommandHandled);

        let replies = h.replies();
        assert_eq!(replies.len(), 1, "got {replies:?}");
        // 与命令表单一来源：内容逐字取自 command_usage_text()
        assert_eq!(replies[0], command_usage_text());
        for required in [
            "/new", "/status", "/stop", "/needs", "/model", "/mode", "/help",
            "/mode yolo --confirm",
        ] {
            assert!(
                replies[0].contains(required),
                "`/help` 回复缺少 {required}：{}",
                replies[0]
            );
        }
        // 没有绑定会话也照样回 help（不查映射、不建 session）
        assert!(h
            .ctx
            .sessions
            .get(&SessionMap::key("feishu", "oc_chat", None))
            .await
            .is_none());
        assert_eq!(
            audit_statuses(&h.ctx),
            vec![crate::daemon::connectors::audit::AuditStatus::Command]
        );
    }

    #[tokio::test]
    async fn help_command_works_for_any_allowlisted_user_not_just_admins() {
        // /help 没有 admin 门禁：白名单内任何用户都能看命令表。
        let h = harness_admin().await;
        let outcome = h
            .ctx
            .handle_inbound(inbound("ou_bob", "/help", false, false))
            .await;
        assert_eq!(outcome, InboundOutcome::CommandHandled);
        assert_eq!(h.replies(), vec![command_usage_text()]);
    }
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --lib connectors::context::tests::help_command`
Expected: FAIL —— Task 6 的占位只回 `帮助`，而断言要求等于 `command_usage_text()`。

- [x] **Step 3: 把占位换成命令表**

把 `handle_command` 的 `ReservedCommand::Help` 分支改成：

```rust
            ReservedCommand::Help => {
                reply(command_usage_text()).await;
                InboundOutcome::CommandHandled
            }
```

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test --lib connectors::context::tests`
Expected: PASS。

- [x] **Step 5: Commit**

```bash
git add src/daemon/connectors/context.rs
git commit -m "test(connectors): cover the /help reserved command"
```

---
### Task 8: `handle_command` 的 `/mode` 分支（tasks.md 3.3）

**Files:**
- Modify: `src/daemon/connectors/context.rs`（`handle_command` 的 `ReservedCommand::Mode(_)` 占位替换为真实实现；`mod tests` 末尾追加用例）

**Interfaces:**
- Consumes: Task 3 的 `self.identity.is_admin(&msg.user_id)`；Task 4 的 `self.sessions.entries_for_user(&self.platform, &msg.user_id)`；Task 5 的 `current_mode_snapshot(state, sid)`；Task 6 的 `parse_mode_arg` / `mode_label` / `MODE_USAGE` / `ModeArgs`；既有 `crate::daemon::handlers::set_session_mode_internal(state, &sid, mode)`（返回 `Result<Value, (StatusCode, Json<Value>)>`）、`self.sessions.get(key)`、`short_reason`、`short_id`。
- Produces: `/mode` 的 5 步分支顺序（门禁 → 参数校验 → 查询 → `--all` 批量 → 单会话切换），失败逐条 `warn` 不整体回滚；回复文案逐字使用「共享接口契约」里的固定字符串。

- [x] **Step 1: 写失败测试**

在 `src/daemon/connectors/context.rs` 的 `mod tests` 末尾追加（辅助函数 + 8 个用例）：

```rust
    /// 直接建一个 session 并把某个 chat 绑到它（可指定归属者）。
    async fn bind_owned_session(h: &Harness, chat: &str, owner: Option<&str>) -> String {
        let session = crate::daemon::handlers::create_session_internal(
            &h.state,
            Some(chat),
            None,
            Default::default(),
        )
        .await
        .expect("create session");
        let now = chrono::Utc::now();
        h.ctx
            .sessions
            .insert(crate::daemon::connectors::session_map::SessionMapEntry {
                session_id: session.id.clone(),
                platform: "feishu".into(),
                chat_id: chat.into(),
                thread_id: None,
                created_at: now,
                last_used_at: now,
                last_message_id: None,
                requested_by: owner.map(str::to_string),
            })
            .await
            .expect("seed mapping");
        session.id
    }

    /// 门禁：白名单内但不是 admin 的用户被拒绝，模式不变；admin_users 为空
    /// 时连白名单用户也一律拒绝（fail-closed）。
    #[tokio::test]
    async fn mode_command_is_refused_for_non_admins_and_when_no_admins_exist() {
        use crate::config::RootPermissionMode as M;

        // 有 admin 名单：ou_bob 在白名单内但不是管理员
        let h = harness_admin().await;
        let sid = bind_session(&h).await;
        h.sent.sent.lock().expect("sent lock").clear();
        let outcome = h
            .ctx
            .handle_inbound(inbound("ou_bob", "/mode accept_edits", false, false))
            .await;
        assert_eq!(outcome, InboundOutcome::CommandHandled);
        assert_eq!(
            h.replies(),
            vec!["无权限执行 /mode（仅 admin_users 中的用户可切换权限模式）".to_string()]
        );
        assert_eq!(
            h.state.effective_permission(&sid).await.root_mode,
            M::Propose,
            "非管理员不得改变模式（/new 建的会话初始为 Propose）"
        );

        // 空 admin 名单：谁都不行
        let h2 = harness(vec!["ou_alice".into()]).await;
        let sid2 = bind_session(&h2).await;
        h2.sent.sent.lock().expect("sent lock").clear();
        h2.ctx
            .handle_inbound(inbound("ou_alice", "/mode accept_edits", false, false))
            .await;
        assert_eq!(
            h2.replies(),
            vec!["无权限执行 /mode（仅 admin_users 中的用户可切换权限模式）".to_string()]
        );
        assert_eq!(h2.state.effective_permission(&sid2).await.root_mode, M::Propose);
    }

    /// 无参数＝查询：回复当前模式与来源（会话级 override / 跟随全局默认）。
    #[tokio::test]
    async fn mode_command_without_args_reports_mode_and_its_source() {
        let h = harness_admin().await;
        let sid = bind_session(&h).await; // /new → Propose override
        h.sent.sent.lock().expect("sent lock").clear();
        h.ctx
            .handle_inbound(inbound("ou_alice", "/mode", false, false))
            .await;
        assert_eq!(h.replies(), vec!["当前权限模式：propose（会话级）".to_string()]);
        assert_eq!(
            h.state.effective_permission(&sid).await.root_mode,
            crate::config::RootPermissionMode::Propose
        );

        // 没有 override 的 session → 跟随项目/全局默认
        let h2 = harness_admin().await;
        let _sid2 = bind_owned_session(&h2, "oc_chat", Some("ou_alice")).await;
        h2.sent.sent.lock().expect("sent lock").clear();
        h2.ctx
            .handle_inbound(inbound("ou_alice", "/mode", false, false))
            .await;
        assert_eq!(
            h2.replies(),
            vec!["当前权限模式：normal（跟随全局默认）".to_string()]
        );
    }

    /// 管理员单会话切换：只改当前 chat 映射的 session，回复「已切换为 <mode>」。
    #[tokio::test]
    async fn mode_command_switches_the_current_chat_session() {
        use crate::config::RootPermissionMode as M;
        let h = harness_admin().await;
        let sid = bind_session(&h).await;
        let other = bind_owned_session(&h, "oc_other", Some("ou_alice")).await;
        h.sent.sent.lock().expect("sent lock").clear();

        let outcome = h
            .ctx
            .handle_inbound(inbound("ou_alice", "/mode accept_edits", false, false))
            .await;
        assert_eq!(outcome, InboundOutcome::CommandHandled);
        assert_eq!(h.replies(), vec!["已切换为 accept_edits".to_string()]);
        assert_eq!(
            h.state.effective_permission(&sid).await.root_mode,
            M::AcceptEdits
        );
        assert_eq!(
            h.state.effective_permission(&other).await.root_mode,
            M::Normal,
            "其他 chat 的 session 不得被改动"
        );
    }

    /// yolo 缺 `--confirm` 时提示且不切换；带上 `--confirm` 才生效。
    #[tokio::test]
    async fn mode_command_requires_confirmation_for_yolo() {
        use crate::config::RootPermissionMode as M;
        let h = harness_admin().await;
        let sid = bind_session(&h).await;
        h.sent.sent.lock().expect("sent lock").clear();

        h.ctx
            .handle_inbound(inbound("ou_alice", "/mode yolo", false, false))
            .await;
        assert_eq!(
            h.replies(),
            vec!["yolo 需要二次确认，请发送 /mode yolo --confirm".to_string()]
        );
        assert_eq!(
            h.state.effective_permission(&sid).await.root_mode,
            M::Propose,
            "缺 --confirm 时不得切换"
        );

        h.sent.sent.lock().expect("sent lock").clear();
        h.ctx
            .handle_inbound(inbound("ou_alice", "/mode yolo --confirm", false, false))
            .await;
        assert_eq!(h.replies(), vec!["已切换为 yolo".to_string()]);
        assert_eq!(h.state.effective_permission(&sid).await.root_mode, M::Yolo);
    }

    /// `--all` 改该用户在**本平台**的全部会话，不动他人与其他平台的条目；
    /// 且不要求当前 chat 有映射。
    #[tokio::test]
    async fn mode_all_switches_only_this_users_feishu_sessions() {
        use crate::config::RootPermissionMode as M;
        let h = harness_admin().await;
        let first = bind_owned_session(&h, "oc_one", Some("ou_alice")).await;
        let second = bind_owned_session(&h, "oc_two", Some("ou_alice")).await;
        let someone_else = bind_owned_session(&h, "oc_bob", Some("ou_bob")).await;
        let legacy = bind_owned_session(&h, "oc_legacy", None).await;

        // 其他平台、同一 owner 的条目：不得被飞书 connector 的 --all 命中
        let other_platform = crate::daemon::handlers::create_session_internal(
            &h.state,
            Some("slack-one"),
            None,
            Default::default(),
        )
        .await
        .expect("create slack session");
        let now = chrono::Utc::now();
        h.ctx
            .sessions
            .insert(crate::daemon::connectors::session_map::SessionMapEntry {
                session_id: other_platform.id.clone(),
                platform: "slack".into(),
                chat_id: "sc_one".into(),
                thread_id: None,
                created_at: now,
                last_used_at: now,
                last_message_id: None,
                requested_by: Some("ou_alice".into()),
            })
            .await
            .expect("seed slack mapping");

        h.sent.sent.lock().expect("sent lock").clear();
        let outcome = h
            .ctx
            .handle_inbound(inbound("ou_alice", "/mode --all accept_edits", false, false))
            .await;
        assert_eq!(outcome, InboundOutcome::CommandHandled);
        assert_eq!(h.replies(), vec!["已切换 2 个会话（失败 0）".to_string()]);

        assert_eq!(
            h.state.effective_permission(&first).await.root_mode,
            M::AcceptEdits
        );
        assert_eq!(
            h.state.effective_permission(&second).await.root_mode,
            M::AcceptEdits
        );
        assert_eq!(
            h.state.effective_permission(&someone_else).await.root_mode,
            M::Normal,
            "他人会话不得被改动"
        );
        assert_eq!(
            h.state.effective_permission(&legacy).await.root_mode,
            M::Normal,
            "无 requested_by 的旧条目（--all 跳过）不得被改动"
        );
        assert_eq!(
            h.state.effective_permission(&other_platform.id).await.root_mode,
            M::Normal,
            "其他平台的条目不得被改动"
        );
    }

    /// `--all` 没有任何属主会话时给明确提示（不是静默成功），也不建会话。
    #[tokio::test]
    async fn mode_all_without_owned_sessions_says_so_and_writes_nothing() {
        let h = harness_admin().await;
        h.sent.sent.lock().expect("sent lock").clear();
        let outcome = h
            .ctx
            .handle_inbound(inbound("ou_alice", "/mode --all accept_edits", false, false))
            .await;
        assert_eq!(outcome, InboundOutcome::CommandHandled);
        assert_eq!(h.replies(), vec!["没有属于你的会话".to_string()]);
        assert!(h
            .ctx
            .sessions
            .get(&SessionMap::key("feishu", "oc_chat", None))
            .await
            .is_none());
    }

    /// 没有绑定映射时：查询与单会话切换都提示先发消息或 `/new`，**不建会话**。
    #[tokio::test]
    async fn mode_command_without_mapping_tells_the_user_to_bind_and_creates_no_session() {
        let h = harness_admin().await;
        for text in ["/mode", "/mode accept_edits"] {
            h.sent.sent.lock().expect("sent lock").clear();
            let outcome = h
                .ctx
                .handle_inbound(inbound("ou_alice", text, false, false))
                .await;
            assert_eq!(outcome, InboundOutcome::CommandHandled, "{text}");
            assert_eq!(
                h.replies(),
                vec!["当前没有绑定会话，先发一条消息或 /new".to_string()],
                "{text}"
            );
            assert!(
                h.ctx
                    .sessions
                    .get(&SessionMap::key("feishu", "oc_chat", None))
                    .await
                    .is_none(),
                "{text} 不得创建映射"
            );
        }
        // `/new` 建的会话数必须是 0：唯一的 session 只可能来自本次 /new，而
        // 上面两条命令都没发 /new。
        let sessions = h.state.session_manager.list().await.expect("list sessions");
        assert!(
            sessions.is_empty(),
            "无映射的 /mode 不得创建 session，实际有 {} 个",
            sessions.len()
        );
    }

    /// 非法参数（乱写的模式、`plan`、未知 flag、多余 token）→ 用法提示且不改模式。
    #[tokio::test]
    async fn mode_command_rejects_unknown_values_and_flags_with_usage() {
        use crate::config::RootPermissionMode as M;
        let h = harness_admin().await;
        let sid = bind_session(&h).await;
        let usage = format!(
            "用法：{MODE_USAGE}；可用模式：normal | accept_edits | propose | yolo"
        );

        for text in [
            "/mode crazy",
            "/mode plan",
            "/mode --force accept_edits",
            "/mode accept_edits extra",
        ] {
            h.sent.sent.lock().expect("sent lock").clear();
            let outcome = h
                .ctx
                .handle_inbound(inbound("ou_alice", text, false, false))
                .await;
            assert_eq!(outcome, InboundOutcome::CommandHandled, "{text}");
            assert_eq!(h.replies(), vec![usage.clone()], "{text}");
            assert_eq!(
                h.state.effective_permission(&sid).await.root_mode,
                M::Propose,
                "{text} 不得改变模式"
            );
        }
    }

    /// `/mode` 大小写不敏感（值与命令本身），`--confirm` 配非 yolo 无副作用。
    #[tokio::test]
    async fn mode_command_is_case_insensitive_and_ignores_confirm_for_non_yolo() {
        use crate::config::RootPermissionMode as M;
        let h = harness_admin().await;
        let sid = bind_session(&h).await;
        h.sent.sent.lock().expect("sent lock").clear();
        h.ctx
            .handle_inbound(inbound("ou_alice", "/MODE Accept_Edits --confirm", false, false))
            .await;
        assert_eq!(h.replies(), vec!["已切换为 accept_edits".to_string()]);
        assert_eq!(
            h.state.effective_permission(&sid).await.root_mode,
            M::AcceptEdits
        );
    }
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --lib connectors::context::tests::mode_`
Expected: FAIL — 现在 `Mode(_)` 还是 Task 6 的占位分支，只会回 `用法：{MODE_USAGE}`。

- [x] **Step 3: 实现 `Mode` 分支**

把 `handle_command` 里的 `ReservedCommand::Mode(_) => { … }` 占位整个替换为：

```rust
            ReservedCommand::Mode(args) => {
                use crate::config::agent::RootPermissionMode;

                // 1) 门禁：非管理员（含 admin_users 为空）一律拒绝，不改模式。
                if !self.identity.is_admin(&msg.user_id) {
                    reply(
                        "无权限执行 /mode（仅 admin_users 中的用户可切换权限模式）".to_string(),
                    )
                    .await;
                    return InboundOutcome::CommandHandled;
                }

                // 2) 参数校验先于业务分支：非法值绝不能退化成一个「查询」。
                let parsed = match args.mode.as_deref() {
                    None => None,
                    Some(raw) => match parse_mode_arg(raw) {
                        Some(mode) => Some(mode),
                        None => {
                            reply(format!(
                                "用法：{MODE_USAGE}；可用模式：normal | accept_edits | propose | yolo"
                            ))
                            .await;
                            return InboundOutcome::CommandHandled;
                        }
                    },
                };
                // yolo 必须二次确认（admin 已由上面的门禁保证）。
                if parsed == Some(RootPermissionMode::Yolo) && !args.confirm {
                    reply("yolo 需要二次确认，请发送 /mode yolo --confirm".to_string()).await;
                    return InboundOutcome::CommandHandled;
                }

                // 3) 查询：没有 mode 参数（此时 --all / --confirm 被忽略）。
                let Some(target) = parsed else {
                    let Some(sid) = self.sessions.get(key).await.map(|e| e.session_id) else {
                        reply("当前没有绑定会话，先发一条消息或 /new".to_string()).await;
                        return InboundOutcome::CommandHandled;
                    };
                    let (entry, is_override) = current_mode_snapshot(state, &sid).await;
                    reply(format!(
                        "当前权限模式：{}{}",
                        mode_label(entry.root_mode),
                        if is_override {
                            "（会话级）"
                        } else {
                            "（跟随全局默认）"
                        }
                    ))
                    .await;
                    return InboundOutcome::CommandHandled;
                };

                // 4) 批量 `--all`：不要求当前 chat 有映射，逐条切换并计数。
                if args.all {
                    let entries = self
                        .sessions
                        .entries_for_user(&self.platform, &msg.user_id)
                        .await;
                    if entries.is_empty() {
                        reply("没有属于你的会话".to_string()).await;
                        return InboundOutcome::CommandHandled;
                    }
                    let mut ok = 0usize;
                    let mut failed = 0usize;
                    for entry in &entries {
                        match crate::daemon::handlers::set_session_mode_internal(
                            state,
                            &entry.session_id,
                            target,
                        )
                        .await
                        {
                            Ok(_) => ok += 1,
                            Err((status, body)) => {
                                failed += 1;
                                tracing::warn!(
                                    session_id = %entry.session_id,
                                    %status,
                                    error = %body,
                                    "connector /mode --all failed for one session"
                                );
                            }
                        }
                    }
                    reply(format!("已切换 {ok} 个会话（失败 {failed}）")).await;
                    return InboundOutcome::CommandHandled;
                }

                // 5) 单会话切换：只改当前 chat 映射的 session；无映射不建会话。
                let Some(sid) = self.sessions.get(key).await.map(|e| e.session_id) else {
                    reply("当前没有绑定会话，先发一条消息或 /new".to_string()).await;
                    return InboundOutcome::CommandHandled;
                };
                match crate::daemon::handlers::set_session_mode_internal(state, &sid, target).await {
                    Ok(_) => reply(format!("已切换为 {}", mode_label(target))).await,
                    Err((_, body)) => {
                        let reason = body["error"].as_str().unwrap_or("未知错误");
                        reply(format!("切换失败：{}", short_reason(reason))).await;
                    }
                }
                InboundOutcome::CommandHandled
            }
```

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test --lib connectors::context::tests`
Expected: PASS（8 个新用例 + 既有用例不回归）。

若「无映射不得建会话」那条断言因 `session_manager.list()` 的既有实现而误报（例如它列的是所有项目），改为直接读 `h.ctx.sessions.get(...)` 的两处断言即可，会话数断言可去掉并在 PR 里说明。

- [x] **Step 5: Commit**

```bash
git add src/daemon/connectors/context.rs
git commit -m "feat(connectors): implement the admin-gated /mode reserved command"
```

---

### Task 9: `/status` 追加当前 permission mode（tasks.md 3.4）

**Files:**
- Modify: `src/daemon/connectors/context.rs`（`ReservedCommand::Status` 分支 554-569 行；既有断言 1771-1805 行附近同步更新；`mod tests` 末尾追加新用例）

**Interfaces:**
- Consumes: Task 5 的 `current_mode_snapshot(state, sid)`；Task 6 的 `mode_label`。
- Produces: `/status` 有绑定时回复 `会话 <id8> 空闲（权限模式：<mode>）` / `会话 <id8> 运行中（run <rid8>）（权限模式：<mode>）`；无绑定时仍是 `当前没有绑定会话`（**不变**）。

- [x] **Step 1: 写失败测试**

```rust
    /// `/status` 在有绑定时追加权限模式；无绑定时文案保持原样。
    #[tokio::test]
    async fn status_command_reports_the_current_permission_mode() {
        use crate::config::RootPermissionMode as M;
        let h = harness_admin().await;
        let sid = bind_session(&h).await; // /new → Propose override
        h.sent.sent.lock().expect("sent lock").clear();

        h.ctx
            .handle_inbound(inbound("ou_alice", "/status", false, false))
            .await;
        assert_eq!(
            h.replies(),
            vec![format!("会话 {} 空闲（权限模式：propose）", short_id(&sid))]
        );

        // 切换后再看 /status：模式跟着变
        crate::daemon::handlers::set_session_mode_internal(&h.state, &sid, M::AcceptEdits)
            .await
            .expect("set_session_mode_internal");
        h.sent.sent.lock().expect("sent lock").clear();
        h.ctx
            .handle_inbound(inbound("ou_alice", "/status", false, false))
            .await;
        assert_eq!(
            h.replies(),
            vec![format!(
                "会话 {} 空闲（权限模式：accept_edits）",
                short_id(&sid)
            )]
        );

        // 无绑定：文案不变（不带权限模式后缀）
        let h2 = harness_admin().await;
        h2.ctx
            .handle_inbound(inbound("ou_alice", "/status", false, false))
            .await;
        assert_eq!(h2.replies(), vec!["当前没有绑定会话".to_string()]);
    }
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --lib connectors::context::tests::status_command_reports_the_current_permission_mode`
Expected: FAIL — 实际回复是 `会话 … 空闲`（没有 `（权限模式：…）` 后缀）。

- [x] **Step 3: 改 `Status` 分支**

把 `handle_command` 的 `ReservedCommand::Status` 分支整段替换为（`Some(sid)` 时先取一次快照再分「运行中 / 空闲」两支；`None` 分支**不动**）：

```rust
            ReservedCommand::Status => {
                match self.sessions.get(key).await.map(|e| e.session_id) {
                    None => reply("当前没有绑定会话".to_string()).await,
                    Some(sid) => {
                        let (entry, _) = current_mode_snapshot(state, &sid).await;
                        let mode_note = format!("（权限模式：{}）", mode_label(entry.root_mode));
                        if state.session_runs.is_active(&sid) {
                            let rid = state.session_runs.active_run_id(&sid).unwrap_or_default();
                            reply(format!(
                                "会话 {} 运行中（run {}）{mode_note}",
                                short_id(&sid),
                                short_id(&rid)
                            ))
                            .await
                        } else {
                            reply(format!("会话 {} 空闲{mode_note}", short_id(&sid))).await
                        }
                    }
                }
                InboundOutcome::CommandHandled
            }
```

同时把既有测试 `status_and_stop_commands_report_and_cancel_the_active_run`（约 1771-1805 行）里两条**精确字符串**断言改成带后缀的版本：

```rust
        assert_eq!(
            h.replies(),
            vec![format!(
                "会话 {} 空闲（权限模式：normal）",
                sid8(&session.id)
            )]
        );
```

```rust
        assert_eq!(
            h.replies().last().cloned().unwrap(),
            format!(
                "会话 {} 运行中（run {}）（权限模式：normal）",
                sid8(&session.id),
                sid8("run-abcdefgh")
            )
        );
```

（该用例里 session 是 `create_session_internal` 直接建的、没有 override，所以模式是 `normal`。若实现里发现实际值不同，以 `h.state.effective_permission(&session.id).await.root_mode` 的真实值为准并在 PR 说明。）

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test --lib connectors`
Expected: PASS（`/status` 相关全部用例）。

- [x] **Step 5: Commit**

```bash
git add src/daemon/connectors/context.rs
git commit -m "feat(connectors): show the permission mode in the /status reply"
```

---

### Task 10: 文档 `docs/CONNECTORS.md`（tasks.md 4.1）

**Files:**
- Modify: `docs/CONNECTORS.md`（架构数据流 42 行、配置表 84-96 行、热更新段落 92-102 行、Security model 126-152 行、Live smoke test checklist 188-212 行）

**Interfaces:**
- Consumes: Task 8 的最终行为与文案、Task 1 的 `admin_users`、Task 9 的 `/status` 变化、Task 2 的指纹字段清单。
- Produces: 文档与实现一致（任务边界 4.1 要求「人工检查」）。

- [x] **Step 1: 数据流行加 `/mode` `/help`**

`docs/CONNECTORS.md:42`：

```
  audit → allowlist → reserved command (/new /status /stop /needs /model /mode /help)
```

- [x] **Step 2: 配置示例加 `admin_users`**

在 `docs/CONNECTORS.md:60-80` 的 JSON 示例里，`allow_chats` 之后（`display_names` 之前）插入：

```json
      "admin_users": ["ou_xxxxxxxx"],
```

- [x] **Step 3: 配置表加一行**

在配置表里 `allow_users` 那行之后插入：

```markdown
| `admin_users` | **Required for `/mode`** — list of `open_id`s allowed to view or switch a session's permission mode from the chat. Empty (the default) means nobody can: `/mode` replies 「无权限」 to everyone, **including** users in `allow_users`. Exact match, case-sensitive, no `"*"` wildcard. Being in `allow_users` never implies admin. |
```

- [x] **Step 4: 热更新段落补 `admin_users`**

把 92-96 行那段开头改为把 `admin_users` 纳入清单，并在末句说明它同样触发重连：

```markdown
**Config changes take effect live.** `allow_users`, `allow_chats`,
`display_names`, the credential refs, `permission_mode`, `api_base` and
`admin_users` are fingerprinted (`integrations.connectors.feishu` normalized
JSON). When the fingerprint changes — via the settings watcher on the next
tick, or a `PUT /api/v1/connectors/:platform` — `reconcile` **hot-restarts**
the running connector with a freshly built context, so e.g. removing someone
from `allow_users` revokes their access immediately, or adding an `admin_users`
entry immediately grants `/mode` (no need to disable+enable or restart the
daemon). A change that only reorders `allow_users` / `allow_chats` /
`admin_users` / `display_names`, or flips `permission_mode` between `null` and
`propose`, does **not** restart anything (identical runtime semantics).
```

- [x] **Step 5: 新增「Chat commands」小节**

在 `## Security model`（126 行）**之前**插入：

````markdown
## Chat commands

Reserved commands are handled by the connector itself and never reach the
session; any other `/…` text (e.g. `/comet build`) is forwarded as ordinary
prose. Send `/help` in the chat for the list.

| Command | What it does |
|:--|:--|
| `/new` | Create a fresh session and bind this chat to it. |
| `/status` | Report the bound session's state (running/idle) **and** its current permission mode. |
| `/stop` | Cancel the session's active run. |
| `/needs` | List the pending *Needs you* items for this session. |
| `/model [provider/name]` | Show or switch **this session's** model (session override, never global). |
| `/mode [mode]` | Show or switch this session's permission mode. **Admin-only.** |
| `/help` | List these commands. |

### `/mode`

`/mode` is gated by `admin_users` (see the config table). With an empty
`admin_users` it is unavailable to everyone. Accepted values are `normal`,
`accept_edits`, `propose` and `yolo` (case-insensitive); `plan` is **not**
accepted — connector sessions never use it.

```
/mode                      # show the current mode + where it comes from
/mode accept_edits         # switch the session bound to THIS chat
/mode --all accept_edits   # switch every session this user created on this platform
/mode yolo --confirm       # yolo always needs the explicit --confirm
/mode --all yolo --confirm # batch escalation: admin + --confirm, both required
```

- **`yolo` needs `--confirm`.** `/mode yolo` alone replies
  「yolo 需要二次确认」 and changes nothing.
- **`--all` scope** = the sessions *you* created on *this* platform
  (`requested_by == your open_id`). Sessions created before this field existed
  have no recorded owner and are deliberately skipped — send `/new` to rebind,
  or switch them one at a time from their own chat.
- **`/mode` never creates a session.** A chat with no mapping yet is told to
  send a message or `/new` first.
- Switches are written through the same path as the Web/TUI permission-mode
  endpoint, so both clients update live and the override persists with the
  session.
````

- [x] **Step 6: Security model 加一条**

在 `## Security model` 的 `**Allowlist == you.**` 条目之后插入：

```markdown
- **Chat-driven escalation needs an admin.** `/mode` is refused unless the
  sender is in `admin_users`; `yolo` additionally requires `--confirm`. Keep
  `admin_users` empty (or strictly to your own `open_id`) on shared bots —
  `allow_users` alone grants conversation, not mode switching.
```

- [x] **Step 7: 联调清单加两条**

在 `## Live smoke test checklist` 的第 8 条之后插入：

```markdown
8a. Non-admin in `allow_users`: `/mode accept_edits` replies 「无权限」 and the
    Web/TUI permission chip does not change. Admin: `/mode` shows the current
    mode, `/mode accept_edits` switches it and the chip updates live;
    `/mode yolo` is refused, `/mode yolo --confirm` applies. `/help` lists all
    seven commands.
```

- [x] **Step 8: Commit**

```bash
git add docs/CONNECTORS.md
git commit -m "docs(connectors): document /mode, /help and admin_users"
```

---

### Task 11: 端到端集成验证（tasks.md 4.3）

**Files:**
- Modify: `tests/integration/connectors.rs`（文件末尾追加；该文件已在 `tests/integration/main.rs:11` 里注册为 `mod connectors;`）

**Interfaces:**
- Consumes: `spawn_daemon_isolated(|settings| …)`（`tests/integration/daemon_harness.rs:40`）、`wgenty_code::daemon::connectors::build_context("feishu", &d.state)`、`handle_inbound`、`InboundMessage`、`InboundOutcome`、`SessionMap::key`、`d.state.effective_permission(&sid)`、`d.state.sessions`/`d.state.session_runs`（该文件 585-640 行的既有用例是模板）。
- Produces: 一条经**真实 `build_context`**（即 `cfg.admin_users` → `IdentityMap`）的端到端用例，证明 `admin_users` 配置 → 命令门禁 → `set_session_mode_internal` → `effective_permission` 的整条链路。

- [x] **Step 1: 写失败测试**

在 `tests/integration/connectors.rs` 末尾追加：

```rust
// ── /mode end-to-end through build_context (tasks.md 4.3) ────────────────────

/// delta spec `im-connector-framework`「Permission mode slash command is
/// admin-gated」 + `feishu-connector`「Admin users gate permission mode
/// changes」: the real `build_context` must build the `IdentityMap` from
/// `admin_users`, and `/mode` must funnel into `set_session_mode_internal` so
/// `state.effective_permission` reflects the switch.
#[tokio::test]
async fn mode_command_switches_permission_mode_only_for_configured_admins() {
    use wgenty_code::config::RootPermissionMode as M;
    use wgenty_code::daemon::connectors::context::{InboundMessage, InboundOutcome};
    use wgenty_code::daemon::connectors::session_map::SessionMap;

    let d = spawn_daemon_isolated(|settings| {
        let feishu = &mut settings.integrations.connectors.feishu;
        feishu.allow_users = vec!["ou_alice".into(), "ou_bob".into()];
        // 只有 ou_alice 是管理员；ou_bob 在白名单内但不是。
        feishu.admin_users = vec!["ou_alice".into()];
    })
    .await;
    let ctx = wgenty_code::daemon::connectors::build_context("feishu", &d.state)
        .expect("feishu connector context");

    let message = |user: &str, text: &str| InboundMessage {
        platform: "feishu".into(),
        user_id: user.into(),
        user_name: user.into(),
        chat_id: "oc_1234567890".into(),
        thread_id: None,
        text: text.into(),
        mentions_bot: false,
        is_group: false,
        message_id: Some("om_1".into()),
    };

    // 1) `/new` 建会话并写入映射（归属者 = ou_alice）。
    assert_eq!(
        ctx.handle_inbound(message("ou_alice", "/new")).await,
        InboundOutcome::CommandHandled
    );
    let key = SessionMap::key("feishu", "oc_1234567890", None);
    let mapped = ctx.sessions.get(&key).await.expect("session mapping");
    let sid = mapped.session_id.clone();
    assert_eq!(
        mapped.requested_by.as_deref(),
        Some("ou_alice"),
        "建会话时必须记下归属者（--all 依赖它）"
    );
    assert_eq!(
        d.state.effective_permission(&sid).await.root_mode,
        M::Propose,
        "connector 建的会话初始为 Propose"
    );

    // 2) 白名单内但非管理员：拒绝，模式不变。
    assert_eq!(
        ctx.handle_inbound(message("ou_bob", "/mode accept_edits")).await,
        InboundOutcome::CommandHandled
    );
    assert_eq!(
        d.state.effective_permission(&sid).await.root_mode,
        M::Propose,
        "非管理员不得切换模式"
    );

    // 3) 管理员：切换生效。
    assert_eq!(
        ctx.handle_inbound(message("ou_alice", "/mode accept_edits")).await,
        InboundOutcome::CommandHandled
    );
    assert_eq!(
        d.state.effective_permission(&sid).await.root_mode,
        M::AcceptEdits
    );

    // 4) yolo 需 --confirm：先拒绝，再生效。
    ctx.handle_inbound(message("ou_alice", "/mode yolo")).await;
    assert_eq!(
        d.state.effective_permission(&sid).await.root_mode,
        M::AcceptEdits,
        "缺 --confirm 不得切到 yolo"
    );
    ctx.handle_inbound(message("ou_alice", "/mode yolo --confirm")).await;
    assert_eq!(d.state.effective_permission(&sid).await.root_mode, M::Yolo);

    // 5) `/status` 反映当前模式。
    ctx.handle_inbound(message("ou_alice", "/status")).await;
    // （回复 sink 未在此用例安装，故只断言持久化状态。）

    d.state.connectors.shutdown_all().await;
}
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test --test integration connectors::mode_command_switches_permission_mode_only_for_configured_admins`
Expected: FAIL — `admin_users` 不存在（若 Task 1 未做）或 `requested_by` 不存在（若 Task 4 未做）或非管理员被错误允许。

- [x] **Step 3: 不新增实现**

本 Task 不写实现代码：链路（`admin_users` → `IdentityMap` → 门禁 → `set_session_mode_internal`）已由 Task 1/3/8 完成。若本用例失败，说明前面某个 Task 的接线有缺口——**修实现，不要改断言**。

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test --test integration connectors::`
Expected: PASS（含既有 connector 集成用例：`disabled_connector_creates_no_task_and_status_is_visible`、`connector_created_session_is_listable_with_origin_metadata` 等）。

- [x] **Step 5: Commit**

```bash
git add tests/integration/connectors.rs
git commit -m "test(connectors): cover /mode end-to-end through build_context"
```

---

### Task 12: 质量门与 OpenSpec 校验（tasks.md 4.2、4.4）

**Files:**
- 不改代码；只跑验证并根据结果修复。

**Interfaces:**
- Consumes: Task 1-11 的全部改动。
- Produces: CI 等效的全绿结果 + `openspec validate` 通过。

- [x] **Step 1: 格式化与 lint**

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
```

Expected: clippy 输出零 warning（`-D warnings` 下任何 warning 即 exit≠0）。常见点：`redundant_clone`（`args.mode` / `msg.user_id` 的克隆）、未使用的 `pub` 常量（`COMMAND_USAGE` / `MODE_USAGE` 若只在测试里用，需确保生产路径也在用——`command_usage_text()` 与用法回复已消费它们）、`needless_return`、`if let` 嵌套可合并。若 `handle_command` 变得过长影响可读性，可把 `Mode` 分支抽成私有 `async fn handle_mode_command(&self, state, args, key, channel, msg) -> InboundOutcome`——但**必须**保持本计划给出的回复文案与分支顺序不变。

- [x] **Step 2: connector 单测与集成测试**

```bash
cargo test --lib connectors
cargo test --test integration connectors::
```

Expected: 全绿。

- [x] **Step 3: 全量测试（CI 等效）**

```bash
cargo test --all
```

Expected: 全绿（重点确认 `daemon::state::tests::*fingerprint*`、`daemon::handlers::tests::*permission_mode*`、`config::services::tests::*` 无回归）。

- [x] **Step 4: OpenSpec 校验**

```bash
openspec validate feishu-slash-mode-commands --strict
```

Expected: `valid`。

若本机没有 `openspec` CLI（`command not found`），按以下清单人工核对并把结果写进 PR 评论：

1. `openspec/changes/feishu-slash-mode-commands/proposal.md` 存在且有 `## Why` / `## What Changes` / `## Capabilities`。
2. `specs/im-connector-framework/spec.md` 与 `specs/feishu-connector/spec.md` 存在，各自用 `## MODIFIED Requirements` / `## ADDED Requirements` 分节，每条 Requirement 下至少一个 `#### Scenario:` 且含 `**WHEN**` / `**THEN**`。
3. `tasks.md` 的 13 项全部有对应实现在本 PR 中（对照下「Canonical Spec 场景覆盖表」）。
4. 每个 scenario 都能在 `cargo test --lib connectors` / `cargo test --test integration connectors::` 里指到一个用例（见覆盖表）。

- [x] **Step 5: 勾选 tasks.md**

把 `openspec/changes/feishu-slash-mode-commands/tasks.md` 的 13 个 `- [ ]` 改为 `- [x]`（`sed -i '' 's/^- \[ \]/- [x]/'` 或手工），**每个已完成项逐一核对**——不要批量勾选未实现项。

- [x] **Step 6: Commit**

```bash
git add openspec/changes/feishu-slash-mode-commands/tasks.md
git commit -m "chore(openspec): tick off feishu-slash-mode-commands tasks"
```

---
## Canonical Spec 场景覆盖表

设计文档 §5 的正确性要求：spec 的每个 scenario 都能指到一个用例。

| Spec / Scenario | 由哪个 Task 实现 | 对应测试 |
|---|---|---|
| framework「/new 新建 session」 | 既有（Task 3 只改 `IdentityMap::new` 签名） | `context.rs::new_command_names_the_session_with_platform_and_chat_tail_metadata_and_propose_mode`（既有） |
| framework「/stop 取消」 | 既有 | `context.rs::status_and_stop_commands_report_and_cancel_the_active_run`（既有，Task 9 更新了 `/status` 断言） |
| framework「/help 列出命令」 | Task 6（解析 + 命令表）、Task 7（回复） | `context.rs::help_command_lists_every_reserved_command_and_is_audited_as_command`、`help_command_works_for_any_allowlisted_user_not_just_admins` |
| framework「未知斜杠命令透传」 | Task 6（`/mode` 分支不吞未知命令） | `context.rs::help_command_parses_and_mode_prefixes_do_not_match`、`reserved_commands_are_exact_and_case_insensitive`（既有） |
| framework「非管理员被拒绝」 | Task 3（`is_admin`）、Task 8 | `context.rs::mode_command_is_refused_for_non_admins_and_when_no_admins_exist`、`tests/integration/connectors.rs::mode_command_switches_permission_mode_only_for_configured_admins` |
| framework「管理员查询当前模式」 | Task 5（快照）、Task 8 | `context.rs::mode_command_without_args_reports_mode_and_its_source` |
| framework「yolo 缺少确认被拒绝」 | Task 8 | `context.rs::mode_command_requires_confirmation_for_yolo`、集成用例步骤 4 |
| framework「yolo 二次确认生效」 | Task 8 | 同上 |
| framework「非法模式被拒绝」 | Task 6（`parse_mode_arg`）、Task 8 | `context.rs::mode_command_rejects_unknown_values_and_flags_with_usage` |
| framework「默认只改当前会话」 | Task 8 | `context.rs::mode_command_switches_the_current_chat_session` |
| framework「--all 批量修改」 | Task 4（`entries_for_user`）、Task 8 | `context.rs::mode_all_switches_only_this_users_feishu_sessions` |
| framework「无会话时提示绑定」 | Task 8 | `context.rs::mode_command_without_mapping_tells_the_user_to_bind_and_creates_no_session` |
| feishu「缺省 admin_users 无人可切 mode」 | Task 1、Task 3、Task 8 | `context.rs::mode_command_is_refused_for_non_admins_and_when_no_admins_exist`（第二个断言块）、`config::services::tests::admin_users_defaults_to_empty_and_roundtrips` |
| feishu「配置 admin_users 后可切 mode」 | Task 1、Task 3、Task 8 | `tests/integration/connectors.rs::mode_command_switches_permission_mode_only_for_configured_admins` |
| feishu「修改 admin_users 触发配置生效」 | Task 2 | `daemon::state::tests::connector_fingerprint_detects_admin_users_change_and_is_order_stable` |

其它设计约束的落点：

| 设计约束 | Task |
|---|---|
| `admin_users` 精确匹配 / 区分大小写 / `*` 不通配 / 空白过滤 | Task 3（`identity.rs::is_admin_is_exact_fail_closed_and_never_wildcarded`） |
| `admin_users` 纳入指纹且排序稳定 | Task 2 |
| `requested_by` 旧文件为 `None`、`--all` 保守跳过 | Task 4（`session_map.rs::requested_by_roundtrips_and_old_documents_load_as_none`、`entries_for_user_returns_only_that_platform_and_owner`） |
| 未知 flag / 多余 token 不静默丢弃 | Task 6（`mode_command_keeps_unexpected_tokens_so_the_handler_can_reply_usage`） |
| 命令表单一来源（`/help` 与测试共用） | Task 6 + Task 7 |
| `/status` 追加 mode 且前缀兼容 | Task 9 |
| 无新持久化写路径（复用 `set_session_mode_internal`） | Task 8 |
| 文档与安全说明 | Task 10 |
| OpenSpec 校验 | Task 12 |

## 实施顺序与审查门

**顺序（与 tasks.md 分组一致，但把依赖链显式化）：**

1. **Task 1 → Task 2 → Task 3**（配置 → 指纹 → 身份）。审查门：`admin_users` 改动能热重启、`is_admin` fail-closed、所有 `IdentityMap::new` 调用点已更新（`cargo check --all-targets` 通过）。
2. **Task 4**（会话归属 + `--all` 取数）。审查门：旧 `sessions.json` 兼容、touch 路径不回填归属。
3. **Task 6 → Task 7**（解析 + 命令表 + `/help`）。审查门：`/mode` 五种形式解析正确、未知命令仍透传、`/help` 与命令表同源。
4. **Task 5 → Task 8 → Task 9**（快照 → `/mode` 分支 → `/status`）。审查门：5 步分支顺序（尤其是「参数校验先于查询」）、`yolo` 双约束、`--all` 作用域精确、`/status` 前缀兼容。
5. **Task 10**（文档）。审查门：文档与实现逐条对齐（命令表、`admin_users` 语义、`--all` 跳过旧条目）。
6. **Task 11**（集成）→ **Task 12**（质量门 + openspec）。审查门：`cargo fmt` / `clippy -D warnings` / `cargo test --all` / `openspec validate --strict` 全通过。

每个 Task 结束都是一个可审查、可独立回滚的 commit（只 `git add` 该 Task「Files」列出的文件）。

**建议两段式审查（每个 Task 一次）：** 第一段查「实现是否满足 spec 与 Global Constraints」，第二段查「测试是否真能抓住回归」（例如故意把 `is_admin` 改成恒 `true`、把 `yolo` 的 `--confirm` 检查删掉、把 `entries_for_user` 的平台过滤去掉，确认对应用例变红）。

## 风险与已知取舍

- **旧 `sessions.json` 无 `requested_by`** → `--all` 跳过这些条目。已用「不回填、不报错、文档说明」处理（Task 4 + Task 10）。用户可 `/new` 重建或单会话 `/mode`。这条是 proposal / design 的 D5 既定取舍，**不要**在执行期改成「按 chat 归属推断」。
- **`admin_users` 区分大小写、不接受 `*`** → 配置里必须填精确的 `open_id`；文档与配置表已写明（Task 10）。与 `allow_users` 的 `*` 语义有意区分：一个 `*` 就能自我提权是设计上要避免的。
- **`--all` 部分失败** → 逐条 `warn` + 回复「已切换 N 个会话（失败 M）」，**不整体回滚**（模式切换幂等，可重试）。若要更强的一致性，需要跨 session 事务，超出本 change 范围。
- **改 `admin_users` 会热重启 connector**（短暂断开 + `reconnects` 计数）。这是既有指纹机制的通用行为，不是新增风险；`Global Constraints` 已确认「无新机制」。
- **`handle_command` 变长**（新增两个分支，`Mode` 约 70 行）→ 若可读性变差，按 Task 12 的建议抽 `handle_mode_command`；抽的时候必须保留分支顺序与文案。
- **`/status` 文案变化**影响两条既有精确断言（`context.rs:1771-1805`）。已列在 Task 9 里同步更新；这也是选「追加而非替换」的原因——只需要改这两条。
- **`MessageArgs.mode` 承载非法 token**（偏差 1）→ `mode` 里可能出现 `"--force accept_edits"` 这类值。所有消费点都必须经 `parse_mode_arg` 归一（返回 `None` → 用法回复），**不得**把 `args.mode` 直接当合法值用。Task 8 的实现顺序保证了这一点。
- **`--all` 无 mode**（偏差 3）→ 走查询分支，`all` / `confirm` 被忽略。若日后想让 `/mode --all` 报「缺少模式」，那是一次 spec 变更，不在本计划内。
- **`permissions.rs` 已被无关改动污染**（19 个脏文件）→ Task 5 必须用 `git add -p`，或执行期先开 worktree。误 `git add -A` 会把 `propose-readonly-shell-classifier` 的半成品带进本 change 的 commit。
- **`openspec` CLI 可能不存在**（本机已验证 `command not found`）→ Task 12 Step 4 给了人工核对清单；CI 里若也无该 CLI，则交给审核者在 PR 上确认。**不要**为了让命令通过而伪造 `openspec/` 文件。
