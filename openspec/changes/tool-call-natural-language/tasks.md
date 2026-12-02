# Tasks: tool-call-natural-language

## 1. TUI 模板与文案

- [x] 1.1 在 `locales/en.ftl` 与 `locales/zh.ftl` 追加 `tool-desc-*` 模板（完成态 + `-running` 进行时变体），覆盖 `tool_verb` 现有全部工具映射及 `apply_patch` 聚合（`{n}`）、`task`（`{type}`/`{desc}`）特殊形态，key 两端一致
- [x] 1.2 新增 Rust 单测：断言每个 `tool-desc-*` key 在 `en.ftl` 与 `zh.ftl` 中同时存在（防漂移）

## 2. TUI 句子生成

- [x] 2.1 在 `src/tui/util.rs` 新增 `tool_description(name, args, running) -> String`：通过 `tool_desc_lang()`（`WGENTY_LANG` 环境变量，`zh*`→zh，默认 en）+ `OnceLock` 缓存的 `LocaleLoader` 解析模板，参数提取复用 `tool_label`，句子层截断至 60 字符（Unicode 安全），`apply_patch` 解析 patch marker 聚合成 N 个文件，未知工具降级为通用模板
- [x] 2.2 为 `tool_description` 写 Rust 单测：file_read/grep(含 path)/execute_command/apply_patch(多文件)/task/未知工具、running 变体、zh/en 双语、超长截断、缺 key 回退英文
- [x] 2.3 改造 `src/tui/components/chat.rs` 折叠工具分支：header 行用 `tool_description` 输出替换现有 `verb + ": " + label` 拼接（保留 spinner、mode tag `[RLM]`/`[BG]`、routing reason、diff 渲染不变）

## 3. Web 端句子生成

- [x] 3.1 新增 `web/src/features/chat/toolDescribe.ts`：`describeTool(name, args, running, lang)` + `{en, zh}` 字典（key 与 ftl 一致 1:1）、`detectLang()`（`localStorage["wgenty-lang"]` → `navigator.language`）、60 字符截断、`apply_patch` 文件数聚合、`task` 类型+描述
- [x] 3.2 为 `toolDescribe` 写 vitest：镜像 2.2 的核心场景（双语、running、聚合、降级、截断、en/zh 字典 key 集合一致）
- [x] 3.3 改造 `web/src/features/chat/ToolCallCard.tsx`：`ToolCallCard` 与 `RunningToolCard` 的 summary 行用 `describeTool` 输出替换 `argSummary`（删除 `argSummary`），展开区完整参数/结果展示保持不变

## 4. 验证与收尾

- [ ] 4.1 `cargo test`（Rust 全量）与 `npm test`/`vitest`（Web 全量）通过
- [ ] 4.2 手动冒烟：TUI 一次含 grep/file_read/exec_command/apply_patch/task 的会话，确认句子展示、running 进行时态、折叠/展开（Ctrl+O/E）不受影响
- [ ] 4.3 手动冒烟：Web 端同场景，确认卡片摘要句子化、中英切换（localStorage key）生效
- [ ] 4.4 `openspec validate tool-call-natural-language` 通过
