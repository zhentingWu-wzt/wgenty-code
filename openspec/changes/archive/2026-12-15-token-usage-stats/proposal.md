## Why

wgenty-code 目前只把 token 用量保存在 `TokenCounter` 的内存中，并通过 `TurnContext` 推给当前界面：进程退出后历史丢失，无法查看全局累计，也无法按厂商、模型或 session 回看历史消耗。用户需要一套持久化的 token 消耗统计能力，既能查看单个会话的用量，也能查看跨会话/全局用量，并按厂商、模型、session 维度分析，以评估真实成本与优化提示词/上下文开销。

## What Changes

- 在 wgenty-code 内新增持久化 LLM 调用用量账本：每次产生 usage 的模型调用写入一条记录，包含 session、agent/用途、厂商、模型、输入/缓存读取/缓存写入/输出 token、估算费用、时间与项目路径等归因信息；不保存提示词或响应正文，也不保存密钥。
- 建立全局与 session 级别的聚合查询能力：支持按厂商（provider）、模型、session 维度分组，支持时间范围过滤与跨项目/全局汇总。
- 引入定价解析：内置一份源自 LiteLLM `model_prices_and_context_window.json` 的压缩定价快照（保留 MIT 声明），按厂商+模型匹配；`settings.models` 中 endpoint 的 `pricing` 配置优先覆盖内置价格；无法定价时费用为空而不是 0，token 计数仍完整展示。
- 新增查询与展示入口：
  - CLI `usage` 子命令：支持全局汇总、指定 session、按 provider/model/session 分组、时间范围与 `--json`。
  - daemon 受保护 HTTP API：提供用量汇总/会话用量查询，供 Web UI、TUI 与外部脚本使用。
  - Web UI：新增全局用量统计页（按厂商/模型/session 展示）与会话级用量展示。
  - TUI：展示当前会话累计 token 与估算费用（复用 daemon 用量数据或本地账本），保留既有 per-turn 与 cache 展示。
- 为各 `ApiClient` 调用方补齐用量归因上下文（session、子代理/用途等），确保主循环、subagent、compaction、memory、RLM 等调用都能记入账本；无法归因的调用仍记录为未归属，不丢弃用量。

### 非目标

- 不做 Claude Code 等外部 agent 的跨 agent 对比，也不改造/fork LiteLLM gateway 或在本次接入 LiteLLM 代理；跨 agent 对比继续作为独立实验由现成 LiteLLM gateway 承担。
- 不做预算强制、限额拦截或告警（TokenCounter 无预算上限的现状不变）。
- 不保存提示词、消息或响应正文，不做云端同步、多用户/团队账本。
- 不做历史会话的回溯补录（本次变更上线后只统计新的 LLM 调用）；不做 LiteLLM spend log 导入/导出。
- 不改动现有 per-turn 展示与 cache 命中统计的既有语义。

## Capabilities

### New Capabilities

- `token-usage-ledger`: 持久化记录每次 LLM 调用的 token 用量、归因维度（session/agent/厂商/模型）与估算费用；提供定价解析（内置 LiteLLM 快照 + 配置覆盖）、全局与 session 聚合查询及数据保留/健壮性要求。
- `token-usage-reporting`: 通过 CLI、daemon HTTP API、Web UI 与 TUI 暴露用量统计；覆盖全局与 session 视野、厂商/模型/session 维度筛选与展示、鉴权与降级行为。

### Modified Capabilities

（无。现有 `per-turn-token-display`、`prompt-cache-economy` 等规格的行为保持不变。）

## Impact

- 新增/修改代码：`src/api/`（用量记录钩子与调用上下文）、`src/config/`（定价解析与内置快照资源）、新增 usage ledger 模块与 SQLite 存储（默认位于 wgenty 全局数据目录 `usage.db`，遵循现有 `WGENTY_HOME`/home 路径解析）、`src/daemon/`（用量查询路由与会话/运行事件关联）、`src/cli/`（`usage` 子命令）、`src/tui/`（会话累计展示）、`web/src/`（统计页与会话用量组件）。
- 依赖与资源：使用现有 `rusqlite`；新增内置定价快照资源文件及其 MIT 许可声明，不引入 Python/LiteLLM 运行时依赖。
- 兼容性：现有 API、会话文件、配置与展示行为保持兼容；旧记录/无定价/无 usage 响应等场景需平稳降级。
- 数据与隐私：账本只包含 token 数、成本与元数据（模型、厂商、session、用途、时间、项目路径），不包含对话内容与凭证。
