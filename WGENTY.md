# WGENTY.md

此文件为 Wgenty Code 在此仓库中工作时提供指导。

## 项目元信息

- **名称**: `wgenty_code`
- **版本**: `0.1.0`
- **描述**: High-performance Rust implementation of Wgenty Code CLI
- **语言**: Rust 2021 edition (MSRV 1.75+)
- **许可证**: MIT
- **仓库**: https://github.com/zhentingWu-wzt/wgenty-code

## 构建与运行

```bash
cargo build                          # Debug
cargo build --release                # Release
cargo run -- repl                    # REPL（默认）
cargo run -- repl --prompt "分析项目"
cargo run -- query --prompt "hello"  # 单次查询
cargo run -- --version / --help
```

### CLI 子命令

`Repl | Query | Config | Mcp | Plugin | Memory | Voice | Init | Update | Services | Agent | MagicDocs | TeamSync | Skills | Sandbox | StressTest | Daemon | Subagent`

- **Config**: `show | set <key> <value> | reset`
- **Mcp**: `add --name <n> [--path] | remove --name | list | restart`
- **Plugin**: `install | remove | update | enable | disable | search | list`
- **Memory**: `status | clear | dream | autodream | prune | list`
- **Agent**: `--agent-type <explore|plan|general-purpose> --prompt <text>`
- **Skills**: `list | execute <name> [args...] | search <query>`
- **Sandbox**: `status | enable | disable`
- **Daemon**: `--port <port>`（默认 8371）
- **Subagent**: 离线只读查询子代理 transcript（直读 SQLite，不启动 agent）
  - `list [--session <id>] [--status <s>] [--limit <n>]` — 倒序表格（id/label/status/root-cause/duration/rounds/started_at）
  - `trace <id> [--format call_tree|error_timeline|html|chrome] [--raw]` — 渲染单次 trace；`--raw` 打印诊断 JSON；未知 id 退出码 2
  - `health [--period 1h|24h|7d|30d|all] [--session <id>]` — 成功率 + 按 `FailureRootCause` 分组的失败模式

### Docker

```bash
docker build -t wgenty-code:latest .
docker run --rm wgenty-code --version
docker run -it --rm -v ~/.wgenty-code:/home/wgentycode/.wgenty-code wgenty-code repl
```

---

## 测试、Lint 与格式化

```bash
cargo test                                     # 全部测试
cargo test --all                               # 所有 target
cargo test <test_name>                         # 单测过滤
cargo fmt --check                              # 格式检查（CI 强制）
cargo fmt                                      # 自动格式化
cargo clippy -- -D warnings                    # 零 warning（CI 强制）
cargo clippy --all-targets -- -D warnings
cargo clippy --fix -- -D warnings              # 自动修复
```

---

## Feature Flags

```toml
default = ["i18n", "daemon", "bundled-skills"]
wasm = ["wasm-bindgen", "wasm-bindgen-futures", "js-sys", "web-sys"]
daemon = ["axum", "tower", "tower-http", "tokio-stream"]
i18n = ["fluent", "fluent-bundle", "unic-langid", "rust-embed"]
bundled-skills = ["rust-embed"]
export-icon = ["image"]
bundled-sqlite = ["rusqlite/bundled"]
scripting = ["dep:rhai"]   # Rhai `run_script` 工具；默认关闭（rhai 全量编译约 10s）
full = ["wasm", "i18n", "daemon", "bundled-skills", "export-icon", "bundled-sqlite", "scripting"]
```

按需构建：`cargo build --release --no-default-features`(纯CLI)，`--features full`(全量)，`--features scripting`(启用 `run_script`)

### 多个二进制目标

| 目标 | 入口 | Required Features |
|------|------|------------------|
| `wgenty-code` | `src/main.rs` | 无（default-run） |

---

## 架构概述

基于 **Harness Component Model**（s01-s12 机制模块）：

