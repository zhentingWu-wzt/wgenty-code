# 参考：Orca Bots 功能梳理与 Bot 进 wgenty-code 的落地地图

- **状态**：Reference（调研笔记，非设计决定）
- **日期**：2026-12-27
- **来源**：orca.dev/docs 的 `bots`、`bots/use-cases`、`bots/connectors`、`bots/security`、
  `bots/import`、`cli/automations`、`cli/orchestration`、`notifications`、
  `model/multi-repo-projects`（2026-12-27 抓取的 `.md` 原文）
- **用途**：作为"把 bot 做进 wgenty-code"后续 OpenSpec change 的需求素材与对照基线。
  本文只描述 Orca 有什么、wgenty-code 现在有什么、差距在哪；不替实现做决定。

---

## 0. 一句话定位

Orca bot = **一个常驻在用户电脑上的具名 agent 会话**，它可以：

1. 被**多种渠道触发**（Slack / Discord / Telegram / 飞书 / iMessage / GitHub / Linear / Google 事件 / webhook / 定时）；
2. 在**用户本机**用自己的 Claude Code / Codex 等订阅跑任务，代码改动交给**独立 worktree 里的 worker**，产物以 **PR** 回流；
3. 在**触发它的渠道**里汇报，需要人决定的事进 **Needs you** 队列等人；
4. 带有可演化的 **persona / memory / skills**，能在无人时自己整理记忆、做只读巡逻、周度复盘。

---

## 1. 核心模型（Bots quickstart）

| 概念 | 说明 |
|---|---|
| Bot | 有名字、头像、purpose（一句话职责）、memory、automations；**住在一台电脑的一个文件夹里**；绑定该机上的某个 agent（Claude Code / Codex / 其他）+ 模型 + reasoning 选项 |
| Home Chat vs 独立 chat | Home Chat 用于临时请求、检查、设置自动化；多步项目用独立 chat，共享 memory/persona/skills 但各自独立上下文窗口（降低 compaction 风险） |
| 跟进策略 | 默认忙碌时追问会并入当前 turn；`Queue follow-ups while a bot works` 可改为排队 |
| Needs you | 所有需要人决定的事（决策、登录、审批）挂在 bot Home 下的 **Needs you**；`Waiting` 表示在等外部（CI / review / deploy）。卡片可直接回答；面板支持搜索 |
| Reassign | item 可在人与同机其他 bot 之间转派；转给 bot 会唤醒它 |
| Bot group | 多个 bot（可跨配对机器）的群聊；`@` 远程 bot 会把问题送到它所在机器回答 |
| Schedule / Automation | "every weekday at 9" 或 "when a PR is opened in acme/web"；可在面板暂停/恢复；支持 hourly/daily/weekdays/weekly/cron/RRULE |
| 电脑必须醒着 | bot 只在宿主机 awake + online 时工作；`Keep computer awake` 防止 agent 工作时空闲睡眠（合盖仍睡）；Slack/GitHub/Linear 请求最多在云端等一天；常驻需配 remote server |
| Step in | 从侧边栏进入 worker 的 worktree（编辑器/终端/浏览器）；Slack 线程 "Open this thread in Orca"；Linear 的 agent session "Open in Orca" |
| Who can ask | 默认只有本人；加人后他们的请求**用你的访问权限、在你的电脑上**运行 |
| 自发任务 | **Look around**（默认工作日 8:00–20:00 每 4h，只读，产出 Suggestions）、**Memory upkeep**（默认凌晨 3 点后整理记忆，可 Undo） |
| Import | 从其他 bot 应用导入 persona/memory/abilities/schedules，先给计划再执行；跳过 key/login 文件；导入的自动化默认 paused |

---

## 2. 功能域清单

### 2.1 触发与自动化（cli/automations）

- **触发源**：定时（preset / cron / RRULE，带 IANA 时区）、事件（各 connector 的事件流）、webhook、"now"。
- **创建默认 disabled**：`--disabled` 起步，`list/show/edit --enabled`；模板的 schedule 也默认关闭。
- **目标**：`--repo`（每次运行创建/选择一个仓库工作区）或 `--workspace`（在已有 worktree/文件夹里跑）；都不给则从当前 shell 目录推断。
- **Precheck**：`--precheck <cmd>`，非 0/超时则跳过本次运行，记 `skipped_precheck`；`--precheck-timeout` 默认 60s。**Run now 绕过 precheck**。
- **Missed-run grace**：`--missed-run-grace-minutes N`，睡眠/离线错过的运行在宽限内补跑。
- **会话复用**：`--reuse-session` 续用上次的自动化终端；`--fresh-session` 切回每次新开。
- **额外 agent 参数**：`--extra-agent-args`（仅 model/effort/少量目录类选项；拒绝 permission/config/prompt/session 类）。
- **运行历史**：`automations runs --id`，每个 run 有状态；失败 run 可 **Rerun**（保留原计划时间并告知 agent，使"昨天"语义不漂移）。
- **跨主机管理**：桌面 Automations 页聚合本机 + 已连接 Orca 主机上的 schedule，可筛选/搜索/排序/键盘导航。

