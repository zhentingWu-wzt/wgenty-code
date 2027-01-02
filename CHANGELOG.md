# Changelog

All notable changes to Wgenty Code will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

### Added

- `feat(daemon): pluggable IM connector framework with Feishu long-connection connector`

  **IM connector（daemon）**：在 daemon 内交付可插拔的 IM connector 框架，首个平台为飞书
  （长连接，出站 WSS，无需入站端口），把聊天消息映射到 wgenty session，并让提问/审批以
  可点选卡片回到原渠道。

  - 框架：`ImConnector` trait + `ConnectorManager`（`DaemonState::new` 只构造不 spawn；
    `start_connectors` 在 `daemon::run` 与 `tui::spawn_embedded_daemon` 调用；
    `reconcile_connectors` 幂等热启停）；allowlist（`allow_users` 必填、空拒一切；群聊需
    `allow_chats` 命中或 `"*"`，DM 不查）、chat↔session 映射
    （`~/.wgenty-code/connectors/sessions.json`，0600，临时文件 + rename）、入站审计
    （`connectors/<platform>/inbox.jsonl`，0600，只存 `text_digest` 不存原文）。
  - 入站流水线：未 @ 的群消息与非文本消息审计后忽略；保留命令
    `/new /status /stop /needs /model /mode /help`；
    首次消息创建 session 并应用 `permission_mode`（默认 `propose`），后续复用；消息以
    `[asked by <name> via feishu]` + `<system-reminder>` 外部内容提示进入 session；预铸
    `run_id` 且先订阅再 `post_run(queue=true)`；run watcher 累计 `ContentDelta`，终态按
    4000 字符分块回传（代码块不切）。
  - 交互卡片：订阅 `trace_hub`，`QuestionPending`/`PermissionPending` 反查 channel 后发
    卡片（单选按钮 / 多选表单、审批 Approve/Deny），`*Resolved` 更新卡片；按钮回调校验
    operator 在 allowlist 后调用进程内 resolve（与 TUI/Web 同一路径、同 409 语义），并
    PATCH 卡片为 已回答/已批准/已拒绝/已处理/已过期；连接建立/重连时从 Needs you 收件箱
    补发 pending 卡片并按 `request_id` 去重。
  - 会话内斜杠命令：`/mode [mode] [--all] [--confirm]` 在聊天里查看/切换权限模式，由新增
    `integrations.connectors.feishu.admin_users` 门禁（默认空 = fail-closed，谁都不能切；
    在 `allow_users` 里不等于管理员）；支持 `normal|accept_edits|propose|yolo`，其中 `yolo`
    必须显式 `--confirm`；`--all` 只作用于该发送者在同一平台创建的会话（归属未知的旧映射
    保守跳过）；写入经 `set_session_mode_internal`，与 TUI/Web 切换权限模式同一路径。
    `/help` 列出全部保留命令（`/new /status /stop /needs /model /mode /help`），`/model`
    可查看/切换当前会话模型（会话级 override，不改全局）；`/status` 回复新增当前权限模式；
    `/mode` 查询回复标明当前模式来自会话级 override 还是跟随全局默认。
  - 飞书协议栈：手写 `pbbp2.Frame` protobuf 编解码（不引入 `prost`/`protoc`）、
    `POST /callback/ws/endpoint` 握手、Control ping/pong 心跳（读超时 `2*ping+5s`）、
    数据帧 ACK 回写（含 `biz_rt`）、`sum>1` 拼包、事件去重、1s→60s 指数退避重连；
    `bot/v3/info` 取 bot `open_id`（失败降级为有 mention 即算 @）。
  - 新增受保护 HTTP 端点：`GET /api/v1/connectors`、`GET/PUT
    /api/v1/connectors/:platform`（PUT 持久化到 settings.json + 更新 live handle +
    reconcile + 广播 `config_changed`）、`GET /api/v1/connectors/:platform/audit?limit=N`；
    新增 `wgenty-code connector status|enable|disable` CLI；Web 新增 Connectors 面板
    （顶栏入口 + `#/connectors` 深链 + 页码互斥）展示状态、enable 开关与最近 20 条审计；
    TUI/Web 的 session 来源识别 `origin = connector:<platform>` 显示 `Feishu · <chat>`。
  - feature `connector-feishu`（`dep:tokio-tungstenite`，启用 `rustls-tls-native-roots`），
    **在 `default` 内**，开启后 release 二进制约 +1.1MB（37.78MB → 38.92MB）；不需要时可用
    `--no-default-features --features "i18n daemon bundled-skills"` 排除（不含飞书平台，
    此时 `enable` 只 warn）。配置 `integrations.connectors.feishu` 全部 serde default
    （`enabled=false, app_id_ref, app_secret_ref, allow_users, allow_chats,
    admin_users: [], display_names, permission_mode: null, api_base: null`）。

- `feat(daemon): automation scheduler with cron, precheck, missed-run grace and run history`

  **自动化调度（daemon）**：在 daemon 内交付可持久化的 cron 自动化，按计划或手动触发
  一个 prompt 在目标工作区无人值守运行，并让 CLI、受保护的 HTTP API、Web 面板与 agent
  工具共享同一条管理、执行与历史路径。

  - 定义持久化在 `~/.wgenty-code/automations.json`（0600，临时文件 + rename 原子替换），
    运行历史 append-only 写入 `~/.wgenty-code/automations/runs.jsonl`（0600）；**新建默认
    `enabled=false`**、**默认权限 `propose`**、**默认新建 per-run 分支 worktree**
    （`automation/<automation_id>/<daemon_run_id>`），三者缺一不可。`yolo` 必须同请求
    带 `allow_yolo=true` 双字段确认，且 precheck 永远是 guardian/hook/sandbox 检查过的
    Normal 模式。
  - 单 tokio 调度器每分钟 tick，以 `(automation_id, due_at_utc)` 对持久化历史去重，
    **daemon 重启后不重复触发**；错过窗口内只补最近一个 due 并标记 `missed_catchup`，
    超出 grace 不补；`Now` 不被周期 tick 扫描。
  - precheck 经 daemon 自身 `ToolExecutor` 在目标目录执行，非零退出/超时/拒绝/hook 拦截
    一律记 `skipped_precheck`，**不创建 session、不发送 prompt**；`Run now` 与 `Rerun`
    绕过 precheck（分别加 `manual` / `rerun`）。`Rerun` 仅接受 `failed|cancelled`，保留
    原 `scheduled_for`，prompt 首行严格为 `本次为补跑，原计划时间为 <scheduled_for>`。
  - 终态由该 run 自己的 session 事件决定（`TurnDone` → `succeeded`、`TurnError` →
    `failed`、取消 → `cancelled`，24h 未终态 → `failed` + `note: "watch timeout"`）。
    `report_to` 可选 `needs_you`/`both`，只追加一条已完成的 `automation_result` 通知，
    绝不替代或伪造 session 历史与权限审批。
  - 新增 REST 端点：`GET/POST /api/v1/automations`、`GET/PATCH/DELETE /:id`、
    `POST /:id/run|pause|resume`、`GET /:id/runs?limit=`、
    `POST /api/v1/automations/runs/:run_id/rerun`（静态路径先于 `/:id` 注册），全部位于
    受保护路由（401 鉴权）；错误映射 400/404/409/500；变更发布全局事件
    `automation_changed` / `automation_run_changed`。
  - 新增 `automation_manage` agent 工具：`create` 强制 `enabled=false` 与
    `created_by="agent"`，并拒绝 `permission_mode=yolo`。
  - 新增 CLI：`wgenty-code automation list|show|create|edit|run|pause|resume|remove|runs`，
    `--every hourly|daily|weekdays` 是五字段 cron 的语法糖，`--tz` 必须为 IANA 名称；
    名称解析必须唯一，重名时明确报错并要求 id。
  - 新增 Web `#/automations` 全局页（列表、启用开关、创建/编辑、Run now、历史抽屉）与
    自动化 session 来源展示（`Automation: <name> · <triggered_at>`，未知 metadata 安全
    忽略）。
  - 非目标：事件/webhook 触发、跨主机、项目级定义文件、RRULE、Windows 进程树清理（已知
    限制，本次明确不做）。
  - 文档：`docs/AUTOMATIONS.md`（CLI 用法与安全默认）与 `docs/API.md` 的 Automations API
    章节。

