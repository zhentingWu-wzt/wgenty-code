# Tasks

## 1. 出站 HookAction::Webhook 与 env 透传

- [ ] 1.1 `src/runtime/hooks/types.rs`：`HookAction::Webhook { url_ref, secret_ref: Option<String>, #[serde(default = "POST")] method, #[serde(default = "10")] timeout_secs }`；`HookAction::Command` 新增 `#[serde(default)] env: HashMap<String,String>`。所有构造 `HookAction::Command` 的位置补 `env`（`cc_adapter.rs`、`hooks/mod.rs` settings 解析、测试）。验证：`cargo check`；现有 hooks 测试通过。
- [ ] 1.2 `cc_adapter.rs:68` 透传 `hook_item.env.unwrap_or_default()`；`hooks/mod.rs::run_shell_command` 构造子进程时 `.envs(env)`（不触碰 `PATH` 除非 env 显式给出）。验证：单测——CC 格式 `env: {FOO: bar}` + 命令 `echo $FOO` 输出含 `bar`；无 env 时输出与改动前一致。
- [ ] 1.3 `hooks/mod.rs::execute_action` 新增 `Webhook` 分支：`fn resolve_ref(ref) -> Option<String>`（`env:`/`file:`）、全局 `OnceLock<reqwest::Client>`、body = `HookContext` 投影 JSON（`tool_input`/`tool_result` 截断 4KB）、`X-Wgenty-Signature` HMAC-SHA256 hex、`tokio::time::timeout`；失败 → `HookOutcome { reason: Some("webhook: ..."), continue_execution: true }`。验证：单测（本地 `tokio::net::TcpListener` 假接收端）——Stop hook 触发后接收端收到 body 含 `event == "Stop"`；配置 secret 后签名可被接收端用同 secret 验证；`url_ref` 解析失败时 outcome 含 reason 且 `continue_execution == true`。

## 2. When::Event 与 prompt 注入

- [ ] 2.1 `automations/model.rs`：`When::Event { source: WebhookSource, on: Vec<String>, repo: Option<String>, branch: Option<String>, secret_path: String, signing_secret_ref: Option<String> }`；`validate_when` 对 Event 校验 `source/on` 非空、`repo` 支持 `org/*`；创建 handler 在 `when == Event` 且 `secret_path` 为空时生成 32 字节 base64url。验证：单测——生成的 `secret_path` 长度 ≥43 且 URL-safe；`repo = "acme/*"` 校验通过。
- [ ] 2.2 `automations/scheduler.rs`：tick 跳过 `When::Event`。验证：单测——enabled 的 Event automation 在多次 tick 后无 run。
- [ ] 2.3 `automations/runner.rs`：`execute_run` 增加可选 `envelope: Option<&EventEnvelope>`；有 envelope 时 prompt = `build_event_prompt(envelope, automation.prompt)`（固定模板 + `<system-reminder>` 标注 + title 截断 120）；`flags` 含 `event`；run 记录 `note` 含 `kind/repo`。验证：单测——生成的 prompt 第一行形如 `[event github push repo=acme/web branch=main actor=alice url=...]`，含 system-reminder 行，不含 envelope 的 `body` 字段。

## 3. 入站路由、验签、allowlist、审计