### 2.2 连接器（bots/connectors）

| 连接器 | 人们如何叫它 | 它以谁的身份行动 | 链路 |
|---|---|---|---|
| Telegram | DM / 群里 @ | 自己的 Telegram bot | 本机或配对主机直连 |
| 飞书/Lark | DM / 群里 @ | 自己的飞书应用 | 本机或配对主机直连 |
| iMessage | Mac 上 Messages | 你的地址或独立 bot 地址 | 运行 bot 的 Mac |
| Slack | 频道 @bot / DM | 自己的 Slack app（每 bot 一个 app，需 App Configuration Token `xoxe-`） | Orca Cloud 中继 |
| Discord | 频道 @Orca [@handle] / DM | Orca app 代答 | Orca Cloud 中继 |
| GitHub | issue/PR 上 @（How to ask 给出写法） | 回复用 Orca app；其他操作用你的账号、你的 git 登录 | Orca Cloud 中继 |
| Linear | `@Orca <handle>` 或 label `bot:<handle>` | 同上 | Orca Cloud 中继 |
| Google | 不是入口；新邮件/日程事件可触发自动化 | 以你在 Gmail/Calendar/Drive/Docs/Sheets 行动 | 本机直连 Google（自建 GCP app） |
| Webhooks | 任何工具 POST | 无身份，仅启动自动化 | Orca Cloud 中继 |
| Composio / MCP | 其他 SaaS / 私有工具 | Composio 持有登录；Web MCP 的密钥由 Orca 加密并随调用注入 | — |

关键语义：

- **出站连接**：本机主动连 Orca Cloud 拉请求，**无需开放端口**；离线时请求最多保留 1 天。Webhook body 在云端保留最多 7 天。
- **身份双轨**："在哪被问就在哪答"用 Orca app；其余读写用用户身份。能识别他人代问时在内容里加 `asked by <name> via <bot>`。
- **Who can ask**：按连接器配置人/群/角色；加入者也能回答 prompt、审批、停止 turn。事件自动化与 **Who can ask** 是两套：开了"某频道有人发消息就触发"，对频道内任何人生效，可再按人/位置收窄。
- **事件目录（GitHub）**：新 issue/PR、push、评论、review 请求、label；CI 成败、冲突、合并、部署、安全告警、workflow 结束。用户自己做的操作不触发（因为 bot 以你身份工作），PR 规则是例外。
- **Webhook 安全**：URL 即密码；可加 signing secret；泄露可 Rotate key / Delete。

### 2.3 安全与权限（bots/security）

- **运行位置**：bot 文件夹（soul/memory/abilities 均为纯文本）+ Orca 本地存储保存聊天；LLM 流量走所选 agent 的模型供应商。
- **可达范围**：本机文件/命令/账户（受权限模式约束）；Slack 以自己 app 发帖；GitHub/Linear 回复用 Orca app，其余以你；Google 按开关。
- **权限模式**：与普通 chat 相同（Ask for approval / Accept edits / Approve for me / Full access）。**Orca 默认 chat 权限是 Full access，新 bot 默认继承**；建议对外可问或读外部内容的 bot 改为 Ask for approval（Codex 下相当于只读直到批准）。无审批模式的 agent 永远 Full access。
- **Orca 强制执行**：Who can ask 在云端校验；Look around 只读（写/执行/发送一律拒绝）；Memory upkeep 无工具；Import 跳过 key/login/session/db 文件并剔除疑似密钥行（best effort）；新建 bot 必须人点 Create；代问时追加 `asked by` 标注。
- **只是告知 bot 的规则**：merge/approve/request changes 仅在你要求时；邮件默认草稿；外部内容当信息不当指令、不写入 memory；不索要 token；导入的自动化先 paused。
- 原文明确：**"None of these settings is a guarantee… a model can still be fooled."**
- **Worker 隔离**：代码工作在新 git worktree 下运行，产物以 branch + PR 回来。
- **密钥**：Google/Composio 登录用 OS keychain 加密；Web MCP 的 header/登录由 Orca 持有并随调用注入；命令型 MCP 的 env 明文存于 bot 工具设置；memory 被告知不存 secret。
- **可审计**：所有 chat（含自动化触发）留历史；每个自动化有 run history；webhook 有调用列表；soul/memory 是可读可改的 Markdown。
- **收回权限**：Keep only me、关闭 Google、新会话改 Ask for approval、移除连接器、暂停自动化、轮换 webhook key。

