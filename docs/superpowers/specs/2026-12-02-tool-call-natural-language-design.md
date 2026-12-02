---
comet_change: tool-call-natural-language
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-02-tool-call-natural-language
status: final
---

# Design: 工具调用自然语言描述

> Canonical spec：`openspec/changes/tool-call-natural-language/specs/tool-call-display-language/spec.md`
> 动机与范围见 `openspec/changes/tool-call-natural-language/proposal.md`、`design.md`（本文是其实现层细化，二者结论一致）。

## 架构

每次工具调用在渲染层（而非执行层）被描述为一句自然语言。两个前端各自持有一个**确定性的纯函数**，输入 `(tool_name, args, running, lang)`，输出本地化句子。描述在渲染时实时计算，不落盘、不进协议。

```
工具事件 ─► 渲染层 ─► describe(name, args, running) ─► 模板{lang} + 提取的关键参数 ─► 句子
                         │
                         ├─ 参数提取：复用现有 tool_label / arg-priority
                         ├─ 截断：句子层 60 字符（Unicode 安全）
                         ├─ 聚合：apply_patch 按 marker 数出文件数
                         └─ 降级：未知工具 → 通用模板
```

## 组件

### TUI（Rust）

- `tool_description(name: &str, args: &serde_json::Value, running: bool) -> String`
  位于 `src/tui/util.rs`（与 `tool_label` 同文件）。`tool_label` 保留为参数提取器被内部复用，避免两份映射漂移。
- 模板：追加到 `locales/en.ftl` / `locales/zh.ftl`，key 形如 `tool-desc-file-read`、`tool-desc-file-read-running`。经 `LocaleLoader` 解析（沿用其 placeholder 归一化 `{ $x }`→`{x}` 与字符串替换语义）。
- 语言：`tool_desc_lang()` 读 `WGENTY_LANG`（`zh*`→Chinese，默认 English），`OnceLock` 缓存两个 locale 的 `tool-desc-*` 子集。
- 渲染点：`src/tui/components/chat.rs` 折叠工具分支，header 行用 `tool_description` 替换现有 `verb + ": " + label`。spinner、`[RLM]`/`[BG]` mode tag、routing reason、diff 渲染保持不变。

### Web（TypeScript）

- `describeTool(name, args, running, lang)` 位于新文件 `web/src/features/chat/toolDescribe.ts`。
- 模板：`{ en: {...}, zh: {...} }` 字典，key 与 ftl 完全一致（1:1）。
- 语言：`detectLang()` = `localStorage["wgenty-lang"]` → `navigator.language.startsWith("zh") ? "zh" : "en"`。
- 渲染点：`ToolCallCard`（completed）与 `RunningToolCard`（running）的 summary 行用 `describeTool` 替换 `argSummary`（后者删除）。展开区完整参数/结果展示不变。

## 关键技术决策

- **D1 纯函数 + 模板数据化**：句子生成不依赖 LLM、不产生副作用；模板是数据而非代码分支，可测试、可扩展。
- **D2 running/completed 用独立模板变体**：中文进行时与英文 `-ing` 语法不同，不能用字符串拼接造进行时。
- **D3 TUI 不初始化全局翻译器**：全局 `TRANSLATOR` 当前 dormant，`i18n::translator()` 会 panic，且 `i18n` feature 可被编译裁剪。用 `LocaleLoader` 自包含解析，`WGENTY_LANG` env 作为临时缝；长期 `Settings.ui_language` 列为 follow-up（不在本 change）。
- **D4 Web 用 TS 字典而非引入 Fluent runtime**：Web 无 i18n 基础设施，为 ~30 个字符串引入 Fluent 不值得；字典与 ftl key 对齐靠双端 key 集合一致性测试保证。
- **D5 截断在句子层**：`tool_label` 保持 80 字符供其他消费者，`tool_description` 内部截到 60；`apply_patch` 解析 `*** Add/Update/Delete File:` marker 聚合为 N 文件。

## 错误处理

- 未知工具名 → 通用模板（`tool-desc-fallback`），含工具名，不 panic、不空串。
- 模板缺 key → 回退英文模板。
- 参数缺失/类型不符 → 模板退化为无参数形态（如「读取文件」）。
- 超长参数 → 截断 + `…`，句子结构保持完整；完整参数在展开视图可见。

## 测试策略

- **Rust 单测**（`src/tui/util.rs` 或 `#[cfg(test)]`）：file_read / grep(含 path) / execute_command / apply_patch(多文件聚合) / task(类型+描述) / 未知工具降级 / running 变体 / zh+en 双语 / 超长截断 / 缺 key 回退英文 / en+zh key 集合一致。
- **Web vitest**（`toolDescribe.test.ts`）：镜像核心场景 + en/zh 字典 key 集合一致 + 与 Rust 工具列表对齐（约定）。
- **回归**：`cargo test` 全量 + `npm test` 全量。

## 迁移

纯展示层增量，无持久化/协议变更。旧会话重渲染时同样经新函数计算（描述由 `tool_name`+`tool_args` 渲染时得出，从未存储）。回滚 = revert。

## Follow-up（不在本 change）

- 用户级语言设置（`Settings.ui_language` + Web 设置面板语言项），取代 `WGENTY_LANG`/`localStorage` 临时缝。
- 工具调用按类别分组折叠（独立 change）。