- `feat(permissions)`: add `Propose` mode — read-only tools run directly, every
  non-read-only call waits for a human; approvals cover byte-identical retries
  within the daemon process and are never persisted as rules. Rollback note: a
  `permission-modes.json` containing `"propose"` is treated as corrupt by older
  binaries (all projects fall back to Normal).

- **feat(daemon): persistent Needs you inbox for questions and permission approvals**：
  `ask_user_question` 提问与子代理策略 `Ask` 审批现在写入持久化收件箱
  `~/.wgenty-code/needs-you.json`（0600，临时文件 + rename 原子写），daemon
  重启后仍可见、可补答。新增 `GET /api/v1/needs-you?status=pending|resolved|all&session_id=`
  与 `GET /api/v1/needs-you/count`；条目新增/解决/清理时全局事件流发布
  `needs_you_changed {id, kind, status, session_id, summary}`。回答复用既有 resolve
  端点：等待者已不在（重启后、或权限审批超时被 fail-closed 拒绝）但收件箱仍有
  `pending` 记录时返回 200 并记录 `resolution`——提问的补答**持久保存在收件箱**（不经
  session 内存消息队列，不受队列深度限制、重启不丢），该 session 下一次 turn 启动时
  作为用户输入注入（`[needs-you answer] …`，早于本轮新消息），注入持久化成功后标记
  `delivered_at`；不会尝试唤醒已不存在的旧 turn。权限补答仅作记录，不批准任何工具调用、
  不学习 session 规则。重复回答仍 409、未知 id 仍 404。权限条目的 `payload.command`
  截断为 200 字符；已解决条目在**投递后**保留 7 天由周期任务删除，`pending` 与未投递的
  已解决条目永不过期。TUI/Web 面板属于后续 change `needs-you-clients`。

- **feat(tui): default to server-side loop with client-side fallback**：TUI 现在默认使用
  server-side agent loop（daemon 拥有 turn 生命周期）。如需回退到旧的客户端 loop，
  可在 `settings.json` 中设置 `agent.client_side_loop: true`；`/server-side` 命令仍可
  按会话临时切换。

- **`!` bash 模式（daemon 化流式 shell）**：`! <command>` 现在在 daemon 侧执行（每条
  命令一个进程、输出实时流式显示、可随时中断、工作目录跨命令传递），TUI 与 Web 共享
  同一实现：`POST /api/v1/sessions/:id/shell` + `/shell/cancel` 端点与 `shell_output`
  会话事件流。命令不经过模型、不计入上下文与用量；旧的 120s 固定超时移除（流式 +
  可中断；长命令由用户中断或删除会话收尾）。工作目录规则对齐 Claude Code：成功且结束时仍在
  会话工作根内 → 下条命令从该目录开始；失败或被中断 → 目录不变；成功但越出工作根 →
  重置为工作根并提示 `Shell cwd was reset to …`。环境变量不跨命令保留（有意为之）。
  Windows 非目标：命令执行但始终从工作根开始。

- **子代理消息待投递队列（Web + TUI）**：发给运行中子代理的消息现在立即进入
  Composer（Web）/ focus view 队列行（TUI）上方的队列，显示排队数量与最旧一条
  文本；子代理在下一轮边界消费后队列项自动移出。队列项可删除（Web `✕` /
  TUI `d`，daemon 真正从 inbox 移除；已被读取时提示「无法撤回」）；Web 端编辑 =
  失焦后「删除 + 重发」。子代理结束时未送达的消息被清空并提示数量（Web
  子代理面板顶部的内联提示；TUI focus view 顶部 ≤5s 的 transient 行 + 状态栏
  提示）。TUI focus view 新增 `i` 输入模式（Enter 发送，Shift+Enter / Ctrl+J
  换行，Esc 退出输入且不关闭 focus view；终态节点 `i` 无效）。发送成功不再弹
  「消息已发送」提示（队列本身就是反馈），失败（含对终态子代理发送的 409）
  在 Composer 上方内联提示并保留草稿。
  - daemon：`POST /agents/children/:cap/message` 响应新增 `message_id`；新增
    `DELETE /api/v1/agents/children/:capability/message/:message_id`（204 移除 /
    404 已消费 / 409 终态）；`SubagentProgress`、`TraceEvent`、`SelfAgentResponse`、
    `DirectChildResponse`、`AgentDirectoryEntry` 新增 `consumed_message_ids`
    （本轮已消费的用户消息 id，非累计，空时不序列化）。
### Added (Routing)

