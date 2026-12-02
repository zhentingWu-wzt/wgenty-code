# Proposal: tool-call-natural-language

## Why

TUI 和 Web 端目前把工具调用渲染为「动词词干 + 裸参数标签」（如 `• Read: src/tui/util.rs`、`✓ grep pattern="tool_call"`）。动词是机器名映射，参数未经组织，用户需要自己把两部分脑补成完整动作。当连续出现多个工具调用时，可读性差。把每次工具调用展示为一句完整的自然语言描述（如「读取文件 src/tui/util.rs」），无需展开即可一眼看懂工具在做什么。

## What Changes

- TUI 端：把 `tool_verb()` + `tool_label()` 升级为 `tool_description()`，生成完整自然语言句子；运行中态使用进行时（「正在读取…」）。
- Web 端：`ToolCallCard` / `RunningToolCard` 的摘要行从「工具名 + 单字段 arg 预览」升级为完整自然语言句子。
- 文案通过 i18n 支持中英文：TUI 侧复用现有 Fluent 体系（`locales/en.ftl` / `zh.ftl`）；Web 侧新增轻量 locale 字典（当前 Web 前端无 i18n，仅本次工具描述范围内落地）。
- 未知工具名降级为通用句式（「使用工具 xxx」），不报错。
- 长参数按约定截断（~60 字符）；`apply_patch` 等多文件操作聚合为「编辑了 N 个文件」。

## Capabilities

### New Capabilities
- `tool-call-display-language`: 工具调用时间线以自然语言句子呈现每次调用的行为，覆盖 TUI 与 Web 两端，支持中英文、运行中态进行时、未知工具降级、长参数截断与多文件聚合。

### Modified Capabilities
（无）

## Impact

- **Rust/TUI**：`src/tui/components/chat.rs`（`tool_verb` 调用点）、`src/tui/util.rs`（`tool_label` → 复用其参数提取）、`src/i18n/` 新增工具描述模板（嵌入 `locales/*.ftl`）。
- **Web**：`web/src/features/chat/ToolCallCard.tsx`（`argSummary` → 句子生成）、新增 `web/src/features/chat/toolDescribe.ts` + locale 字典。
- **Spec**：新增 `openspec/specs/tool-call-display-language/spec.md`。
- **兼容性**：纯展示层变更，不影响工具执行、协议或持久化数据；`subagent-action-visibility` 等现有 spec 只要求「展示关键参数」，自然语言句子包含关键参数，无冲突。
- **风险**：i18n 主翻译器当前未初始化（`src/i18n` 为 `feature = "i18n"` 门控），需决定 TUI 描述走全局翻译器还是独立 locale 解析——在 design.md 中定论。
