# Spec Delta

## Purpose

让 hook 能向外部系统发 HTTP（出站 webhook），URL 与密钥通过间接引用配置，支持 HMAC 签名；同时让 CC 格式 hook 的 `env` 字段生效。

## ADDED Requirements

### Requirement: HookAction::Webhook sends an HTTP request

`HookAction::Webhook { url_ref, secret_ref?, method (POST default), timeout_secs }` SHALL, when the hook fires, send an HTTP request to the URL resolved from `url_ref`, with body equal to a JSON projection of `HookContext` (`event / session_id / tool_name / tool_input (截断 4KB) / tool_result (截断 4KB) / working_directory / variables / timestamp`). Timeout SHALL follow `timeout_secs` (default 10) and the agent turn SHALL NOT be blocked beyond it.

#### Scenario: Stop hook sends webhook

- **WHEN** a `Stop` hook is configured as `Webhook { url_ref: "env:WGENTY_STOP_URL" }` and a turn ends
- **THEN** a POST is sent to that URL with `event == "Stop"` and `variables.stop_reason` in the body

### Requirement: Webhook references resolve indirectly and never fail the turn

`url_ref` / `secret_ref` SHALL have the form `env:NAME` or `file:<name>` (resolved to `~/.wgenty-code/secrets/<name>`, file mode 0600). Unresolvable refs SHALL record the hook outcome as failed with a reason and SHALL NOT interrupt the agent turn.

#### Scenario: Unresolved reference is non-fatal

- **WHEN** `url_ref: "env:MISSING"` and the variable is unset
- **THEN** the hook outcome records `reason: "url_ref unresolved"`
- **AND** the agent turn continues normally

### Requirement: Webhook requests are signed when a secret is configured

When `secret_ref` resolves, the request SHALL carry `X-Wgenty-Signature: sha256=<hex>` computed as HMAC-SHA256 over the raw body with the resolved secret.

#### Scenario: Signature header verifies

- **WHEN** `secret_ref` is configured
- **THEN** the request carries `X-Wgenty-Signature: sha256=<hex>`
- **AND** the receiver verifies it with the same secret over the raw body

### Requirement: Command hooks receive env

`HookAction::Command` SHALL 携带可选 `env: HashMap<String, String>`，执行时 SHALL 把这些变量注入子进程环境（不覆盖 daemon 自身的 `PATH` 除非显式给出）。CC 格式适配器 SHALL 把 `hook_item.env` 透传到 `HookAction::Command.env`，不再丢弃。

#### Scenario: CC 格式 env 生效

- **WHEN** CC 格式 hook 配置 `"env": {"FOO": "bar"}` 且命令为 `echo $FOO`
- **THEN** hook 输出含 `bar`

#### Scenario: 无 env 行为不变

- **WHEN** hook 未配置 `env`
- **THEN** 子进程环境与改动前一致