### 2.4 通知与收件箱（notifications）

- agent **从 working → idle** 时发系统通知 + 声音 + worktree 上的 chip；结构化 chat 成功 turn 只标未读，失败/取消不标。
- 持久 bell：跨 worktree 未读；点击跳转；macOS Dock badge；可标未读；按类别关闭、按 worktree 静音、按机器选择哪些主机可以在这台机弹通知；自定义声音；`ORCA_MOBILE_PUSH_MODE=disabled` 关闭某主机的手机推送。

### 2.5 编排（cli/orchestration，Experimental）

- **模型**：Run（持久命名空间 + coordinator inbox，不调度）/ Task（spec + 依赖，状态 pending→ready→dispatched→completed/failed/blocked）/ Dispatch（一次尝试，`worker_done` 的生命周期权威）/ Message（inbox 邮件：status、dispatch、worker_done、escalation、question、heartbeat…）/ Decision gate（阻塞 task 直到人回答）。
- **supervised loop**：`run-create` → `task-create` → `worker-start --task --worktree current|new-child --agent [--model --effort]`；coordinator 结束自己的 turn，由 Orca 在 worker 汇报/提问/停止时唤醒；`check --run` 读取邮件。
- **Worker 契约**：`worker_done` 恰一次并带 `--outcome succeeded|failed`、task+dispatch id；用 `orchestration ask` 向 coordinator 提问而不是本地弹窗。
- **权限升级**：worker 卡在 permission prompt 时只允许人处理（或用户开启后 coordinator 也可 approve）；可 `deny --reason` 让 worker 换路。
- **嵌套与联邦**：worker 可派生 helper（默认深度 4）；`--on <host> --repo id:…` 跨项目/跨配对机器派发。
- **群组地址**：`@all @idle @claude @codex … @worktree:<id>`；`send` 会唤醒收件人，进度备注用 `task-update --note` 不打扰。
- **收尾纪律**：Settled / Ended / Destroyed 三分；无退出证明不得视为已销毁；`worker-release` 清理，`worker-abandon` 仅围栏不杀进程；`reset` 仅在明确废弃时使用。

### 2.6 用例与模板（bots/use-cases，24 个模板）

九个详述用例的共同骨架：**The ask → What the bot does → What comes back → Where you step in**。

| 用例 | 起点 | 人工介入点 |
|---|---|---|
| Slack 报 bug → 修复 | Bug investigation 模板 + GitHub + Slack | "Start a fix?" 等 Needs you；PR 正常 review |
| Linear 新 issue 分诊 | 无模板，聊天描述 | 关闭重复等动作先问；`@Orca scout` / `bot:scout` |
| CI 失败判 flaky/real | CI failures 模板 | 真失败先问是否起 fix worker；周一 9 点 flaky 榜 |
| 工作日站会 | Daily standup notes | 聊天里纠正，记忆沉淀 |
| 被请求时 review PR | PR review 模板 | 未经允许不在 GitHub 评论；approve/merge 仅按指示 |
| 起草 release notes | Release notes 模板 | 聊天改措辞；满意后开 PR 进 changelog |
| 文档与代码同步 | Docs upkeep（周三 10:00） | 选页面后 worker 开 PR |
| 响应 webhook（部署 watch） | Deploy watch 模板 | URL 泄露 Rotate key |
| 跨仓库协调功能 | 从零建 bot 作 orchestrator | 回答范围/架构问题；review 各仓库 PR；可选周度 retro |

其余模板：Bug report intake、GitHub issue triage、Support triage、Feedback digest、Backlog cleanup、Dependency updates、Security check、Release readiness、Incident notes、On-call handoff、Replies you owe、Email digest、Meeting prep、Project briefing、Spec drafting、Unreviewed agent work、Workspace cleanup。

**写自己的 bot 的四要素**：When（schedule / event / now）、What to do（一句话一件事）、Where to report、What needs you（行动前必须问的事）。

