---
comet_change: im-connector-framework-feishu
role: technical-design
canonical_spec: openspec
status: draft
---

# IM Connector 审批体验与 Mode 切换提案

> 本文汇总 2026-01-01 飞书渠道实测中发现的 4 个问题，给出根因、方案与优先级。
> 关联设计：`2026-12-28-unattended-permission-profile-design.md`（Propose 模式）、
> `2026-12-27-needs-you-core-design.md`（收件箱）、`2026-12-31-im-connector-framework-feishu-design.md`（connector）。

## 背景与结论

Propose 模式是无人值守场景的刻意设计：只读工具直接执行，所有非只读调用在策略之前由
`propose_gate`（`src/permissions/propose.rs:47`）拦下等人批，审批只覆盖同进程内字节相同的重试、
永不持久化为规则。这个安全模型**不需要改**。

实测暴露的问题集中在**展示层与路由层**，不涉及审批权限本身：

| # | 问题 | 层次 | 严重度 |
|---|---|---|---|
| 1 | 飞书审批卡片不显示要执行的命令（盲批） | 展示 | 高 |
| 2 | `run_shell_command` 即使是 `git status` 也要批 | 分类 | 中（设计取舍） |
| 3 | 其他 session 的审批弹到当前 TUI/Web 上（Web 还会误路由到错误 session） | 路由 | 高 |
| 4 | connector 会话无法切换 permission mode，也无 `/mode` `/model` 命令 | 入口 | 中 |

---

## 问题 1：飞书审批卡片看不到命令（高）

### 现象

飞书收到的审批只有一行：`run_shell_command: propose mode: run_shell_command is not read-only and needs approval`。
用户在不知道命令内容的情况下被要求批准。

### 根因

`permission_card`（`src/daemon/connectors/cards.rs:123-147`）**已经**会渲染 `approval.command`，
但 `command` 字段在 Propose 路径下永远为 `None`。来源是 `resolve_ask`（`src/daemon/run_loop.rs:858-869`）：

```rust
let mut approval = StructuredApproval::policy_ask(...);
if let Some(path) = perm.session_rule.strip_prefix("path:") {
    approval.paths = vec![path.to_string()];
} else if let Some(cmd) = perm.session_rule.strip_prefix("command:") {
    approval.command = Some(cmd.to_string());
}
```

`command` 是从 `session_rule` 前缀反推的。Normal 模式下 `validate_command` 生成 `command:<cmd>` 规则
所以能填上；Propose 的规则是 `propose:<tool>:<digest>`（`propose.rs:116-129`），两个前缀都不匹配。

`needs_you_sink.rs:72-75` 的注释写明设计假设是"live prompt shows the full command"，
但 IM 渠道没有 live prompt，只有收件箱摘要——假设在 connector 场景下不成立。

### 方案（P0，小改）

在 `resolve_ask` 构造 `StructuredApproval` 时，**直接从 `req.arguments` 提取**，不再依赖 `session_rule` 前缀：

- `run_shell_command` / `start_shell_session` / `background` → `args.command`
- `write_stdin` → `args.chars`
- `file_write` / `file_edit` / `apply_patch` → `args.path` / `args.file_path`
- `git_operations` → `args.operation` + `args`
- 其他 → `human_summary` 兜底

同时把 `propose_permission_request` 的 `reason` 从
`"propose mode: {tool} is not read-only and needs approval"` 改为
`"propose mode: {tool}: {参数摘要(≤120字符)}"`，让 needs-you 收件箱的 `summary` 也能看到内容。

抽取逻辑建议放在 `src/teams/permission_bridge.rs` 作为 `StructuredApproval::describe_args(tool, &args)`，
供 daemon 与 CLI headless 两个 ToolPort 复用。

**不变的东西**：`propose_rule_matches` 仍按完整 digest 校验，`is_propose_rule` 仍拒绝"Always"，
审批范围与安全语义零变化。

### 测试

- `run_loop.rs` 单测：Propose + `run_shell_command{command:"ls"}` → `approval.command == Some("ls")`
- `cards.rs` 单测：Propose 卡片 body 包含命令文本
- `propose.rs` 单测：`reason` 包含参数摘要；超长命令截断到 200 字符（复用 `command_summary`）

---

## 问题 2：只读 shell 命令也要审批（中，设计取舍）

### 现象

`git status`、`ls`、`rg` 这类纯只读命令在 Propose 下同样触发审批。

