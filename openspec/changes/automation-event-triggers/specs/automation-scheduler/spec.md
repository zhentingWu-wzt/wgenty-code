# Spec Delta

## Purpose

事件触发的自动化：`When::Event` 定义、由入站 webhook 驱动、外部内容以摘要注入 prompt。

## ADDED Requirements

### Requirement: Event automations are defined with a system-generated secret path

`Automation.when` SHALL 支持 `Event { source, on: [kinds], repo?, branch?, secret_path, signing_secret_ref? }`。`Event` automation 的 `secret_path` SHALL 在创建时由系统生成（≥32 字节熵），不接受调用方指定；记录中 SHALL NOT 含 signing secret 明文（仅 `signing_secret_ref`）。与 Cron automation 一样，新建的 `Event` automation SHALL 默认 `enabled: false`。

#### Scenario: 事件 automation 创建时生成 secret_path

- **WHEN** 创建 `when: Event { source: github, on: [push], repo: "acme/web" }`
- **THEN** 记录含系统生成的 `secret_path`
- **AND** `settings.json` 与 `automations.json` 中不含 signing secret 明文（仅 `signing_secret_ref`）

#### Scenario: 事件 automation 默认关闭

- **WHEN** 创建 `when: Event` 未指定 `enabled`
- **THEN** 记录 `enabled == false`，入站 webhook 不为其触发

### Requirement: Event automations are triggered only by matching webhooks

`Event` automation SHALL NOT 由调度器 tick 触发，仅由匹配的入站 webhook 触发；匹配规则见 `webhook-event-triggers`。

#### Scenario: 事件 automation 不被 tick 触发

- **WHEN** 一条 `Event` automation 处于 enabled 且调度器多次 tick
- **THEN** 调度器 SHALL NOT 为其创建 run

### Requirement: External content is injected as information

事件触发的 run SHALL 使用固定 prompt 模板：事件摘要行 + `<system-reminder>` 外部内容标注 + automation prompt；payload 原文 SHALL NOT 进入 prompt。

#### Scenario: 事件 run 的 prompt 结构

- **WHEN** webhook 触发一条事件 automation
- **THEN** run 的首条用户消息以 `[event <source> <kind> repo=<repo> ...]` 摘要行开头
- **AND** 紧随 system-reminder 标注，再接 automation prompt
- **AND** 不含 payload 的 `body` 原文