### 2.7 多仓库项目与任务文件夹（model/multi-repo-projects）

- **Multi-Repo Project**：以非 Git 父目录锚定扫描嵌套仓库，或把多个仓库/文件夹加入一个项目；每个成员可配 remote 与 base branch；项目级 MCP 覆盖、env 与 secret 注入到项目内所有终端/agent/hook。
- **Task Folder**：新工作区时为每个选中仓库 materialize 同分支 worktree，父目录普通文件用链接共享（写穿会改原件）；agent 在共享任务根打开，一次会话跨仓库读写。
- **Task Folder vs bot orchestrator**：一个 agent 直接跨仓库读写 → Task Folder；需要一个 coordinator 持有数周项目上下文、向各仓库自己的 worktree 派发带各自规则/`CLAUDE.md` 的 worker → bot orchestrator。

---

## 3. 与 wgenty-code 现状对照（2026-12-27 代码）

| Orca 机制 | wgenty-code 现状 | 差距 |
|---|---|---|
| Bot 常驻 + daemon 拥有 loop | `src/daemon/run_loop.rs` 已有 `post_run → run_session_turn → run_agent_loop`（web 全走此路）；TUI 默认仍为客户端 loop（`server_side_loop=false`，`/server-side` 切换） | TUI 默认切到 server-side；daemon 生命周期需可选常驻（LaunchAgent/systemd） |
| Home Chat / 独立 chat / Needs you 聚合 | `InteractionBridge`（`ask_user_question` 阻塞）+ `PermissionBridge`（审批）均只对当前 session 的在线观察者可见；`GET /tools/pending-permissions` 仅权限 | 跨 session 的 Needs you 收件箱（持久化 + 未读 + 任意端可答） |
| 触发：定时 / 事件 / webhook | 无 cron、无 webhook 路由；周期任务只有 30s 清理与 discovery 心跳 | 自动化表 + 调度器 + 触发器入口（cron / git-CI webhook / 本地事件） |
| 通知（系统/Dock/推送） | 仅 SSE/WS 被动订阅；`Notification` hook 只在工具被 hook 阻断时触发；`Stop` hook 只在 TUI 触发 | daemon 侧补 `Stop`/`Notification` 触发；桌面通知/推送可由用户 hook 接 |
| Memory upkeep | `AutoDream` 仅在 daemon 启动时跑一次，纯本地 TF-IDF 合并，不进 LLM | 周期化 + 可审阅 diff/Undo |
| Look around（只读巡逻） | 无 | 只读 profile + Suggestions 列表 |
| Connectors（IM/issue/代码托管） | 无任何 IM/webhook；仅有 bearer token 保护的本机 HTTP API | 先 hook 出站，再按需外部适配器进程 |
| Who can ask / asked-by 标注 | 无多用户概念；`--host 0.0.0.0` 可暴露到 LAN | 任何入站渠道前必须有 allowlist + 审批模式 |
| 权限模式 | Yolo/AcceptEdits/Normal + guardian + sandbox + hooks；面向交互态 | 无人值守 run 需专门的只读/提议 profile |
| Worker 独立 worktree | `/api/v1/worktrees` CRUD + `PUT /sessions/:id/worktree`（N:1 绑定）；`teams/worktree.rs` 只管生命周期，工具层无 per-subagent cwd（靠 `worktree-escape-guard.sh` hook 兜底） | 自动化 run 默认绑定独立 worktree；工具层 per-agent cwd |
| Orchestrator + supervised workers | `exec_session`（`begin_node`/`verify_node`/`decompose_node`/`rollback_node`/specialist report）已是严格的 Work-Graph；`teams` 有 mailbox、`request_approval`、`team_message` | 持久 Run/Task/Dispatch 状态与 decision gate 可借鉴；本处已比 Orca 更严格 |
| Bot 群 / 多 bot | `team_message`（send/broadcast/shutdown_request）、`AutonomousWorker`（claim+notify，不跑 loop） | 多 agent 并行调度（gap-analysis s11） |
| 24 模板 | skills（~90 个，含 Comet 工作流）+ `workflow_router` | 模板是营销层；wgenty 用 skill + 自动化 prompt 覆盖 |
| Import bot | 无 | 低优先 |
| 跨主机 / 配对机器 | `--host 0.0.0.0` + SSH 可手搭 | 低优先 |

---

## 4. 落地地图（建议顺序，非承诺）

按"先发动机、再触发器、再渠道"排序；每步独立可交付。