- **Sub-agent tier routing prefers the session provider** (`feat(routing)`): when a
  tier is resolved for `task` (incl. the borderline classifier) and `delegate`
  (planner + sub-tasks), providers matching the current session provider
  (`models.active_model.provider`, or the session's `/model` override) are picked
  first. If that provider has no model for the tier, routing falls back to another
  provider's model and marks the route as **cross-provider**; if no provider has
  the tier, it falls back to the session model. A cross-provider sub-agent that
  fails with `ModelUnavailable` is re-dispatched once on the root session model
  (flagged **returned to session**) instead of walking `fallback_models`.
- **Routing visibility in sub-agent panels**: progress records now carry
  `model_routing` (provider / model / tier / route source / fallback reason /
  cross-provider / score / returned-to-session), exposed through the sub-agent
  tree directory, sub-agent detail responses and the trace event stream. The Web
  sub-agent tree shows a tier badge + model name per row (cross-provider tag when
  applicable); the Web detail header and the TUI focus view show provider/model,
  tier, route source and fallback reason. Restored (post-restart) sub-agents have
  no routing info, as before.

### Fixed

- **legacy `models.profiles` 同名多 tier 人格迁移失败导致启动报错**：旧配置里同一
  模型名声明多个 profile（不同 `tier`，如 scout=light / horizon=heavy /
  vanguard=heavy）时，`migrate_providers` 把 `tier` / `profile_key` 差异当作
  同名冲突直接 `bail!`，连 `--version` 都无法启动。现在迁移按 persona
  （模型名 + 原 profile key）建条目：同名不同 persona 各留一条（tier 路由
  `endpoint_for_tier` 与 legacy key 切换 `find_provider_model_by_key` 均保持
  可用），端点字段（api_key/base_url/protocol/context_window/temperature）
  冲突仍拒绝且不改写文件；未被认领的同名条目（profile_key 为空，如目录物化
  产物）改为收养而非追加。新增 2 个迁移测试。附带：新增
  `Settings::load_read_only()`（迁移仅在内存完成，不建备份、不写回、不创建
  默认文件），API 并发上限与 sandbox 策解析这两处逐请求读取改为只读加载，
  避免首个请求就把真机 settings.json 迁移改写；顺带以 `WGENTY_HOME`
  临时目录隔离 `subagent_loop` 中一个非封闭测试。
- **TUI `/model` / `/undo` 弹窗取消后状态栏卡 "Thinking…"**：`AppEvent::Submit`
  在 slash 命令被识别前统一把 phase 置为 `Thinking`，而弹窗命令不产生任何
  turn，取消后没有事件能翻回 `Idle`。现在 `open_model_picker` /
  `open_undo_picker` 打开弹窗时带 `has_running_turn` 守卫重置回 `Idle`
  （运行中的 turn 不受影响），同步覆盖 `ModelsReady` 空列表路径；新增
  3 个回归测试。
- **clippy（lib）**：`McpServerStatus` 手动 `Default` impl 改为
  `#[derive(Default)]`；移除 `subagent_focus_view` 测试中的多余借用。
- **integration 编译错误**：`daemon_ws_push.rs` 两处 fixture 补上
  `llm_phase: None`（`TraceEvent` / `SubagentProgress` 结构新增字段后未同步）。

### Added (Test isolation)

- **hermetic-test-isolation**：测试与开发者真实 `~/.wgenty-code/` 完全隔离。
  - **路径注入（第一道防线）**：`AppPaths { config_dir }` 注入 `AppState`
    （新增 `with_paths` 构造器），daemon 构造链的 projects.json /
    permission-modes.json / global memory 全部派生自注入值；56 个测试
    调用点迁移完成，`global_event_test_state` 的构造后 ProjectRegistry
    替换补丁删除。
  - **D0 兜底（机制性防线）**：`#[cfg(test)]` 下 `Settings::save` 在
    `create_dir_all` 之前校验——目标 == 绕过 `WGENTY_HOME` 的默认解析
    路径且该文件存在（即开发者真实配置）→ panic 并携带路径。独立于
    注入纪律生效，漏网调用点当场失败；生产构建零检查、零开销。
  - **config 测试加固**：`WgentyHomeGuard` RAII（Drop 恢复、panic-safe）
    替代手工 set/remove；全部 WGENTY_HOME 触碰测试 serial 化。
  - **验收**：全量 `cargo test` 前后真实 settings.json / projects.json /
    permission-modes.json byte 级不变（sha256 三连 OK）；连续 3 次全量
    2333 passed 稳定；`wgenty-code config set` 生产写入回归通过。

### Added (Subagent failure recovery)

- **失败诊断随 `<child-results>` 交付**：失败子代理的结果新增
  `failure: {category, reason, suggestion}`（serde 向后兼容），类别由
  机器错误码优先、失败消息兜底分类，与健康面板共用同一文案源；覆盖
  轮次上限 / 超时 / token 预算 / stuck / model unavailable / tool error /
  parse error / cancelled / unknown 等全部类别。
- **进度与产物清单**：失败时从 observer action log 提取
  `failure.progress: {completed_steps, artifacts}` —— 已成功完成的工具
  调用序列与写/改过的文件路径（`file_write`/`file_edit`/`apply_patch`），
  步数 / 项数 / 单条长度均有上限，参数沿用既有脱敏链路。
- **`task` 重试覆盖参数**：新增仅本次生效的 `max_rounds_override` /
  `timeout_secs_override`（正整数才生效），覆盖本次 spawn 的轮次上限与
  超时并透传 transcript / `SubagentProgress`，**不写 `settings.json`**；
  acknowledgement 的 metadata 回显覆盖值。
- **主 agent 失败恢复协议（base.md）**：收到 `status=Failed` 必须先解释
  原因再以 `ask_user_question` 征询（按类别生成选项：轮次上限→
  300/500/1000 重试、超时/预算→提高后重试、stuck/parse/unknown→接管或
  拆分、model unavailable→换模型或稍后重试），不得自行宣告失败；多失败
  合并为一次询问；重试携带进度清单与覆盖参数，接管/放弃带 partial work
  继续。
- **headless 自动接管**：无 `InteractionPort` 时 `ask_user_question` 的
  降级应答附带领自主接管的 guidance（不阻塞、不重试提问、以进度快照为
  起点继续），TUI / daemon 交互路径路由不变。

### Fixed (Tool-call monitoring & reliability)

- **subagent 工具调用缺少 project_path**：`task` 主路径在未启用 worktree
  隔离时把 `None` 传给 subagent loop，导致所有 subagent 调用的
  `project_path` 写为 NULL（占账本 45.5%）。现在回退到父调用的 workdir；
  `run_script` 的两个 subagent 调用同样补齐 workdir。
- **幽灵工具名与旧名**：`tool_not_found` 错误附带最相近的 3 个已注册工具
  建议（token 子序列匹配，`read` → `file_read`、`run_command` →
  `run_shell_command`），无相近项时列出全部可用工具；清理
  `.wgenty-code/skills/comet/workflow.yaml` 与 sdd 记录里残留的旧名。
- **missing_parameter 统一校验**：`validate_tool_call_shared` 在任何
  policy 分支前按 `input_schema()` 校验 required 参数（缺失 / null /
  类型不匹配），消息携带参数名、schema 类型与描述，覆盖工具体内的裸报错。
- **run_shell_command 超时契约**：工具内 `tokio::timeout` 与 agent loop
  外层超时共享同一公式（默认 120s，传参 `timeout+30s` 且下限 120s）；
  修复内层 60s 提前截断；超时错误写明已耗时、上限与重试/background 建议。
- **统计口径拆分与分类映射**：新增 `command_failures`（`non_zero_exit`，
  命令退出码非 0 属于命令结果而非工具故障），`success_rate` 分母剔除该
  类；CLI 与 Web 视图单列展示。补齐 `context_not_found` /
  `tool_not_allowed` / `mcp_tool_error` / `session_not_found` /
  `git_command_failed` / `execution_error` 等错误码的真实分类映射。
- **失败重试指引与错误消息**：`base.md` 新增 Tool failure handling
  段落（失败先修原因、MCP 连续两次失败停止并上报、`non_zero_exit` 是
  命令结果）；`write_stdin` 的 `session_not_found` 与 `apply_patch` 的
  `read_error` 消息补充可操作的排查提示。

### Added (Tools / Observability)

- **工具调用监控（tool-call metrics）**：新增本地 SQLite 账本
  `~/.wgenty-code/tool_metrics.db`，对每次工具调用记录成败、失败原因分类、
  延迟（P50/P95/Max）、输出字节数与命令退出码，仅元数据不落 args/output。
  埋桩位于 `ToolRegistry::execute_with_context`（覆盖全部 4 个 ToolPort、
  daemon REST 与 MCP proxy）；权限策略 / guardian / PreToolUse hook 的拦截
  单独记为 `denied`。`ToolError` 新增 `exit_code` 字段，`execute_command`
  成功/失败路径均回传真实退出码。
  - 失败分类：封闭 `FailureCategory` 枚举（invalid_input / not_found /
    content_mismatch / permission_denied / sandbox / non_zero_exit / timeout /
    io_error / external_error / tool_unavailable / internal），由 raw
    `ToolError.code` 映射；存量高频工具（file_edit、execute_command、grep、
    glob）的错误码全部补齐并归类。
  - CLI：`wgenty-code tool-metrics` 支持 `--tool/--source/--session/--since/
    --until/--failures-only/--top/--json`，渲染每工具成功率与延迟表 +
    失败原因 Top-N。
  - daemon API：`GET /api/v1/tool-metrics/summary`。
  - Web UI：顶栏新增监控入口（Activity 图标），`#/tool-metrics` 深链，
    展示概览指标卡、每工具成功率/延迟表与失败原因 Top-N，支持时间范围与
    failures-only 过滤。

### Fixed (Context compaction)

- **Web `/compact` 不再清空会话历史，并即时刷新状态栏占用**：此前手动
  compact 用摘要替换 `session.messages` 时，把摘要作为 `system` 消息一并
  过滤掉，只剩一句合成桥接提示，导致整个对话历史从 Web 界面消失；且响应
  不含上下文占用，状态栏百分比停在压缩前的数值。现在 `/compact` 与自动
  压缩采用同一契约：完整原始 history 原样保留，摘要、边界与微压缩前沿写入
  会话 `metadata` 的 `auto_compaction` 视图状态；响应返回压缩后请求视图的
  `context_tokens` 估算（并推送 `usage_update`），Web 收到后立即刷新状态栏
  上下文占用。后续 run 直接沿用已压缩视图。

- **手动 compact 有界且可取消，卡住的摘要不再锁死会话**：此前
  `POST /sessions/:id/compact` 的 run claim 只在摘要 future 返回后释放，daemon
  侧没有上限；provider 慢或重试链叠加时摘要可达分钟级，Web watchdog 超时只
  断开浏览器连接、daemon 继续跑，会话随后对所有 `POST /run` / `POST /compact`
  持续返回 409 `already has an active run`，只能重启 daemon 解锁。现在摘要
  阶段与取消令牌及 240s daemon 上限竞速（低于 Web 300s watchdog，让结构化结果
  先到达）：超时或 Stop 都发布 `phase_changed(thinking)` + 带 `reason` 的
  `turn_error`，返回 `compacted: false` 与 `reason: "timeout" | "cancelled"`，
  history 保持不变，claim 必定释放。Web 端把 watchdog 的 `TimeoutError` 识别为
  "daemon 可能仍在压缩，可等待重试或按 Stop 释放"，不再显示为传输错误
  `signal timed out`；daemon 的 `cancelled` / `timeout` 原因也不再误落入"无需
  压缩"提示。

### Fixed (MCP)

- **`GET /api/v1/mcp/servers` 改读热更新 settings**：此前列表 handler 读取
  daemon 启动时冻结的 `app_state.settings` 快照，settings.json 新增/移除
  MCP server 后列表不刷新，只能重启 daemon 才能看到；现改为从 watcher 维护
  的 `settings_handle` 取实时配置（与 `get_config` 的 handle-first 模式一致），
  新会话据此装配的 MCP 工具也随之即时生效。

### Added (Permissions)

- **权限模式跨 daemon 重启持久化**：`POST /permission-mode` 切换的模式现落盘至
  `~/.wgenty-code/permission-modes.json`（按 canonical 项目路径为 key，原子写），
  daemon 启动时回填 `PermissionModeStore`。此前 store 为纯内存，daemon 重启
  （idle 自动退出、client-bound 跟随退出、手动 stop、崩溃）后静默回落 Normal，
  web/TUI 表现为"切换后重启就丢"。Plan 为一次性工作流状态不持久化——落盘与
  加载均归一化为 root_mode 派生值。文件位于用户配置目录而非项目内：仓库内
  预置 `yolo` 的文件不得在克隆后自动武装全自动审批（信任边界=用户 home）。

### Changed (Prompts)

- **跨会话记忆召回移至 user 消息尾部 `<system-reminder>`**：此前
  `assemble_instructions` 把逐轮变化的记忆召回写成 system 级 Layer 5b
  `<relevant_memories>`，位于请求最前缀，导致 GLM/z.ai 等 OpenAI 兼容端点
  的隐式前缀缓存逐轮失效。现在召回结果经 `build_user_turn_reminder` 挂在
  user 消息尾部（hooks 之后、仅模型可见，Inspector 仍走 recalled_memories
  展示），system 级联跨 turn 逐字节稳定；Layer 5c 全局记忆保留不动。

### Added (API)

- **Prompt 缓存命中可观测**：解析 OpenAI 兼容响应的
  `usage.prompt_tokens_details.cached_tokens` 与 Anthropic
  `cache_read_input_tokens`，贯通 TokenCounter → daemon turn_context →
  web StatusBar `cache NN%` 徽标与 Inspector TokensTab。
- **OpenAI 兼容请求默认剥离历史 `reasoning_content`**：GLM/OpenAI/自建
  网关无需 echo-back，避免逐轮重复计费；DeepSeek 保留（官方要求 echo-back）。
  新增 `models.transport.strip_reasoning_content`（`Option<bool>`）覆盖开关，
  缺省按 provider 规则，`false` 强制保留、`true` 强制剥离。仅请求边界生效，
  磁盘会话与回放不受影响。

### Added (Web / Daemon)

- **Work-Graph 面板双态**：右栏改为精简监控态（竖向 compact DAG + stage
  行 + 相位 chips），点击 Expand 在主区域打开 `workgraph:<sessionId>`
  大图 tab（横向全尺寸 DAG + 节点链 + 分解单元 + 审计流），复用现有
  tab 系统；tab 打开时锁定 session，切换会话不跟随。
- **Web 端 Work-Graph 可视化面板**：右栏新增 Work Graph 入口，2s 轮询
  daemon 快照端点 `GET /api/v1/workgraph`（枚举所有受信会话的运行时，
  不接受客户端传入 session id），渲染任务图全貌与演进过程——SVG 分层
  DAG 展示选中 plan 的节点/边（按角色着色，当前 route stage 高亮脉冲，
  compile/test/verify 锚点相位勾选）、节点链状态时间线（running/verifying/
  verified/failed + 重试计数）、分解子单元终态、以及审计尾部事件流
  （锚点成败、路由选择、plan 适配 rev 迁移、分解）。后端新增
  `org_graph::snapshot` 纯函数快照投影与
  `ExecutionSessionRuntimeStore::snapshots()` 聚合，含单元测试。

### Fixed (Config)

- **`models.profiles` 含 null 条目不再阻断启动**：profiles 改为唯一数据
  源的过渡期构建曾把角色绑定写成 null profile 条目（如 `"planner": null`），
  当前 schema（`HashMap<String, ModelEndpoint>`）解析即报
  `invalid type: null, expected struct ModelEndpoint` 并退出。现在反序列化
  跳过 null 条目并记 warn；指向被丢弃条目的 `active_profile` 由
  `migrate_legacy` 恢复为真实 profile，角色绑定在解析处回退 main。

### Added (Config)

- **新增 `agent.stream_idle_timeout_secs` 配置**（默认 60）：SSE 流空闲
  （无任何字节到达）多久判定为 stall。此前硬编码 60s，推理模型在屏幕无
  输出的静默阶段（隐藏 reasoning、工具参数生成）若遇上游/中转缓冲超过
  60s 会被误杀并触发 "Stream stalled" 重试。现在可在 settings.json 中
  调大（如 180）；`0` 视为默认值。

### Fixed (Agent)

- **流中断错误只显示外层 kind、无法定位根因**：reqwest 错误的 `Display`
  只打印 "error decoding response body" 一类的外壳，真正原因（连接重置 /
  提前 EOF / HTTP/2 RST_STREAM / 超时）藏在 `Error::source()` 里被丢弃，
  于是 "Stream error, retrying... (error decoding response body)" 无法
  区分网络抖动与网关断流。`format_error_chain`（新增 anyhow 变体）从
  daemon handlers 提升为共享工具（`utils::http`），`ApiLlmPort` /
  `DaemonLlmPort` 的流打开与 chunk 错误映射、daemon `/chat/stream` 的
  发送阶段错误现在全部输出完整原因链；链中出现 timed out 时也会被
  `from_stream_failure` 正确归类为超时类。

### Fixed (Tools)

- **`web_search` 全 provider 可用**：`ToolRegistry::with_settings` 此前对
  Anthropic 等"自带搜索"的 provider 直接移除本地 `web_search` 工具，但
  Anthropic 服务端 `web_search_20250305` 只有在工具列表存在 `web_search`
  条目时才会由 `convert_tools_to_anthropic` 注入——移除导致该路径下搜索
  能力完全消失。现在本地工具对所有 provider 保持注册（Anthropic 路径由
  请求层自动转换为服务端工具）。
- **国内网络搜索不可用**：新增免 key 的 Bing RSS 兜底后端
  （`www.bing.com/search?q=...&format=rss`），搜索链路变为
  DuckDuckGo → Bing → Tavily；DuckDuckGo/Bing 单请求超时收紧为 10s，
  避免被墙网络下每次搜索空等满 30s 才走兜底。
- **rustls 指纹被限流时的搜索兜底**：国内网络对 reqwest(rustls) 的
  TLS 指纹做了限流，Bing/Brave/Ecosia 直接超时（同一网络 curl 可通）。
  新增第三级免 key 后端 Baidu HTML（唯一稳定可达的引擎），自然结果的
  `baidu.com/link?url=…` 跳转包装经 `Location` 头并行解析为真实 URL。
  最终链路：DuckDuckGo → Bing → Baidu → Tavily。
- **搜索响应解码失败**：`web_search_client` 此前手动发送
  `Accept-Encoding: gzip, deflate, br`，但 reqwest 构建未启用压缩 feature、
  无法解压，导致遵守该头的后端（如 Bing）返回压缩体后 `.text()` 解码失败
  （"error decoding response body"）。现移除该头，请求以明文拉取。
  另：`cn.bing.com`（国内地理重定向目标）经 HTTP/2 常在发完完整 body 后
  不干净地重置流，reqwest 同样报解码错误——Bing 后端现改为手工累积分块
  并容忍尾部断流（收满 `Content-Length` 即视为完整）。

### Fixed (Security)

- **`integrations.guardian` 配置生效**：daemon 的 `ToolExecutor` 与子代理
  `SubagentPermissionContext` 此前用 `Guardian::default()`，使
  `enabled` / `auto_deny_critical` 开关形同虚设。现在两处均从用户设置构造
  `Guardian`。
- **命令审查工具覆盖缺口**：`background`（后台执行任意 shell）、`write_stdin`
  （向运行中会话注入命令）此前完全绕过 guardian 的 Critical 自动拒绝与
  policy 的命令风险分类。新增共享的 `shell_text_for_tool()`，四个生效点
  （daemon run loop、headless RegistryToolPort、TUI DaemonToolPort、子代理
  GuardingToolPort）统一审查 `execute_command`/`exec_command`/`background`/
  `write_stdin`。
- **换行走私**：`split_shell_commands` 现按引号外的换行符切分子命令，
  `echo hi\nchmod 777 /` 不再只按首个 `echo` 分类。
- **命令替换内容纳入审查**：`$(...)` 与反引号包裹的命令体（嵌套上限 3 层）
  同样按 base-name 风险分类，`echo $(chmod 777 /)` 现在会请求审批。
- **guardian Critical 变体**：新增 token 级检测，`rm -r -f /`、`rm --recursive
  -f /*`、`/usr/bin/rm -fr /` 等参数顺序/路径变体与无空格 fork 炸弹
  （`:(){:|:&};:`）现在判为 Critical。
- **未知写工具 fail-closed**：policy 中 `_ => Allow` 兜底改为每会话一次 Ask
  （`tool:<name>` 规则）；`git_operations` 只读操作（status/log/diff/branch/
  worktree_list）放行，其余操作需 `git:<op>` 审批并在 reason 中标注
  `--force` 类旗标。

### Changed

- **identity 词汇表下沉到 `tools::context`**：`SessionId`/`AgentId`/
  `ToolInvocationId`/`AgentExecutionContext`/`ToolContext`/`CheckpointCapture`
  从 `agent::identity` 迁至 `tools::context`（`agent` 保留 re-export），
  兑现 AGENTS.md「tools 不依赖 agent」的约定（子代理机制的深层耦合除外）。
- **`thiserror` 统一为 2.x**（此前依赖树 1.x/2.x 共存）；
  `TranscriptError` 改用 derive 实现。
- **`tasks/management.rs` 移除生产路径调试代码**：不再向
  `/tmp/wgenty-code-debug.log` 追加写入（每次任务读写都会触发），改走
  `tracing::debug`。
- **文档与实现对齐**：README/README.zh/WGENTY.md 的「两级（规则+LLM）
  Guardian」「25 个工具」「8 层 prompt」「Linux seccomp-bpf」表述改为实际
  实现（规则式 Guardian、29 个工具、10+ 层、bubblewrap/unshare）。

### Refactor

- **`agent::progress` 下沉为顶层 `progress` 模块**：子代理进度词汇表
  （`SubagentProgress`/`ProgressCallback`/`SubagentStatus` 等，675 行）被
  agent/teams/tools/transcript/daemon/TUI 十个模块共用，现迁至
  `src/progress.rs`（`agent` 保留 re-export），tools 层不再经由 `agent`
  引用这些类型。
- **TUI `EventHandler` trait 首次投入使用**：`MemoryState`/`SessionState`/
  `PlanPanelState` 各自实现 `tui::traits::EventHandler`，接管
  `MemoryListLoaded`/`SessionListLoaded`/`TodosSnapshot` 三个事件；
  `App::handle_event` 在主 match 前增加面板分发链，后续面板可按同一
  模式迁移，逐步分解巨型 match（`Component` trait 此前已有
  question/inspector/permission 三处实现并接线）。

### Fixed (Work-Graph)

- **verify 前的 decomposition 不再被 "budget must be initialized" 拒绝**：`begin_node`
  从不初始化 work-graph budget（只有第一次 verify pass 会），因此首个
  `decompose_node` 必然失败。现在 decompose 在 budget 未初始化时按
  `auto_retry_max` 种子化（与 `prepare_work_graph_pass` 一致），且每 unit 分配额
  封顶为 `remaining - 1`，保证父节点始终保留恰好一次迭代（原
  `max(2, remaining/units)` 公式在单 unit 场景会吃光全部预算导致永久拒绝）。
- **daemon 的 work-graph `auto_retry_max` 从配置读取**（`agent.exec_session.auto_retry_max`），
  不再写死 2——原硬编码使任何 decomposition 都负担不起（N 个 unit 需
  `2N + 1` 次迭代预算）。恢复当日被误丢弃的两个修复提交（86a4736c / bd3b8178）。

### Changed (Runtime limits)

- **`max_rounds` 默认值收敛为单一来源**：新增 `config::DEFAULT_MAX_ROUNDS`（100）与
  `resolve_max_rounds()`，替换 7 处散落的 `unwrap_or(100)` 硬编码（daemon run loop、
  TUI turn、headless CLI、task/run_script 子代理路径、`RuntimeConfig::default`）。
- **`0 = unlimited` 生效**：`agent.max_rounds` / `agent.subagent.max_rounds` 设为 `0`
  表示不限轮次（此前 `Some(0)` 会在第一轮立即触发 `MaxRoundsExceeded`）。子代理
  未设置时继承 `agent.max_rounds`（此前固定回落 100，无视 agent 配置）。
- **新增 `agent.stream_max_retries` 配置**（默认 2）：mid-stream 重试预算不再在
  daemon/TUI/headless 各自写死。
- **删除死代码 `Settings::resolve_subagent_config`**：无任何生产调用方，且其
  `Some(0) → None` 映射与消费端 `unwrap_or(100)` 语义矛盾。
- **硬编码收敛**：daemon 默认端口 8371 → `daemon::DEFAULT_PORT`（tui/cli 复用）；
  hook fan-out 超时 10s → `hooks::FIRE_TIMEOUT_SECS`（daemon/TUI 复用）；
  `exec_command`/`write_stdin` 的 yield 窗口与输出上限、`exec_background` 默认超时
  提为 `tools::execution` 模块级常量；`RuntimeConfig::default` 全部改用 config 层常量。

### Added (Daemon run queue)

- **session run 槽位忙时消息自动排队**：`POST /api/v1/sessions/:id/run` 遇到活跃
  run 不再直接 409，默认将消息存入 per-session FIFO（上限 8 条，超限 429），
  响应 `202 {queued: true, queue_position: N}`（`run_id` 为空，客户端从该 turn
  首个 SSE 事件认领）。run 结束后由 daemon scheduler 按 background results →
  ready task groups → 排队消息的优先级自动启动下一轮；`"queue": false` 保留旧的
  立即 409 契约。修复多客户端同 session、turn_done 与 final save 竞态窗口、
  observer/重连状态失真等客户端本地队列覆盖不到的场景。
- 新增队列管理端点：`GET /sessions/:id/queue`（查看）、
  `DELETE /sessions/:id/queue`（清空）、`DELETE /sessions/:id/queue/:message_id`
  （撤回单条）。队列为纯内存结构，daemon 重启后 pending 消息不保留。

### Fixed (Daemon lifecycle)

- 双实例竞态：旧 daemon 退出时无条件删除 `daemon.token` / `daemon.json`，会把仍在
  运行的新实例的鉴权文件删掉（token 只在启动时写一次，不会重写）——web/TUI 全部
  401 表现为"无法连接 daemon"，且因无 client 连接触发空闲关闭把新实例也杀掉。
  三处清理点（daemon 退出、TUI 内嵌 daemon 退出、`kill_predecessor` 强杀后）均改为
  所有权检查：仅当文件内容仍属于本实例（token 匹配 / pid 匹配）才删除。
- vite dev proxy 读取 token 增加兜底：`daemon.token` 缺失时回退读 `daemon.json`
  里的 token（discovery 文件由存活 daemon 的心跳每 30s 重写，更可靠）。
- 优雅关闭永久悬挂：hyper 的 graceful shutdown 会等在途连接结束，而 SSE 长连接
  （session events、trace 流、client 心跳）按设计永不主动结束——收到关闭请求后
  进程变成僵尸（日志有 "initiating graceful shutdown" 但进程不退，旧实例堆积）。
  现对排空阶段加 5s 兜底，超时强制退出。
- `kill_predecessor` 误判旧实例已停止：此前以"健康探测失败"判定 down，但优雅关闭
  中的 daemon 会立即停止 accept（探测失败）而进程仍在排空——于是提前宣告成功，
  从不走到 SIGTERM/SIGKILL 升级，僵尸得以堆积。现改为同时确认 PID 已退出
  （`kill -0` / `tasklist`），否则照常升级强杀。

### Fixed (Subagent 结果回传)
- **subagent 的后台命令结果泄漏到主 agent**：`background` 工具在 subagent
  上下文里只带父 session、不带发起者身份，结果被注入父 session 的主 loop，
  subagent 自己永远看不到，且 subagent 结束后其后台任务仍在跑。现 `BackgroundResult`
  增加可选 `agent_id`（root 为 `None`，旧记录向后兼容），daemon 按
  `(session_id, agent_id)` 分区并只对 root 结果触发 continuation；subagent 在
  每轮顶部的组合 inbox 中认领自己的结果（`format_notification` 格式化注入），
  退出时 `cancel_agent_tasks` 终止其运行中任务（Unix 上按进程组 SIGKILL 整棵树）
  并丢弃未消费结果。

- **subagent 结果不实时通知主 agent（web 场景）**：`task` 工具是异步派发，
  子代理终态结果汇入 coordinator 的 task-group 后，此前只有 TUI 客户端
  轮询 `POST /agents/task-groups/claim` 来领取并发起综合轮；web 没有任何
  claim 调用，daemon 自身的 run loop 也不感知 task-group——结果永远滞留，
  主 agent 直到用户再发消息也拿不到。现改为 daemon 侧闭环：
  - coordinator 在 group 就绪（全部直接子代理结果齐）时通过 broadcast
    发出就绪 ping；
  - daemon 的 continuation 调度器收到 ping 后自行 claim 就绪组并发起
    synthesis 轮（`<child-results>` 消息格式与 TUI 一致）；会话正忙时跳过，
    由 RunFinished 事件兜底重查；尊重 failed-save 屏障；
  - claim 后照常广播 `task_group_result` 全局事件；
  - web 新增 `useContinuationObserver`：订阅全局事件流
    `GET /api/v1/events`，收到 `task_group_result` 后通过
    `observeDaemonRun` 实时附着该会话的事件流渲染综合轮（此前 web 只渲染
    自己发起的 run，daemon 发起的轮次刷新前不可见）。
  TUI 的轮询路径保留，与 daemon claim 之间由 exactly-once 语义保证不重复。

### Fixed (Web 通讯韧性)

- **页面彻底卡死的传输层根因**：旧代码每轮 turn 泄漏一条 SSE 长连接（reader 从不
  cancel），加上 HMR websocket、心跳、两条 trace 流，常驻连接累积到 Chrome 单域名
  6 条 HTTP/1.1 上限后，所有新请求（发送、停止、健康检查）被浏览器永久排队——
  表现为"发消息没响应、点停止也没反应"。修复组合：
  - 长连接 SSE（session events、trace 流）改为**直连 daemon origin**
    （`127.0.0.1:8371`，经 vite 新中间件 `/__daemon-info` 下发端口和 token），
    与页面 origin 的连接配额分离；短请求仍走 vite 代理；
  - 取消 session-scoped trace 流，冷启动恢复改用一次性 REST
    `GET /subagents/trace/replay`（daemon 新增端点），常驻流每页再减一条；
  - turn 的 reader 在结束时正确 cancel，不再泄漏连接；
  - `runSession` / 订阅 fetch 增加 15s 超时兜底，被饿死的请求报可感知错误而非永久悬挂。
  - 直连 daemon 被浏览器拦截（CORS / Private Network Access）时回退同源 vite 代理，
    仅网络层 TypeError 触发回退，用户停止与看门狗 abort 仍照常生效。
  - **`usePermissionTrace` 的 trace 流在每次会话切换时泄漏一条连接**（effect 依赖
    `activeId`，cleanup 只翻转标记位，而 keepalive-only 流的 `reader.read()` 永不
    返回，旧连接永久存活）——切换 4-5 次会话后直连 origin 的 6 连接预算被泄漏流
    占满，发消息时 `sessionEvents` 连接被浏览器排队，15s 看门狗报
    "stream connect timed out"。修复：流 effect 只依赖 `client`，cleanup 用
    AbortController 真正中止在途 fetch（`traceStream` 新增 signal 参数）；会话切换
    的一次性 replay 拆成独立 effect，不再重启流。
- **"Failed to fetch" 的 daemon 侧根因**：CORS origin 白名单只写了
  localhost/127.0.0.1:3000/5173，而 vite 常以 `--host` 运行——端口被占时用 5174、
  或经局域网 IP / 主机名访问时，浏览器直接拦死跨域请求（网络层 TypeError，
  daemon 日志里看不到任何请求）。daemon 仅监听回环且所有接口都要 bearer token，
  origin 白名单无安全收益，已改为允许任意 origin 并应答
  `Access-Control-Allow-Private-Network: true`（Chrome PNA 预检要求）。
- 停止按钮失效：`stopRunning` 此前只 abort 一个未接入任何 fetch 的控制器且不清
  `isRunning`；现在 abort 信号接入 subscribe/run 请求，且立即停止运行状态。
- 每个 turn 结束后 UI 永远卡在 running：重读循环改为内层 `for(;;)` 后漏了在
  `turn_done`/`turn_error` 时跳出——测试假流会关闭所以单测全过，但真实 daemon 的
  SSE 在 turn 结束后保持打开（15s keepalive），读循环永远阻塞在下一次 `read()`。
  现已在收到终态事件处理完缓冲后立即跳出，并新增"流不关闭也能完成 turn"的回归测试。

- 发消息偶发"没有响应"：`runSessionTurn` 改为**先订阅事件流再 POST /run**（此前顺序
  相反，快速 turn 会在订阅前的间隙内完成，live-only 流漏掉 `turn_done`，UI 永远卡在
  running）；事件流中途断开后按 `after=<lastSeq>` 重连续传（daemon 重放缺失事件），
  连续空断连退避后抛出可感知的 transport 错误；按 `run_id` 过滤旧 run 的残留事件、
  按 `seq` 去除重放接缝重复；`sync_lost` 控制帧对齐游标。
- 审批弹窗刷新/重连后消失、daemon 无限期等待：trace 流每次（重）连成功后拉取一次
  `GET /tools/pending-permissions` 重新填充弹窗（`usePermissionTrace`）。
- "Always allow" 点了仍反复弹：web 此前不传 `session_rule`，daemon 无法持久化规则；
  `resolveSubagentPermission` 现在携带 `session_rule`。

### Changed (Daemon lifecycle)

- daemon 空闲自动关闭改为活动时间驱动：无 thin client 心跳连接**且** 300s 内无任何
  已认证 API 请求时优雅退出（此前为最后客户端断开后 10s，且从未有客户端连过的
  daemon 永不退出）。活动时间窗口从 daemon 启动起算，孤儿 daemon 也会自动回收；
  公共 `/health` 探测不计为活动。
- `wgenty-code daemon` 启动时若发现仍在运行的旧 daemon（discovery 文件 + 健康探测
  确认），先经 `POST /api/v1/shutdown` 优雅停止，无响应则按 PID 升级 SIGTERM →
  SIGKILL，保证每次启动都运行当前二进制，不再复用陈旧的常驻进程。
- TUI 现在也算 thin client：启动后经 `DaemonClient::spawn_heartbeat_keeper` 持有
  `/api/v1/client/heartbeat` 连接（断线指数退避重连），挂着的 TUI 即使不发请求
  也会阻止 daemon 空闲关闭；TUI 退出后连接断开，空闲计时才开始。

### Fixed (Subagent trace)

- `task` 工具保存 transcript 时持久化终态 `summary`（此前硬编码 `None`），冷启动
  trace 回放（`trace_event_from_header`）现在能把子代理结果文本送达重连/刷新后的
  SSE 客户端；端到端验证：live 终态事件与 session-scoped 回放均携带 `result`。

### Added (Daemon lifecycle)

- CLI 新增 `wgenty-code daemon status` / `wgenty-code daemon stop`：status 输出
  discovery 文件状态（端口/PID/心跳/token 一致性）并探测健康端点；stop 通过新的
  鉴权端点 `POST /api/v1/shutdown` 触发优雅退出（与 SIGINT 同路径，清理 token 与
  discovery 文件），并等待 daemon 停止应答。内嵌 daemon（TUI fallback）同样响应该端点。
- TUI 的 `DaemonClient` 在请求收到 401 时自动重读 `~/.wgenty-code/daemon.token` 并重试
  一次：daemon 重启后旧 TUI 不再因启动时缓存的 token 失效而全部 401（覆盖发消息、
  SSE 事件流、chat、viewer 创建、session 保存等路径）。
- TUI spawn 外部 daemon 后的健康探测从裸 TCP connect 升级为校验
  `GET /api/v1/health` 返回合法的 wgenty health body，避免误连占用 8371 端口的
  无关进程。

### Added (Desktop packaging)

- Desktop 打包链路打通：`tauri.conf.json` 的 `bundle.externalBin` 配置
  `binaries/wgenty-code`，daemon 以 target-triple 命名（`wgenty-code-<triple>[.exe]`）
  随安装包分发；本地一键打包脚本 `desktop/scripts/bundle.sh`（构建 daemon →
  复制为 externalBin 约定命名 → `web` 前端构建 → `cargo tauri build`）。
- 修复打包 app 内 daemon 查找：externalBin 二进制实际落在**主可执行文件同目录**
  （macOS `Contents/MacOS/`），此前 `locate_daemon_binary` 只查 resource dir
  （`Contents/Resources/`，仅有图标），打包后找不到 daemon 会回退 dev 路径而失败。
  现在按「exe 同目录 → resource dir → dev target/」顺序查找，并用精确命名约定
  （含 target-triple 连字符）排除 shell 自身 `wgenty-code-desktop` 与非二进制资源
  （`wgenty-code.icns` 等）；新增 6 个单元测试覆盖命名判定与查找顺序。
- 完整图标集：`tauri icon` 生成 `.icns`/`.ico`/多尺寸 png，替换原单一 `icon.png`。
- CI：`release.yml` 新增 `desktop` job（tag 触发），原生架构矩阵
  （macos-13 x64 / macos-14 arm64 / ubuntu-22.04 x64 / windows-2022 x64），
  构建 daemon + web 前端 + `tauri build`，产物上传 Release 与 artifact。

### Added (Multi-Project, web + daemon)

- daemon 新增项目注册表（`~/.wgenty-code/projects.json`）：`GET/POST/DELETE /api/v1/projects`，
  主项目（daemon working_dir）恒为第一项；项目 = 任意目录（不要求 git 仓库）。
- session 按项目路由：`POST /sessions` 接受 `project_path`，sessions 存于各项目
  `.wgenty-code/sessions/`；list/get/update/delete/run/events 跨项目聚合与路由。
- 权限 policy、checkpoint 快照（`<project>/.wgenty-code/checkpoints/`）、memory 池
  （`<project>/.wgenty-code/memory/`）、codegraph 探测均按 session 所属项目隔离；
  同时修复了"相对路径按主项目校验、按绑定 workdir 执行"的权限校验旁路。
- worktree 端点支持 `project` 参数（list/create/delete），非 git 项目返回 400。
- web 侧边栏升级为多项目树：添加/移除项目、按项目分组 task(worktree) 与 session，
  非 git 项目隐藏 task 功能；新建 session 对话框按项目预填工作区。

### Fixed (Web)

- 修复 web 端工具调用"不可见"：daemon 此前把每一轮 LLM 流结束（含
  `finish_reason="tool_calls"` 的工具轮次）都广播为 `turn_done`，web 在工具执行前
  就停止监听，工具执行过程和最终回答均不渲染。现在仅真正的 turn 结束才发布
  `TurnDone`（每个 run 恰好一次），web 端对 `tool_calls` 轮次边界亦做了兼容。

### Changed (Memory Quality)

- Compact 抽取改为“少而精”：收紧 system prompt，写入前按
  `write_importance_threshold` / `max_extract_per_compaction` 过滤，并丢弃
  task 类型与常见会话噪声（todo/进度/this session 等）。
- 默认阈值更严格：`max_memories=200`、`importance_threshold=0.6`、
  `age_threshold_hours=48`、`recall_top_n=3`；写入门槛默认 0.6、单次最多 3 条。
- 低价值 `Knowledge`/`Preference` 不再永久保留，改为 4× 基础 TTL 衰减；
  high-importance 仍不受年龄限制。
- 新增 CLI：`memory prune`（project+global）、`memory list [--min-importance] [--limit]`。
- `memory` 子命令读取 `settings.json` 的 `storage.memory.*` 阈值。

### Changed (Checkpoint)

- Per-mutating-tool `git stash` checkpoints are replaced by **per-turn file-content snapshots** under `.wgenty-code/checkpoints/<turn-id>/`.
- Before `file_edit` / `file_write` / `apply_patch`, the pre-edit content is captured once per (turn, path). `undo` rewinds only those files — unrelated untracked files are left alone (no `git reset` / `git clean` / stash pop).
- Retention: `agent.checkpoint.keep_n` (default 10). Subagent edits fold into the root turn snapshot.
- Manual `checkpoint` / `undo` tools remain; they now target turn ids instead of stash SHAs.

### BREAKING (Sandbox)

- Shell tools no longer default to Minimal + silent bare exec on sandbox failure.
  - **Normal / AcceptEdits:** Standard + **Full network** (package managers) + **HardFail**.
  - **Plan:** High + **no network** + **HardFail**.
  - **Yolo:** Minimal + Full network + DegradeWithMark (marked bypass if direct spawn).
- Use **Yolo**, or `integrations.sandbox.defaults_by_mode` / `fail_mode_by_mode`, or
  `integrations.sandbox.enabled: false` (forces DegradeWithMark + UI/metadata marks).
- `run_test.allow_network` only forces `NetworkPolicy::Full` within the mode's security
  level; it no longer drops the level to Minimal.
- CLI `sandbox enable|disable` now persists `integrations.sandbox.enabled`.

### Added (Sandbox ↔ Permission Mode)

- Profile matrix via `SandboxPolicyResolver` (`src/sandbox/policy.rs`) and
  `ToolContext.effective_mode` (includes Plan; not a process-global lock).
- Settings block `integrations.sandbox` (`enabled`, `defaults_by_mode`,
  `fail_mode_by_mode`).
- Shared exec helper `sandbox_exec` with fail-closed / degrade-with-mark metadata
  (`permission_mode`, `sandbox_level`, `sandbox_bypassed`,
  `sandbox_enforcement_fidelity`, …).
- TUI sticky session badge `⚠ SANDBOX BYPASS` when shell runs outside OS isolation.
- `sandbox status` shows enforcement fidelity and resolved mode → level / fail_mode.

### Changed (Subagent Lifecycle)

- `task` 工具统一为单一异步路径：每次调用立即生成一个 coordinator 拥有的子代理并返回结构化确认（`child_id` / `task_group_id` / `status:"running"`），移除 `background` 同步/后台模式开关。模型传入的 `background` 参数在兼容期内被忽略并在确认元数据中以 `ignored_arguments` 标注。
- 父代理（非根）在返回最终结果前必须执行一轮子结果合成（`collect_children_for_synthesis` + `begin_finalizing`），已完成的直接子代理结果作为 `<child-results>` 系统消息注入下一轮。
- 持久主代理永不为终态；已就绪的根直接子代理组通过 `POST /api/v1/agents/task-groups/claim` 原子领取（exactly-once），并由 TUI 以隐藏的合成续轮注入模型，不产生可见用户消息。
- `/clear` 与应用关机通过 coordinator 取消过时的子代理子树并推进 generation（`POST /api/v1/agents/generation/reset`、`POST /api/v1/agents/session/cancel`），过时 generation 的结果不再可领取。
- TUI 子代理导航改为基于短期 capability 的逐层下钻（Enter 下钻、Backspace 回退），不暴露后代/兄弟/全树。

### BREAKING

- 项目说明（`AGENTS.md` / `WGENTY.md`）不再以 system message 形式注入 prompt 链。
  新增 `<system-reminder>` 通道，每轮拼到 user message 头部；同时聚合
  `~/.wgenty-code/WGENTY.md` 与 `~/.wgenty-code/rules/*.md`，以及
  `UserPromptSubmit` hook 的 `InjectContext` 动态注入。

  影响范围: 依赖旧 system message 文本（如 `# AGENTS.md`、
  `# WGENTY.md — 项目规则与约定`）的下游工具需要更新。

### Added

- 通用 MCP stdio client：支持 `initialize`、`tools/list`、`tools/call`，并将远程工具注册到主 Agent 与子 Agent 共用的 `ToolRegistry`。
- 第三方本地 CodeGraph MCP 集成，默认尝试启动 `codegraph serve --mcp`；不可用时非致命降级到 grep/lsp。
- CodeGraph 可用性差异化探测：区分未安装 / 未初始化 / 已就绪 / 已免打扰四态，启动时 stderr 一行通知 + prompt 环境层注入实时状态，引导用户 `npm i -g @colbymchenry/codegraph` 或 `codegraph init`。未安装/已免打扰时短路跳过 MCP spawn。按项目持久化免打扰通过 `dismiss_codegraph_guidance` 元工具。
- `<system-reminder>` 注入通道（与 Claude Code 1:1 对齐：`# wgentyMd` 标题、双 preamble、`Contents of <abs-path> (<desc>):` 来源标注）。
- 4 个文件源 reader：用户级 `~/.wgenty-code/WGENTY.md` + `~/.wgenty-code/rules/*.md`，项目级 `WGENTY.md` + `AGENTS.md`。
- `HookAction::InjectContext` 端到端接通：`UserPromptSubmit` hook 的 `injected_content` + `priority` + `visibility` 现在通过 reminder 通道注入下一轮 user message。
- `PromptContext::project_root` + `with_project_root` builder。
- `ReminderOutput { to_model, to_transcript }` 双轨输出（按 `LayerVisibility` 分流）。
- Token 预算警告：按完整 reminder 块（preamble + 4 文件源）估算，超 2000 tokens 时 session 启动期一次性 `tracing::warn!`。

### Changed

- 移除项目内置 CodeGraph 索引器、`.codegraph/index.db` 格式和 `wgenty-code codegraph` CLI，统一使用第三方 CodeGraph MCP。
- `UserPromptSubmit` hook 触发时机：从 `tui/app/input.rs` 的 `tokio::spawn` fire-and-forget 改为 `AgentLoop::process_input_inner` 内 `await`（10s 超时降级为空 outcomes）。

### Fixed

- 修复 scoped UI viewer 凭据缺失或 daemon 重启后失效时，主窗口 subagent selector 消失的问题。
- 修复 scoped agent view 丢弃 subagent task label，导致 selector 名称显示为空的问题。
- 修复 `bundled-skills` 默认 feature 在 CI/全新 checkout 时因 `.wgenty-code/skills/` 缺失导致 `rust-embed` 编译失败（`#[derive(RustEmbed)] folder does not exist`）的问题：恢复该目录为已跟踪的打包源，并在 `.gitignore` 中以 `!.wgenty-code/skills/` 例外保护，防止再次被"开源清洗"误删。
- 修复 `BundledSkills::install_to` 只识别扁平 `<name>/SKILL.md`、对命名空间技能（`superpowers/<name>/`）和支撑文件（`comet/scripts/*`、`comet/reference/*`）处理错误的问题：改为镜像整棵嵌入树，按 `SKILL.md` 派生规范名（`<namespace>:<name>`），并对 `scripts/` 下文件设置可执行位。`count`/`list_bundled` 同步改为按 `SKILL.md` 计数与命名。

## [0.1.0] - Unreleased

### Added

- Initial Rust rewrite of Wgenty Code CLI
- High-performance REPL with ratatui TUI
- Multi-provider API support (Anthropic, DeepSeek, DashScope)
- 25 built-in agent tools (filesystem, search, execution, meta)
- Two-stage guardian security review (rule-based + LLM)
- OS-level sandboxing (macOS Seatbelt, Linux seccomp-bpf, Windows Job Objects)
- 8-layer prompt assembly system
- RLM architecture (Planner → Executor → Aggregator) for complex task decomposition
- Plan mode with structured plan panel
- Sub-agent delegation with recursion control
- MCP protocol support
- Plugin system with hot-reload
- Session management (save/load/delete/search)
- Feature-gated modularity (CLI, GUI, Web)
- Internationalization (10 languages, Fluent format)
- Daemon mode with HTTP API
- Team memory sync
- Skills system with bundled skills

[0.1.0]: https://github.com/zhentingWu-wzt/wgenty-code/releases/tag/v0.1.0