```
前端层 (CLI/TUI/Web/Desktop + Daemon)
  -> Agent Loop (agent/)          s01+s02: 核心循环 + SSE 流
  -> Prompt Assembly (prompts/)   分层指令注入（10+ 层）
  -> 业务层
     tools/        s01: Agent 工具（文件/搜索/执行/元操作）
     context/      s06+s07: 记忆/会话/压缩
     tasks/        s03+s07: 任务追踪
     teams/        s04,s09-s12: 子代理/团队
  -> 安全层
     guardian/     命令安全审查（规则模式 + 风险分级）
     sandbox/      OS 进程隔离
  -> 基础设施层
     api/          多 Provider 客户端
     mcp/          MCP 协议
     plugins/      插件系统
     config/       配置管理
```

### Work-Graph 运行时

`begin_node`、`verify_node`、`rollback_node` 与 `verify_and_complete` 通过可信
`ToolContext` 中的 agent session 解析其 ExecutionSession runtime。daemon 与
`query` headless 入口均注册这些工具；同一 session 复用一个 checkpointed
WorkState / 审计轨迹，不同 session 相互隔离。第一次 `begin_node` 会惰性创建图
turn；编译、测试和最终验证仍由代码执行的外部锚点决定，模型文本不能声明通过。

daemon 还向已注册的专用子 Agent 提供 `submit_specialist_report`：该工具只从可信
`ToolContext` 识别仍存活的 child `NodeType`，不接受模型提供的 producer、session 或
turn。报告只能写入当前 active node/turn 的 `WorkState`，并立即写入 checkpoint；字段
权限与报告类型仍由 `WorkState` 校验。它是给后续静态 Work-Graph 的类型化交接入口，
不能写外部锚点、验证结果或路由结论。

当前的静态诊断模板将可重试的 compile/test/final-command 锚点失败先路由到
`RootCause`，daemon 会通过既有 `task` 执行器启动预注册 leaf 子 Agent，并在 child
future 启动前把其可信身份绑定到同一 node/attempt；从预留到报告 checkpoint 前，根
Agent 的非只读工具调用都被拒绝。只有该 child 能成功提交报告，代码才记录并返回
`Implement` 边。child 失败、取消或完成却未报告时，运行时会耗尽该次重试预算、写入
`Escalate` 审计事件，并将当前 node / 验证会话标记为 Failed；边界违规和预算耗尽也
直接 `Escalate`。之后必须通过人工决策或既有 rollback 生命周期恢复，不能把失败诊断
悄悄转为 `Implement`。
`submit_specialist_report` 返回的 `next_step` 始终由当前结构化 State 计算，报告不能
自行批准结果。

进程重启后，运行时从 `.wgenty-code/snapshots/<session-id>/` 载入既有
`session.json`、active turn 的 `WorkState` 和审计轨迹；损坏或结构不一致的快照会带
上下文失败并保持原文件不变。若恢复状态仍选择 `RootCause`，daemon 仅依据该持久化的
node/attempt 和外部锚点重新派发一个**新** child，再按正常预绑定流程启动它。旧 child ID
永不恢复；恢复不会重跑 compile/test/verify 锚点或增加 attempt。`Complete`、`Escalate`
及非 RootCause 路由不会派发 child。

请求链路：`用户输入 -> CLI解析 -> Settings加载 -> Prompt组装(8层) -> API SSE -> 工具调用 -> Guardian审查 -> Sandbox执行 -> 流式返回`

**Web 前端**（`web/`，React + Vite + TS）：与 TUI 平行的 thin client，通过 daemon 的 `/api/v1/*` 驱动 agent。daemon 的 `/chat/stream` 是纯透传代理，**工具执行与续轮循环在浏览器端**完成（镜像 `src/agent/runtime/loop_.rs`）。启动：`cargo run --features daemon -- daemon` 后 `cd web && npm install && npm run dev`，打开 `http://localhost:5173`（token 由 Vite dev server 从 `~/.wgenty-code/daemon.token` 注入）。能力：流式聊天、Markdown/diff 渲染、权限审批、停止中断、Sessions/Todos/Tasks/Model/Memory/Config 侧边面板。Memory 面板依赖 Tier 2 后端端点（`/api/v1/memory*`，包装 `MemoryManager`）。