### 根因

`propose_gate` 的分类器只有 `Tool::is_read_only()`，是**工具级**判定。
`run_shell_command` 作为工具整体被归类为非只读。设计文档 Non-Goals 明确写了：

> Parameter-level rules ("allow `git status` but not `git commit`" as a *rule*). `is_read_only()` is the only classifier.

这是为了防止 `git status; rm -rf /` 绕过。

### 方案（P2，中等改动，需单独设计）

给 `Tool` trait 新增 `fn is_read_only_call(&self, args: &Value) -> bool { self.is_read_only() }`，
`propose_gate` 改为调用它。对 shell 工具实现一个**保守的参数级分类器**：

- 解析为单命令（无 `;` `&&` `||` `|` `>` `>>` `$()` `` ` `` `eval` `xargs` `sh -c`）
- 命令在白名单内：`git status|log|diff|branch|show|remote`、`ls`、`cat`、`head`、`tail`、
  `rg`、`grep`、`find`、`pwd`、`which`、`echo`、`wc`
- 任一条件不满足 → 降级为 `ForceAsk`

白名单外的命令一律走原有审批。**不引入用户可配置规则**，避免配置错误导致提权。

### 缓解（无需改代码）

- 让模型用 `grep` / `glob` / `file_read` / `view` / `lsp` 等只读工具替代 shell 查询
- 有人值守时切 `accept_edits`（见问题 4）

---

## 问题 3：其他 session 的审批弹到当前界面（中）

### 现象

在 TUI 里开着 session A，飞书里 session B 触发的审批会直接弹到 A 的界面上。

### 根因

`trace_hub()` 是**进程全局** broadcast（`src/teams/trace_sink.rs:48`），
`permission_bridge.rs:195-203` 注释直接写了 "the live stream is global anyway"。
所有 SSE 订阅者都收到 `permission_pending`。各端处理方式不同：

| 端 | 行为 | 是否乱弹 |
|---|---|---|
| Web | 见下文，**两条路径都会乱弹** | **是** |
| TUI | `server_side.rs:474` 收到即弹 server-side popup | **是** |
| 飞书 | `cards.rs:302-345` 从 `needs_you_store` 按 session 补发 | 否 |

**Web 端的两条乱弹路径**：

1. **fallback 路由错 session**（`usePermissionTrace.ts:49-56`）：`routeTarget` 三级查找，
   第三级是 `m.entries[m.activeId]`。connector session 在 Web 端从未打开过、本地
   `entries` 无记录、`daemonId` 也反查不到，于是审批**直接落到当前激活 tab**。
   这不是"弹在正确 session 上但打扰用户"，而是**路由到了错误的 session**。
2. **全局挂载**（`App.tsx:663`）：`PermissionModal` 挂在 App 层，`useSessionStore` 绑定
   当前激活 tab；fallback 推进来的请求立即以模态框形式打断。

TUI 的问题相对轻：只弹当前 session 的 popup，但仍然是无条件打断。

### 方案（P1，中等改动）

把"弹窗打断"改成"通知栏聚合 + 用户主动点开"，并修掉 Web 的 fallback 误路由。

**Web**
- **去掉 fallback 到 active session 的最后一级**（`usePermissionTrace.ts:55`）：
  `routeTarget` 查不到目标时返回 `null`，让请求进入全局通知而非误投当前 tab。
  这是乱弹的直接原因，单独修也能止血。
- 新增全局 `needsYouStore`（不绑定 session），`permission_pending` / `question_pending`
  无论是否路由成功都推入该 store
- `StatusBar` 显示 🔔 角标（pending 数量），点击打开 `NeedsYouPanel`
- 用户选中某条后再渲染 `PermissionModal`，resolve 时按该条的 `session_id` 调用端点
- 可配置项：`"currentSessionPopup": true` 时，`session_id == active` 的请求仍直接弹窗

**TUI**
- `server_side.rs` 的 popup 条件改为 `from == 当前 session`，否则只在状态栏显示指示器
- 加快捷键打开通知列表，复用 `list_pending_permissions` + needs-you 列表

**数据源已就绪**：`GET /api/v1/needs-you?status=pending`、`needs_you_changed` 全局事件、
`GET /tools/pending-permissions`。不需要新端点。

### 测试

- Web：connector session（本地 `entries` 无记录）的 `permission_pending` **不**写入 active
  session store，`needsYouStore` 长度 +1
- Web：非 active 但本地有记录的 session 请求同样进通知栏，`PermissionModal` 不渲染
- Web：`currentSessionPopup=true` 时 active session 仍弹窗
- TUI：`from != 当前 session` 时不弹 popup

---

## 问题 4：connector 会话无法切换 mode，无 slash 命令（中）

### 现象

- 飞书里发 `/model` `/mode` 会被当成普通文本
- connector 会话的 mode 在创建时一次性应用（`context.rs:717-719`），来源是
  `settings.json` 的 `connectors.feishu.permission_mode`，缺省 `Propose`
- 配置注释（`services.rs:130-131`）：`None → Propose at runtime (never Normal: connector input is untrusted chat text)`

### 现有能力

- `POST /api/v1/permission-mode`（`handlers/permissions.rs:290`）按 `session_id` 改，
  connector session 与普通 session 共用 `permission_modes` 存储，**API 层已能改**
- `set_session_mode_internal` 是 connector 创建时用的同一入口
- `settings.json` 的 `permission_mode` 启动时读取，**不支持热更新**（`connectors/mod.rs:99,207`）

### 方案 A：Web 端 connector 会话 mode 切换（P1，UI 改动）

`ModelModeChips` 已存在，只是没对 connector 来源的 session 展示。
放开后用户在 Web 侧切，飞书会话下一轮即生效。不涉及安全模型。

### 方案 B：飞书 slash 命令框架（P1，需先定 3 个设计点）

在 `feishu/mod.rs:665` 的 `on_message` 之前加一层命令分发：
`/mode <normal|accept_edits|yolo|propose>`、`/model`、`/status`、`/stop`、`/help`。

必须先决定：

| 设计点 | 建议 |
|---|---|
| **身份门禁** | 切 mode 是提权操作。`allow_users` 是 connector 级白名单不是管理员列表。需新增 `admin_users`（缺省继承 `allow_users` 为空），否则白名单内任何人都能切 `yolo` |
| **是否允许 `yolo`** | 飞书消息可能是转发的、被替发的。建议 connector 会话**最高只到 `accept_edits`**；`yolo` 需显式 `admin_users` + 二次确认（`/mode yolo --confirm`） |
| **作用域** | 默认当前 session；`/mode --all` 才批量该用户全部 connector 会话 |

安全不变量：Propose 审批缓存按 `(root_session, session_root, 精确 args)` 键控（`propose.rs:98-110`），
切 mode 不清缓存是安全的——缓存只放行已批准过的精确调用。

### 方案 C：`permission_mode` 配置热更新（P2）

`start_settings_watcher` 已监听 `settings.json`，connector 侧订阅变更后重建 context 即可。
低优先级，重连也能达到同样效果。

---

## 优先级与拆分

| 优先级 | 内容 | 改动范围 | 依赖 |
|---|---|---|---|
| **P0** | 问题 1：`resolve_ask` 从 args 填 `command`/`paths`，Propose `reason` 带参数摘要 | `run_loop.rs` `permission_bridge.rs` `propose.rs` + 测试 | 无 |
| **P1a** | 问题 3：Web 去掉 fallback 误路由 + 通知栏聚合；TUI 只弹当前 session | `usePermissionTrace.ts` `StatusBar.tsx` 新 `NeedsYouPanel` + `server_side.rs` | 无 |
| **P1b** | 问题 4 方案 A：Web 端 connector 会话 mode 切换 | `ModelModeChips.tsx` `openSession.ts` | 无 |
| **P1c** | 问题 4 方案 B：飞书 slash 命令 + `admin_users` 门禁 | `feishu/mod.rs` `services.rs` `connectors/mod.rs` | 需先定 3 个设计点 |
| **P2a** | 问题 2：参数级只读分类器 | `Tool` trait + `propose_gate` + shell 解析器 + 大量测试 | 单独 design doc |
| **P2b** | 问题 4 方案 C：配置热更新 | connector settings watcher | 低 |

P0 与 P1a/P1b 互不依赖，可并行。P1c 需要产品决策（`admin_users` 语义、是否禁 `yolo`）。
P2a 需要单独的设计文档，因为涉及解析器的安全边界。

## 非目标

- 修改 Propose 的安全模型（审批范围、缓存语义、`propose:` 规则不可持久化）
- 修改 `PermissionBridge` 超时
- 其他 IM 平台
- 跨主机 / 云中继
