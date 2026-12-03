---
comet_change: subagent-result-delivery-hardening
role: technical-design
canonical_spec: openspec
status: final
archived-with: 2026-12-03-subagent-result-delivery-hardening
status: final
---

# Design: subagent-result-delivery-hardening

## Context

见 `proposal.md - Why`。本 change 是**收编型 change**：代码已存在于工作区（前序 subagent-result-delivery-timing 工作的延续），本 change 的任务不是新设计，而是归因、补齐文档/测试、验证并提交。

## Goals / Non-Goals

**Goals:**
- 把工作区已有的实现改动完整归因、验证（`cargo test`）、提交。
- 补齐 README 配置表与 settings 模板同步（timeout 3h 等）。
- 处理 `tool-call-natural-language` 归档目录删除的收尾提交。

**Non-Goals:**
- 不做新的功能设计（实现已存在，按既有实现收口）。
- 不处理 `subagent-streaming-visibility`（独立 change，未开始）。
- 不动 `lets-talk-contact-sheet.png`（非代码资产，不纳入本 change 提交）。

## Decisions

### D1: 收编而非重做

dirty-worktree 协议「已实现但 tasks.md 未勾选」模式：先跑全量测试验证代码事实，通过后补文档与勾选，不重写既有实现。

### D2: 提交粒度按主题分批

按 diff 主题分 3 个提交：① subagent 投递/健康/transcript 链路；② session_manager + fd_limits + Cargo 装配；③ README/归档目录收尾。保持每个提交可独立 review。

### D3: 前序 change 的归档关系

`subagent-result-delivery-timing` 已 6/6 完成未归档。本 change 验证通过后，归档时机由用户在 verify/archive 阶段决策（两个 change 可依次归档）。

## Risks / Trade-offs

- [归因误差：diff 主题混杂] → D2 分批提交时逐 hunk 检查；不确定的 hunk 单独列出询问。
- [实现与已归档 tool-call-natural-language 的目录删除冲突] → 删除属于归档收尾，直接随本 change 提交，不影响主 spec。

## Migration Plan

验证（cargo test + web build）→ 分批提交 → 用户确认 → 进入 verify。

## Open Questions

- `subagent-result-delivery-timing` 是否随本 change 一并归档，或独立归档——verify 阶段用户决策。