**Desktop 桌面端**（`desktop/`，Tauri 2.0）：复用 `web/` React 前端的第三个纯视图客户端。Tauri webview 装入同一 React 应用，通过 daemon 的 `/api/v1/*` + SSE 事件流驱动。daemon 自动发现/拉起（`desktop/src-tauri/src/daemon_manager.rs`）；token 由 Tauri Rust 宿主注入（fetch monkey-patch，浏览器端不接触密钥）；CORS 通过 `tauri-plugin-localhost` 保持 origin 在 daemon 白名单内。`desktop/src-tauri/` 是独立 crate（不在主 workspace），默认 `cargo build` 零影响。platform Adapter 层（`web/src/platform/`）隔离浏览器与桌面特有能力（daemon 启动、窗口事件等），App 代码零 `if (isTauri)`。启动：`cd web && npm run dev` + `cd desktop/src-tauri && cargo tauri dev`。能力：全部复用 web/（流式聊天、Markdown、工具展示、权限审批、Sessions/Search/Checkpoints/Undo、Config 编辑、MCP 管理、Memory 搜索/删除、Subagent 树、Todos 实时同步）。

**Desktop 打包**（daemon 以 externalBin 方式捆绑进安装包）：daemon 以**独立进程**随 app 分发（`wgenty-code daemon`），Tauri 侧通过 `bundle.externalBin` 打包。约定：`desktop/src-tauri/binaries/` 下放置 `wgenty-code-<target-triple>` 命名（Windows 为 `wgenty-code-<target-triple>.exe`）的 daemon 二进制，`daemon_manager.rs::locate_daemon_binary` 在 resource_dir 中按前缀 `wgenty-code` 查找。本地一键打包：`bash desktop/scripts/bundle.sh`（构建 daemon release → 复制为 target-triple 命名 → `cd web && npm run build` → `cargo tauri build`），产物在 `desktop/src-tauri/target/release/bundle/`。CI 由 `release.yml` 的 `desktop` job 在 tag 触发时完成（三平台：macos/linux/windows，原生架构）。

Prompt 分层（10+ 层）：base_instructions → context_assembler → permissions → developer → collaboration → environment → memory recall → skills_inventory → 全局 WGENTY.md → 用户 rules → 项目 WGENTY.md → AGENTS.md

---

## 核心模块

