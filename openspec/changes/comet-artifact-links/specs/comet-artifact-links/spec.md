# comet-artifact-links Specification

## Purpose

在 Web 端展示 Comet change 的产物清单（proposal/design/specs/tasks/plan/report/handoff），点击复用既有文件预览管线直接打开，消除"查看产物要去文件系统翻"的断点。

## ADDED Requirements

### Requirement: Change artifacts listing endpoint

daemon SHALL 提供 `GET /api/v1/changes/artifacts?root=<projectRoot>`：以 `root` 参数（MUST 通过既有项目根边界校验，非法越界返回 403）为枚举范围，列出 Comet change 目录（`openspec/changes/` 活跃目录与 `openspec/changes/archive/` 归档目录）及关联产物目录（`docs/superpowers/specs/`、`docs/superpowers/plans/`、`docs/superpowers/reports/` 中与 change 名匹配的文件），返回按 change 分组的产物数组，每个条目 MUST 含相对路径、类型标签（proposal/design/specs/tasks/plan/report/handoff/other）。清单范围是**主项目根**（Comet change 不存在于会话 worktree——明确的 Non-Goal）；枚举 MUST 跳过符号链接条目（与 `/fs/entries` 同策略），不泄漏边界外文件名。

#### Scenario: Active change with full artifacts
- **WHEN** 项目存在活跃 change 含 proposal/design/tasks/specs 与对应 Design Doc、验证报告
- **THEN** 清单按 change 分组返回全部产物条目，类型标签正确

#### Scenario: Archived changes included
- **WHEN** `openspec/changes/archive/` 存在已归档 change
- **THEN** 归档 change 及其产物 SHALL 出现在清单中（归档标记区分于活跃）

#### Scenario: No comet artifacts
- **WHEN** 项目无任何 Comet change 目录
- **THEN** 返回 200 与空清单

#### Scenario: Path boundary respected
- **WHEN** 请求的 `root` 越出已注册项目边界，或枚举目录内存在指向边界外的符号链接
- **THEN** 越界 root 请求返回 403；符号链接条目 SHALL 被跳过，不泄漏边界外文件名

### Requirement: Web artifacts panel opens artifacts in preview

Web 端 SHALL 提供"Changes & Artifacts"面板区块：消费清单端点按 change 分组展示产物条目（类型标签 + 文件名），点击产物 SHALL 复用既有 `/fs/file` 读取与 PreviewPanel 渲染管线打开（Markdown 文件 MUST 以 Markdown 渲染）。面板 SHALL 标示活跃与归档分组。

#### Scenario: Click design doc opens preview
- **WHEN** 用户点击某活跃 change 的 design.md 条目
- **THEN** PreviewPanel 以 Markdown 渲染该文件内容

#### Scenario: Click verification report
- **WHEN** 用户点击归档 change 的验证报告条目
- **THEN** 报告内容 SHALL 在预览面板打开

#### Scenario: Empty state
- **WHEN** 清单为空
- **THEN** 面板显示空态提示（无 Comet 产物）
