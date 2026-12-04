## Why

Comet/Comet 流程产生大量有价值的产物文件（change 的 proposal/design/tasks/specs、Design Doc、实施计划、验证报告、brainstorm-summary、handoff），但 Web 端没有任何入口能看到它们——用户想查看"这次 change 的设计文档/验证报告"时只能在文件系统里翻。已有 `workspace-file-preview` capability（daemon `/fs/entries`、`/fs/file` 带项目路径边界 + Web FilesPanel/PreviewPanel）可直接承载文件读取与预览，缺的只是"change 产物清单"入口与打开链接。

## What Changes

- daemon 新端点 `GET /api/v1/changes/artifacts?session_id=<id>`（复用既有项目根路径边界）：枚举当前项目下所有 Comet change（活跃 + 归档目录）及其产物文件清单（路径、类型标签 proposal/design/specs/tasks/plan/report/handoff、存在性）。
- Web 新增"Changes & Artifacts"侧栏区块（或 FilesPanel 内 tab）：按 change 分组展示产物清单；点击产物 → 复用既有 `/fs/file` 读取 + PreviewPanel 渲染（Markdown 渲染 design/report 等）。
- TUI 不在本 change 范围（终端打开文件是用户既有工作流）。

## Capabilities

### New Capabilities
- `comet-artifact-links`: Comet change 产物清单枚举端点 + Web 产物面板与点击预览（复用 workspace-file-preview 的读取与渲染管线）。

### Modified Capabilities
- `workspace-file-preview`: 无验收场景变化（复用既有读取端点与边界约束，不修改其行为）。

## Impact

- `src/daemon/handlers/`（新清单端点，约 1 个函数）+ 路由注册。
- `web/src/api/client.ts`（client 方法）+ 新面板组件（复用 PreviewPanel）+ FilesPanel 集成。
- 产物路径规则与 Comet 目录结构耦合（`openspec/changes/`、`archive/`、`docs/superpowers/{specs,plans,reports}/`）——Comet 目录约定变化时需同步（注释声明耦合点）。