- **agent/**: `StreamProcessor` 共享 SSE 流解析，产生 `StreamEvent`(Chunk/ToolCall/Error/Done)
- **api/**: `ApiClient` 多 Provider 支持(DeepSeek/Anthropic/DashScope)，`detect_provider()` 自动路由
- **tools/**: `Tool` trait(name/description/input_schema/execute/is_read_only)，**`is_read_only()` 默认 false**，只读工具必须显式返回 true。25个内置工具：filesystem(read/write/edit/apply_patch/list/view)、search(grep/glob/search/web_search/web_fetch)、execution(run_shell_command/start_shell_session/write_stdin/kill_session/git/run_test/background)、meta(think/lsp/ask_user/update_plan/note_edit/compact)、checkpoint。`with_settings()` 按 provider 动态移除不兼容工具
- **guardian/**: 规则审查（模式匹配 + 风险分级），RiskLevel: Low/Medium/High/Critical；Critical 自动拒绝
- **sandbox/**: `SandboxBackend` trait，macOS(Seatbelt)/Linux(seccomp-bpf)/Windows(Job Objects)，无内核时降级 no-op
- **context/**: `ConsolidationEngine` 3层压缩，`ContextWindow`/`HistoryManager` 窗口管理，双源记忆存储（project + global），`MemoryOrigin` 区分 project/global 范围，`MemoryContextInjector` 负责召回/格式化
- **tasks/**: `TodoWrite` 会话清单(max 20, 1 in_progress)，`TaskManagement` 持久化 CRUD
- **teams/**: `AgentSession` 子代理(explore/plan/general-purpose)，`mailbox` 异步 JSONL
- **mcp/**: JSON-RPC 2.0 server + stdio client，支持外部 server 的 initialize/tools/list/tools/call，并将远程工具代理进统一 `ToolRegistry`
- **CodeGraph**: 通过本地第三方 `codegraph serve --mcp` 提供代码导航；项目内不再维护重复的 tree-sitter/SQLite 索引器。未安装或未初始化时降级到 grep/lsp
- **plugins/**: `PluginManifest`，热加载+隔离
- **services/**: `ServiceManager` 管理 auto_dream/voice/magic_docs/team_sync
- **i18n/**: Fluent 格式，10 语言，feature-gated (`i18n`)

---

## 配置

**文件**: `~/.wgenty-code/settings.json`（JSON 格式，首次自动生成）

| 配置路径 | 类型 | 默认值 | 说明 |
|---------|------|--------|------|
| `models.main.name` | String | `deepseek-v4-pro` | 主模型名称 |
| `models.main.api_key` | Option | env var | API 密钥（推荐用环境变量） |
| `models.main.base_url` | Option | `https://api.deepseek.com` | API 地址 |
| `models.small` | Option | None | 子代理用小模型端点 |
| `models.planner` | Option | None | 规划专用模型端点 |
| `models.profiles` | Map | `{}` | 可切换的命名模型 profile。key 为 profile 名（`/model <name>` 使用），值为完整 `ModelEndpoint`。切换时整个 endpoint 复制进 `models.main`，子代理/fallback/规划自动跟随 |
| `models.active_profile` | Option | null | 当前激活的 profile key。`/model` 切换后自动写入并持久化；重启后保持上次选择 |
| `models.main.display_name` | Option | null | 人类可读标签（如 "Vanguard"），picker 与状态栏展示用；缺省回退到 `name` |
| `models.profiles.*.tier` | Option | null | 该 profile 的能力层级（`light`/`medium`/`heavy`），供子 agent 自动路由使用。与 profile 名解耦，路由器只认 tier |
| `models.routing.enabled` | bool | true | 子 agent 自动模型路由总开关。关闭后未显式指定 `model_tier` 的子代理一律用会话当前模型（类型默认与打分都不生效）；显式 `model_tier` 仍然生效。`agent.rlm.auto_routing=false` 也会强制关闭（AND 逻辑） |
| `models.routing.llm_fallback` | bool | true | `task` 工具的判断密度分数落在边界区间时，是否用 small 模型发一次 LLM 分类调用。`delegate` 子任务不看此项，边界带直接用会话当前模型 |
| `models.routing.boundary_low` | f64 | 0.3 | 判断密度分数 < 此值 → light tier |
| `models.routing.boundary_high` | f64 | 0.7 | 判断密度分数 > 此值 → heavy tier |
| `models.routing.type_tiers` | Map | `{}` | 按子代理类型覆盖默认档位，键为 `subagent_type`，值为 `light`/`medium`/`heavy`，例如 `{"explore": "medium"}`。未配置的类型走内置默认：`explore` → light，`root-cause` → medium，`plan` → heavy；`general-purpose` 与未知类型不打类型默认，直接进入打分 |
| `models.transport.max_tokens` | usize | 4096 | 最大 token 数 |
| `models.transport.timeout` | u64 | 120 | 请求超时(秒) |
| `agent.plan_mode` | bool | false | 规划模式 |
| `agent.token_budget.main_k` | usize | 0 | 主 Agent Token 预算(千)，0=无限 |
| `agent.token_budget.subagent_default_k` | usize | 0 | 子代理默认 Token 预算(千) |
| `agent.subagent.max_depth` | usize | 1 | 子代理最大嵌套深度 |
| `agent.subagent.max_concurrent` | usize | 5 | 最大并发子代理 |
| `agent.subagent.timeout_secs` | u64 | 10800 | 子代理超时(秒) |
| `agent.subagent.permission_mode` | Option | null | 子代理权限 mode 覆盖；null=跟随 root 共享 policy/session_rules |
| `agent.subagent.ask_strategy` | enum | `escalate_to_user` | 子代理 policy Ask：`escalate_to_user` / `deny` |
| `agent.subagent.explore_readonly` | bool | true | explore/plan 隐藏 file_write/edit/apply_patch |
| `agent.subagent.approval_timeout_secs` | u64 | 60 | 子代理升级审批超时(秒) |
| `agent.subagent.timeout_decision` | enum | `deny` | 审批超时决策（fail closed） |
| `agent.subagent.trace.sink` | enum | `both` | trace 流式输出：`file`/`daemon`/`both`/`off`；默认 `both`（JSONL + daemon SSE，web/服务端实时进度依赖后者） |
| `agent.subagent.trace.dir` | Option | null | trace JSONL 目录；null=`<project>/.wgenty-code/traces` |
| `agent.subagent.trace.context_char_limit` | usize | 2000 | 失败轮次上下文（assistant 文本+工具输出）char-boundary 截断阈值 |
| `agent.rlm.enabled` | bool | true | RLM 管道主开关 |
| `agent.rlm.delegate_tool` | bool | true | `delegate` 工具是否注册并可见 |
| `agent.rlm.auto_routing` | bool | true | `task` 工具自动路由复杂任务到 RLM 管道 |
| `agent.rlm.retry_enabled` | bool | true | RLM 子任务失败后是否触发增量 replan |
| `agent.rlm.max_replan_cycles` | usize | 2 | 最大 replan 循环次数（0=禁用反馈循环） |
| `agent.rlm.jaccard_threshold` | f64 | 0.8 | replan 替换提示词 Jaccard 去重阈值（0.0–1.0） |
| `prompt.developer_instructions` | Option | None | 用户自定义指令 |
| `prompt.model_instructions_file` | Option | None | 模型指令文件路径 |
| `prompt.collaboration_mode` | Option | None | 协作模式 |
| `prompt.debug_dump_reminder` | bool | false | 每轮把 user 消息的 `<system-reminder>` dump 到 `<project>/.wgenty-code/debug/reminders/`；也可用 env `WGENTY_DEBUG_REMINDER=1` |
| `integrations.guardian.enabled` | bool | true | 安全审查开关 |
| `integrations.guardian.llm_review` | bool | false | LLM 审查开关 |
| `integrations.guardian.auto_deny_critical` | bool | true | 自动拒绝 Critical |
| `integrations.sandbox.enabled` | bool | true | OS 沙箱总开关；false 时全模式 DegradeWithMark + bypass 标记 |
| `integrations.sandbox.defaults_by_mode` | map | {} | 按 mode 覆盖 SecurityLevel（`plan`/`normal`/`accept_edits`/`yolo` → `minimal`\|`standard`\|`high`\|`paranoid`） |
| `integrations.sandbox.fail_mode_by_mode` | map | {} | 按 mode 覆盖 FailMode（`hard_fail` \| `degrade_with_mark`） |
| `storage.memory.enabled` | bool | true | 记忆持久化开关 |
| `storage.memory.max_memories` | usize | 200 | 整理后保留上限 |
| `storage.memory.importance_threshold` | f32 | 0.6 | 高于此值的记忆不因年龄过期 |
| `storage.memory.age_threshold_hours` | u64 | 48 | 低价值记忆基础 TTL（小时） |
| `storage.memory.write_importance_threshold` | f32 | 0.6 | compact 抽取写入门槛 |
| `storage.memory.max_extract_per_compaction` | usize | 3 | 单次 compact 最多写入条数 |
| `storage.memory.recall_top_n` | usize | 3 | 每轮召回注入条数 |
| `storage.memory.recall_min_effective_importance` | f32 | 0.3 | 召回注入的 **effective importance** 最低门槛（低于此值的记忆不注入）。旧配置文件中的 `recall_similarity_threshold` 仍可通过 serde alias 向后兼容 |
| `storage.memory.exploration_epsilon` | f32 | 0.0 | 召回时以该概率用冷门候选替换最低排名条（0=关闭） |
| `storage.memory.staleness_check` | bool | true | consolidate 时检查记忆引用路径是否全部缺失 |
| `storage.memory.staleness_penalty` | f32 | 0.5 | 已标记 stale 的记忆 effective importance 乘数 |
| `storage.transcript.max_age_days` | u32 | 30 | 子代理记录保留天数 |

**环境变量优先级**: `DEEPSEEK_API_KEY` > `ANTHROPIC_API_KEY` > `DASHSCOPE_API_KEY`，`API_BASE_URL` 覆盖配置文件，`RUST_LOG` 控制日志级别

### `! <command>` — 直接执行 shell 命令

- 输入以 `!` 开头（首行）即分流到 daemon 执行：`!ls` 与 `! ls` 等价；裸 `!` 显示用法
  提示；非首行的 `!` 视为普通文本。
- 每条命令一个进程，输出**实时**显示在聊天区（TUI 与 Web 一致），命令不经过模型、
  不计入上下文与用量。
- 可随时中断：TUI 按 `ESC`，Web 点 `Stop`；中断显示 `^C`。
- 工作目录在命令之间传递：成功（退出 0）且结束时仍在会话工作根内 → 下一条命令从该
  目录开始；失败或被中断 → 目录不变；成功但离开工作根 → 重置为工作根并提示
  `Shell cwd was reset to …`。
- 不保留环境变量；Windows 下执行但始终从工作根开始。

### 多模型切换（`/model`）

在 `models.profiles` 里声明多个命名 profile，即可在 TUI 内用 `/model` 即时切换，下一轮请求生效，重启后保持选择。推荐用**卫星序列**命名（用户可自定义，名字不参与路由逻辑——路由只认 `tier`）：

```json
"models": {
  "main": { "name": "deepseek-v4-pro", "base_url": "https://api.deepseek.com" },
  "profiles": {
    "vanguard": { "name": "claude-sonnet-4-5", "display_name": "Vanguard",
                  "tier": "heavy",
                  "base_url": "https://api.anthropic.com", "provider": "anthropic",
                  "api_key": "sk-ant-…" },
    "horizon":  { "name": "deepseek-r1",       "display_name": "Horizon",
                  "tier": "heavy" },
    "scout":    { "name": "deepseek-chat",     "display_name": "Scout",
                  "tier": "light" }
  }
}
```

- `/model` → 弹出 picker，列出所有 profile（含 active 标记 `●`、tier 标签 `{tier:heavy}`），↑↓ 选择、Enter 确认、Esc 取消
- `/model <name>` → 直接切换到指定 profile（如 `/model vanguard`）
- 切换 = 把 profile 的完整 endpoint 复制进 `models.main`，子代理（`small_model_settings`）、fallback、规划路径**自动跟随**，无需额外配置
- 跨 provider（DeepSeek ↔ Anthropic）切换由每请求重建 `ApiClient` 天然支持

#### 自动模型路由（子代理）

子 agent 的模型选择支持**三档路由**（`light` / `medium` / `heavy`）。调用方通过 `task` 工具的参数声明意图：

- `model_tier`（可选）：`light` / `medium` / `heavy`，显式指定子代理档位。非法取值返回参数错误。
- `use_small_model` 已废弃：`true` 等价于 `model_tier: "light"`；`false` 不再升档，表示「未指定」。

未指定档位时的判定顺序（先命中先生效）：

1. **显式 `model_tier`（最高）**：路由总开关关闭时也生效
2. **路由关闭 / 会话厂商内没有任何 tier 模型**：用会话当前模型
3. **子代理类型默认**：`explore` → light，`root-cause` → medium，`plan` → heavy（`general-purpose` 与未知类型没有类型默认，直接进入下一步）。类型默认要求的档位不可用时**直接用会话当前模型**，不会落到打分
4. **判断密度打分**：分析任务 prompt 里的判断信号（方案取舍、接口/数据结构决定、验收条件、兼容性、安全边界、架构权衡）得出 0.0–1.0 分数；没有判断信号时只看结构信号（编号步骤、文件引用、依赖标记、长度，封顶 0.6）。低分→light、高分→heavy
5. **边界带**：分数落在 `[boundary_low, boundary_high]` 时，`llm_fallback=true` 则用 small 模型发一次极简分类调用以求更准，分类结果仍不明确或调用失败→用会话当前模型；`llm_fallback=false` 时直接用会话当前模型

补充规则：

- 类型默认可在 `settings.json` 的 `models.routing.type_tiers` 覆盖，例如 `{"explore": "medium"}`。
- 所选档位在当前厂商内没有模型时直接用会话当前模型，不跨厂商、不降档（显式 `heavy` 没有 heavy 就用会话当前模型，不会退到 medium）。
- `delegate`：规划与重规划在 heavy 可用时用 heavy；子任务按各自 `model_tier` 或打分执行，边界带直接用会话当前模型（不调分类器）；聚合用会话当前模型。

`tier` 字段（`light`/`medium`/`heavy`）声明每个 profile 在路由中的角色，**与 profile 名解耦**——路由器只认 tier，不认名字。`light` 缺省回退到 `models.small`，`medium`/`heavy` 回退到 `models.main`。

```json
"models": {
  "routing": {
    "enabled": true,           // 总开关（agent.rlm.auto_routing=false 也会关掉它；显式 model_tier 不受影响）
    "llm_fallback": true,      // 边界分数时是否调 LLM 兜底（仅 task 工具；delegate 子任务不调）
    "boundary_low": 0.3,       // < 此值 → light
    "boundary_high": 0.7,      // > 此值 → heavy
    "type_tiers": {            // 可选：按子代理类型覆盖默认档位
      "explore": "light",
      "root-cause": "medium",
      "plan": "heavy"
    }
  }
}
```

---

## 关键依赖

| 依赖 | 用途 |
|------|------|
| clap 4.5 | CLI 参数解析 |
| tokio 1.37 + futures 0.3 | 异步运行时 |
| reqwest 0.12 | HTTP 客户端（json+stream+rustls） |
| ratatui 0.29 + crossterm 0.28 | 终端 TUI |
| axum 0.7 + tower-http 0.5 | Daemon HTTP |
| serde + serde_json | 序列化 |
| tracing 0.1 + tracing-subscriber 0.3 | 日志 |
| fluent 0.16 + unic-langid 0.9 | 国际化 |
| rusqlite 0.31 | SQLite 应用存储（默认系统库，`bundled-sqlite` feature 切换内置编译） |
| walkdir 2.5 + globset 0.4 | 文件系统遍历 |
| regex 1.10 + nom 7.1 | 解析 |
| similar 2.5 | Diff 算法 |
| thiserror 1.0 + anyhow 1.0 | 错误处理 |
| lru 0.12 | 并发缓存 |
| config 0.14 + toml 0.8 + dirs 5.0 | 配置管理 |
| sha2 0.10 + jsonwebtoken 9.3 | 加密鉴权 |
| async-trait 0.1 | 异步 trait |
| uuid 1.8 + chrono 0.4 | UUID + 时间 |
| which 6.0 + notify 6.1 | 进程查找 + 文件系统监控 |
| http 1 + fs_extra 1.3 + image 0.25 | HTTP 类型 + 文件操作 + 图像处理 |
| textwrap 0.16 + tui-textarea 0.7 | TUI 文本排版 |
| tempfile 3.10 + mockall 0.12 | 测试工具(dev) |

---

## CI/CD

`.github/workflows/ci.yml` — push main/dev 或 PR 触发：

| Job | 命令 |
|-----|------|
| check | `cargo check --all-targets` |
| test | `cargo test --all` |
| fmt | `cargo fmt -- --check` |
| clippy | `cargo clippy --all-targets -- -D warnings` |
| build | `cargo build --release`（ubuntu/windows/macos 三平台） |

`.github/workflows/release.yml` — push `v*` tag 触发：三平台 Release 构建 + Docker 镜像

---

## 设计决策与已知限制

1. **子代理限制**: max_subagent_depth=1（默认禁用递归）, max_concurrent_subagents=5
2. **token_budget_k=0**: 无限，可设置累计 token 上限
3. **API key 运行时重新读取**: 每次调用从环境变量重新读取，支持切换不重启
4. **Prompts 分层可选（10+ 层）**: 各 include_xxx 开关控制，优雅降级
5. **Sandbox 多平台**: 统一 SandboxBackend trait，无内核支持降级 no-op
6. **技能按需加载**: 仅注入名称+描述到 Layer 7，完整内容由 agent 动态获取
7. **多 Provider API 路由**: 根据 base_url 自动检测，透明转换请求格式
8. **模型名**: 默认 `deepseek-v4-pro`，支持多 Provider（DeepSeek/Anthropic/DashScope）自动路由
9. **CI 中 binary_name**: release.yml 使用 `wgenty_code_rs`，与 Cargo.toml 的 `wgenty-code` 不一致（历史遗留）
10. **待补充文档**: `PERFORMANCE_BENCHMARKS.md`、`MIGRATION_GUIDE.md`、`src/README.md`、`docs/API.md` 在 CHANGELOG 中引用但尚未创建
11. **SQLite 系统库优先**: 默认链接系统 SQLite（macOS/Linux），避免 ~60s C 编译；Windows 和无系统库环境通过 `bundled-sqlite` feature 内置编译
12. **项目本地状态**: 记忆和会话按项目隔离（`<project_root>/.wgenty-code/`），全局记忆跨项目共享。压缩时 LLM 通过 `scope` 字段分类，缺失或未知默认 `project`（保守策略）。仅 project 记忆参与 TF-IDF 索引

## Context injection channels

静态指令走 **system cascade**（会话级缓存，不进每轮 user history）：

- `~/.wgenty-code/WGENTY.md` — 用户级全局指令（Layer 7）
- `~/.wgenty-code/rules/*.md` — 用户级规则（Layer 8，按文件名字母序）
- 项目根 `WGENTY.md` / `AGENTS.md` — Layer 9 / 10

每轮 user 消息上的 `<system-reminder>` **仅承载 hook 注入**（`UserPromptSubmit` → `InjectContext`）。无 hook 时不 prepend reminder。

调试：`prompt.debug_dump_reminder=true` 或 `WGENTY_DEBUG_REMINDER=1` 时，每轮 dump 到 `<project>/.wgenty-code/debug/reminders/`。

## 项目本地状态与记忆范围

wgenty-code 采用双源记忆架构，将记忆按物理存储位置分为 project 和 global 两个范围：

### 记忆范围

| 范围 | 存储位置 | 注入方式 | 典型内容 |
|------|---------|---------|---------|
| **project** | `<project_root>/.wgenty-code/memory/` | Layer 5b `<relevant_memories>`（启动召回 + 每轮 TF-IDF 召回） | 架构决策、文件路径、Bug 修复、项目约定 |
| **global** | `~/.wgenty-code/memory/` | Layer 5c `<global-memory>`（每轮全量注入，软上限 50 条） | 用户偏好、工作流习惯、跨项目洞察 |

- 压缩时 LLM 通过 JSON `scope` 字段（`project`/`global`）分类新记忆，缺失或未知默认 `project`
- 仅 project 记忆参与 TF-IDF 索引；global 记忆不按相关性过滤，每轮全量注入
- `MemoryManager::new(project_root)` 在 CWD 不可写时降级到全局目录

### 会话存储

- 新会话存储在 `<project_root>/.wgenty-code/sessions/`（项目级）
- 首次升级时，遗留会话通过一次性迁移将 `project_path` 标记为当前项目根目录
- 迁移通过 `~/.wgenty-code/.migrated-project-local` 标记文件保证幂等
- 命令历史保持全局存储（不变）

### CLI

```bash
wgenty-code memory status                 # 显示记忆总数（project + global 分别计数）
wgenty-code memory list --limit 20        # 按 effective importance 列出
wgenty-code memory list --min-importance 0.7
wgenty-code memory prune                  # 清理低价值/过期记忆（project + global）
wgenty-code memory dream                  # 整理 project 记忆（合并相似项）
```