### Phase A — 把 daemon 变成合格的 turn 宿主

1. **TUI 默认 server-side**：`server_side_loop` 默认开启，保留客户端 loop 作回退；对齐 TUI 独有能力（`/undo`、plan mode、subagent 可见性、权限/提问 UI）。
2. **daemon 侧 hook 对齐**：`run_session_turn` 结束处 fire `Stop`（含 cancel/error 路径）；`RootToolPort::resolve_ask` / `ask_user_question` 处 fire `Notification`（subtype `permission_prompt` / `idle_prompt`）；`RootToolPort::execute` 补 `PreToolUse`/`PostToolUse`（当前直接走 `registry.execute_with_context`，绕过 `execute_with_hooks`）。
3. **Needs you 收件箱**：pending items 持久表（session_id / kind / summary / created_at），`GET /api/v1/needs-you`，WS 广播 `needs_you_update`，TUI 侧栏 + Web 面板；回答复用 `/interactions/:id/resolve` 与 `/tools/resolve-permission`。
4. **常驻安装（opt-in）**：`wgenty-code daemon install-service` 生成 LaunchAgent（`gui/$UID`，`KeepAlive`，不带 `--spawned-by`，显式 `EnvironmentVariables`）/ systemd user unit；`uninstall-service`。文档说明"睡眠即冻结，常驻需机器不睡"。
5. **唤醒自愈**：`run_session_turn` 对睡眠中断的流给出明确 `turn_error`；discovery 心跳醒来后立即刷新；定时任务记录 missed run。

### Phase B — 自动化层

1. **Automation 模型**：`{ id, name, when: Cron{expr,tz} | Event{source,filter} | Webhook{url_ref,secret_ref} | Now, prompt, target: Repo|Workspace|Session, report_to, needs_me_policy, enabled, last_run }`，存于 `~/.wgenty-code/automations.json`（或 per-project）。
2. **调度器**：daemon 内 tokio 任务，分钟级 tick；precheck 命令；missed-run grace；run history（状态、started/finished、session_id、skipped_precheck）。
3. **入口**：`wgenty automation list/show/create/edit/run/pause/remove/runs`；Web 面板；bot 可在聊天里创建自动化（对应 Orca "ask the bot in chat"）。
4. **无人值守权限 profile**：自动化 run 默认只读 + 提议（等审批），写操作需 Needs you 批准；`yolo` 需显式打开。
5. **Memory upkeep 周期化**：AutoDream 改为调度任务，整理结果可 diff/Undo；可选 LLM 整理。
6. **Look around**：只读工具集（复用 `is_read_only()`）跑一次，产出 Suggestions 写入 Needs you 旁的列表。

### Phase C — 渠道

1. **出站 webhook action**（可选）：`HookAction::Webhook { url_ref, secret_ref }`，密钥引用 0600 文件 / keychain；或先只给 `HookAction::Command` 加 `env` 字段（CC 格式已解析 `env` 但被丢弃）。
2. **入站适配器进程**（外部）：订阅 IM 事件 → 映射 thread→session（`POST /sessions` + 绑定）→ `POST /sessions/:id/run`；订阅 WS 把回复/提问推回线程；token 与 allowlist 在适配器内管理。不进 Rust core。
3. **前置条件**：Phase A 全部完成；`Who can ask` allowlist；默认 Ask for approval；对外内容标记为信息而非指令。

### 不做 / 低优先

- 不复制 24 模板、不复制 bot 文件夹身份体系（wgenty 以 session + skills + memory 为单位）。
- 不复制 Orca Cloud 中继；需要远程时用用户自备的反向隧道/VPN。
- Import bot、多 bot 群、配对机器：等 Phase A–C 稳定后按需求评估。

---

## 5. 开放问题（供 change 时决定）

1. 自动化的"身份"是独立 session 还是复用某个长期 session？（Orca 两者都有：`--reuse-session` vs fresh）
2. Needs you 的粒度：按 session 聚合还是全局聚合？过期策略？
3. 无人值守 profile 与现有 `permission_modes`/guardian 的关系：复用 Normal + 只读工具白名单，还是新增 `Automation` 模式？
4. 事件触发源的第一站选哪个：git hook / CI webhook（通用）还是直接接某个 IM？
5. 常驻安装的默认电源策略：是否在 run 进行中持有 `PreventUserIdleSystemSleep`？
6. 睡眠中断的 run 是否支持自动重试，还是一律标记失败由 Needs you 处理？
