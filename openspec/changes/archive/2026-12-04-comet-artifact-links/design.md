---
comet_change: comet-artifact-links
role: technical-design
canonical_spec: openspec
status: final
---

# Design: comet-artifact-links

## Context

`workspace-file-preview` 已提供 `/fs/entries`、`/fs/file`（项目根边界 + PreviewPanel 渲染管线）。Comet 产物为项目内确定性路径文件（`openspec/changes/<name>/`、`openspec/changes/archive/<date>-<name>/`、`docs/superpowers/{specs,plans,reports}/<匹配 change 名的文件>`）。缺"清单枚举 + 入口面板"。

## Goals / Non-Goals

**Goals:** 一个清单端点 + 一个 Web 面板区块，点击复用既有预览。

**Non-Goals:** 不做产物内容搜索；不做实时 watch（打开时刷新）；不做 TUI 端；不解析产物内容做结构化展示（Markdown 交给 PreviewPanel）。

## Decisions

### D1: 清单端点在 handler 层做纯文件枚举

`GET /api/v1/changes/artifacts?root=<projectRoot>`：以调用方传入的主项目根（经 `ensure_within_roots` 边界校验）为范围，扫描固定目录规则：
- 活跃：`openspec/changes/<name>/`（排除 `archive`），产物 = 该目录下 `proposal.md`、`design.md`、`tasks.md`、`specs/**/*.md`、`.comet/handoff/*`、`verification-report.md`
- 归档：`openspec/changes/archive/<date>-<name>/` 同规则
- 关联文档：`docs/superpowers/specs/*<name>*.md`、`docs/superpowers/plans/*<name>*.md`、`docs/superpowers/reports/*<name>*.md`（模糊匹配 change 名）

类型标签由路径推导（proposal/design/tasks/specs/plan/report/handoff/other）。不做 schema 解析、不做 YAML frontmatter 读取——纯文件系统枚举，快且稳。

备选（否决）：解析 `.comet.yaml` 补充元数据（status/verify_result）——第一版不做，清单文件名已足够导航；后续可加。

### D2: 复用 `/fs/file` 读取，不新增内容端点

面板点击产物 → 前端拿条目相对路径 → 既有 client 的 fs file 方法 → PreviewPanel。Markdown 后缀走既有 Markdown 渲染分支。零新读取端点。

### D3: 面板入口 = FilesPanel 内新 tab "Changes"

FilesPanel 已有文件树 tab 结构，加一个 "Changes" tab 消费清单端点；不新增顶层路由。归档 change 折叠分组（默认收起，活跃默认展开）。

### D4: change 名匹配规则

关联文档用 `contains(change_name)` 匹配（如 `2026-12-04-tool-run-grouping-design.md` 含 `tool-run-grouping`）。误匹配可能（名相近的 change）——可接受，展示层用户自行辨认；精确解析 frontmatter 的 `comet_change` 字段留后续增强。

## Risks / Trade-offs

- [目录约定耦合（Comet 改目录结构需同步）] → 枚举规则集中一个模块 + 注释声明耦合点。
- [大项目归档多，清单大] → 归档组默认折叠 + 分页/上限（每 change 条目数天然少，风险低）。
- [contains 误匹配] → 展示层可辨认；后续 frontmatter 精确化。

## Testing Strategy

- handler 单测：临时目录构造活跃/归档/关联文档/空项目场景清单断言；符号链接跳过。
- Web vitest：面板渲染分组、点击触发 fs 读取（mock client）、空态。
- 手动：daemon + web 起来后点开本仓库真实产物。
