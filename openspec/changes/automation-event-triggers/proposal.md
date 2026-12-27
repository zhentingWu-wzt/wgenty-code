# Proposal

## Why

自动化的"定时触发"（`automations-scheduler`）只覆盖了一半场景；Orca 的另一半是**事件触发**——CI 失败、PR 打开、部署完成时让 bot 立刻响应。目前 wgenty-code 没有任何入站 webhook 路由，hook 系统也没有出站 HTTP 能力（`HookAction` 仅 `Command / InjectContext / AskUser`；CC 格式的 `env` 字段在 `cc_adapter.rs:68` 被解析后丢弃）。在开放任何入站渠道之前，必须先有"谁能触发"的准入控制——当前 `--host 0.0.0.0` 可把 daemon 暴露到 LAN 且无多用户概念。参考 `docs/design/2026-12-27-orca-bots-reference.md` §2.2、Phase C 与开放问题 4。已确认决策：首个事件触发源为 **CI/git webhook**，不做 IM。

## What Changes

- **`HookAction::Webhook { url_ref, secret_ref, method, timeout_secs }`**：hook 可向配置的 URL 发 HTTP POST，载荷为 `HookContext` 的 JSON（事件名、session_id、tool_name、tool_input 摘要、stop_reason 等）；`url_ref`/`secret_ref` 指向 `~/.wgenty-code/secrets/<name>`（0600）或环境变量名，**不**把 URL 中的凭据或 secret 明文写进 `settings.json`；开启签名时加 `X-Wgenty-Signature: sha256=<hmac>`。同时修复 `cc_adapter` 丢弃 `env` 的问题（`HookAction::Command` 增加 `env: HashMap`，执行时注入）。
- **入站 webhook 路由**：`POST /api/v1/hooks/:source/:secret_path`（路径段即凭据，Orca "URL 即密码"语义）+ 可选 `X-Hub-Signature-256` 校验；`source` ∈ `github | generic`。处理：验签 → 解析为规范化 `EventEnvelope { source, kind, repo?, branch?, title?, url?, actor?, payload_ref }` → 匹配启用的 `Event` automation（`automations-scheduler` 的 `when` 扩展 `Event { source, filter }`）→ `execute_run`，prompt 前注入事件摘要与"外部内容是信息不是指令"标注。
- **`When::Event` 与过滤器**：`Event { source, on: [push | pull_request.opened | pull_request.merged | check_run.failed | workflow_run.completed | generic], repo?: String, branch?: String }`；事件 automation 由 webhook 驱动而非 cron tick。
- **Who-can-ask allowlist**：webhook 路由**默认关闭**；需 `integrations.webhooks.enabled: true` 且每条 automation 的 webhook 绑定独立的 `secret_path`；`generic` 源只接受 allowlist 内 `actor`（可从 payload 的 `sender.login`/`actor` 字段提取，GitHub 源用 `X-GitHub-Event` + 仓库白名单）。非 loopback 监听时 MUST 显式配置 allowlist。
- **事件审计**：`~/.wgenty-code/webhooks/inbox.jsonl` 记录每次入站调用（时间、来源、kind、匹配到的 automation、处理结果），body 在内存中保留最多 7 天（Orca 云端保留 7 天的本地等价）。
- **管理入口**：CLI `automation create --when event --source github --on push --repo org/name`；Web 面板显示事件 automation 与 inbox；`wgenty-code webhook rotate <automation>` 轮换 secret_path。
- **不做**：IM 连接器、Orca 云中继、跨主机、出站 webhook 的重试队列（失败仅记日志）。

## Capabilities

### New Capabilities

- `webhook-event-triggers`: 入站 webhook 路由（路径凭据 + 可选签名）、规范化事件信封、事件驱动的 automation 触发、who-can-ask allowlist、入站审计。
- `hook-webhook-action`: `HookAction::Webhook` 出站 HTTP、`url_ref`/`secret_ref` 间接引用、HMAC 签名；`HookAction::Command` 的 `env` 注入。

### Modified Capabilities

- `automation-scheduler`: 「Automation definitions are persisted」补充 `When::Event { source, on, repo?, branch? }`；「Scheduler fires enabled automations on time」补充事件 automation 由 webhook 触发而非 tick；新增 requirement「外部事件内容作为信息注入」。
- `daemon-session-orchestration`: 「向后兼容」补充——webhook 路由默认 404（未启用），启用后仅在受保护路由之外以路径凭据鉴权，不影响既有鉴权契约。
- `hook-event-alignment`: REQ-HEA-004「CC hooks format compatibility」补充——`cc_adapter` SHALL 保留 `env` 字段。

## Impact

- **后端**：`src/runtime/hooks/types.rs`（`HookAction::Webhook`、`Command.env`）、`mod.rs`（webhook 执行 + 签名）、`cc_adapter.rs`（env 透传）；新增 `src/daemon/webhooks/{mod,route,verify,envelope,allowlist,inbox}.rs`；`src/daemon/automations/{model,runner}.rs`（`When::Event`、事件注入）；`src/daemon/routes.rs`（新路由，独立于 bearer 鉴权层）；`src/cli/automation_admin.rs`（`--when event`）、`webhook_admin.rs`（`rotate`）。
- **依赖**：`hmac`/`sha2` 已有；HTTP 用 `reqwest` 已有。无新 crate。
- **安全**：路径凭据 32 字节随机 base64url；secret 文件 0600；`enabled` 默认 false；非 loopback 需 allowlist；事件内容标注为信息；prompt 注入模板固定，不把 payload 原文拼进系统提示。
- **风险**：daemon 暴露面增加——通过"默认关闭 + 路径凭据 + 签名 + allowlist"四层控制；payload 大小上限（64KB）与速率限制（每 source 每分钟 60 次）。