- [ ] 3.1 新增 `src/daemon/webhooks/{mod,envelope,allowlist,verify,inbox,route}.rs`：`EventEnvelope` 与 `normalize_github`（`X-GitHub-Event` + payload → `push / pull_request.opened|merged / check_run.failed / workflow_run.completed`，其余 `github.<event>`）、`normalize_generic`；`verify_signature(raw_body, header, secret) -> bool`（`sha256=` 前缀 + 常量时间比较）；`check_allowlist(source, envelope, settings, is_loopback) -> Result<(), Reject>`；`InboxStore`（`inbox.jsonl` 追加 + 7 天内存 body）；`handle_webhook` 编排（限流 → 查 automation → 验签 → normalize → allowlist → filter → `execute_run` → 202 `{ run_ids }`）。验证：单测——验签正确/错误/缺头；GitHub push 规范化；generic 最小字段；allowlist actor 拒绝；非 loopback 无 repo allowlist 拒绝。
- [ ] 3.2 `routes.rs`：`create_routers` 返回三元组，webhook 路由 `POST /api/v1/hooks/:source/:secret_path` 独立注册，`enabled != true` → 404；body limit 64KB（`DefaultBodyLimit::max` 局部）；限流每 `source+ip` 每分钟 60；受保护路由新增 `GET /api/v1/webhooks/inbox?limit=` 与 `GET /api/v1/webhooks/inbox/:id/body`。`daemon/mod.rs` merge 三组。验证：`daemon/handlers/tests.rs`——未启用 404；启用后正确路径 202 且 run 产生；错误路径 404；签名错 401；超 64KB 413；无 token 访问 inbox 401。
- [ ] 3.3 `config`：`integrations.webhooks { enabled: bool=false, allow_actors: Vec<String>, allow_repos: Vec<String>, rate_limit_per_minute: u32=60 }`；`--host` 非 loopback 且 `allow_repos` 为空时启动 `tracing::warn!`。`settings.json.example` 补注释。验证：配置单测默认值；集成——`0.0.0.0` 启动日志含警告。

## 4. CLI 与 Web

- [ ] 4.1 `automation_admin.rs`：`create --when event --source github|generic --on <kinds,逗号分隔> [--repo] [--branch] [--signing-secret-ref env:NAME|file:name]`；输出含 `secret_path` 与完整 webhook URL（`http://<host>:<port>/api/v1/hooks/<source>/<secret_path>`）。新增 `src/cli/webhook_admin.rs`：`webhook rotate <automation_id|name>`（生成新 `secret_path`；若 `signing_secret_ref` 为 `file:` 则同时生成新 secret 写 0600；输出新 URL）。验证：`cargo check`；`automation create --when event ...` 输出含 URL；`rotate` 后旧路径 404（集成）。
- [ ] 4.2 Web：`features/automations/` 表单支持 `when: event`（source/on/repo/branch/signing）；详情显示 webhook URL（可复制）与 Rotate 按钮；新增 `features/webhooks/InboxPanel.tsx`（审计列表 + 查看 body）。`api/client.ts` 新增 inbox 端点与 rotate。验证：vitest——创建事件 automation 后表单显示 URL；Rotate 调用 API 并刷新；Inbox 列表渲染记录。

## 5. 集成验证

- [ ] 5.1 端到端：启用 webhooks → `automation create --when event --source github --on push --repo acme/* --signing-secret-ref env:WHSEC` → `resume` → 用 `curl` 向 URL 发 `X-GitHub-Event: push` + 正确签名 + payload（`repository.full_name=acme/web`）→ 202 → run 产生、session 首条消息含 `[event github push ...]` 与 system-reminder → 错误签名 401 → `other/web` 仓库 202 但 `matched: 0` → inbox 有记录。验证：脚本输出每步断言。
- [ ] 5.2 出站：配置 `Stop` hook `Webhook { url_ref: env:WGENTY_STOP_URL, secret_ref: env:WGENTY_STOP_SECRET }` → 本地假接收端 → 发起一个 turn → 接收端收到 body 含 `stop_reason` 且签名可验证；`url_ref` 指向未设置变量时 turn 正常结束。验证：测试输出。
- [ ] 5.3 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test -p wgenty_code hooks` / `webhooks` / `automations` 全绿；`cargo test --all` 全绿；`cd web && npm test` 全绿。`openspec validate automation-event-triggers --strict` 通过。验证：命令零 error。
- [ ] 5.4 `docs/API.md` 新增 webhook 路由与 inbox 端点；新 `docs/WEBHOOKS.md`：启用步骤、URL 即密码、签名配置、rotate、非 loopback 风险、GitHub/GitLab 配置示例；`CHANGELOG.md` 新增 `feat(hooks): HookAction::Webhook with HMAC signing, env passthrough for command hooks` 与 `feat(daemon): inbound webhook triggers for event automations`。
