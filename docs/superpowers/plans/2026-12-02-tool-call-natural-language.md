---
change: tool-call-natural-language
design-doc: docs/superpowers/specs/2026-12-02-tool-call-natural-language-design.md
base-ref: 7262ef1bee4d1365e49e5b3c728eb12757e3b5e1
archived-with: 2026-12-02-tool-call-natural-language
---

# 实施计划：工具调用自然语言描述

> 遵循 `docs/superpowers/specs/2026-12-02-tool-call-natural-language-design.md`（方案 A）与 `openspec/changes/tool-call-natural-language/tasks.md`。

## 范围与边界

- 只动渲染层：TUI `src/tui/util.rs` + `src/tui/components/chat.rs`；Web `web/src/features/chat/toolDescribe.ts`（新增）+ `ToolCallCard.tsx`。
- i18n 模板：`locales/en.ftl` / `locales/zh.ftl` 追加 `tool-desc-*`。
- 不动：工具执行、协议、持久化、全局 `TRANSLATOR` 引导、展开详情视图。
- 注意：工作区有与本 change 无关的遗留改动（`src/utils/fd_limits.rs`、`src/teams/*`、`Cargo.*` 等），**不得**纳入本 change 的提交。

## 工具映射表（覆盖 tool_verb 全集 + 特殊形态）

| tool key | 参数提取 | 模板 key |
|---|---|---|
| file_read/read_file | path | tool-desc-read / -running |
| file_write | path | tool-desc-write / -running |
| file_edit | path | tool-desc-edit / -running |
| view | path | tool-desc-view / -running |
| apply_patch | marker 计数 → {n}；无 marker 时 workdir/截断 patch | tool-desc-patch / -running |
| exec_command/execute_command | command | tool-desc-run / -running |
| background | command | tool-desc-run-bg / -running |
| grep/search | pattern + path(scope) | tool-desc-grep / -running |
| glob/glob_search/list_files | path/pattern | tool-desc-list / -running |
| web_search | query | tool-desc-web-search / -running |
| web_fetch | url | tool-desc-web-fetch / -running |
| git_operations | operation(+branch/path) | tool-desc-git / -running |
| run_test | file/filter/framework | tool-desc-test / -running |
| task | subagent_type + description | tool-desc-task / -running |
| delegate | task | tool-desc-delegate / -running |
| ask_user_question | question | tool-desc-ask / -running |
| update_plan/TodoWrite | items/plan 计数 | tool-desc-plan / -running |
| task_management | operation+subject/task_id | tool-desc-task-mgmt / -running |
| load_skill | name | tool-desc-load-skill / -running |
| run_script | script | tool-desc-run-script / -running |
| team_message | action+to/from | tool-desc-team-msg / -running |
| kill_session/write_stdin | session {id} | tool-desc-session / -running |
| checkpoint | description | tool-desc-checkpoint / -running |
| compact | (fixed) | tool-desc-compact / -running |
| think | (fixed) | tool-desc-think / -running |
| undo | (fixed) | tool-desc-undo / -running |
| codegraph_*/lsp | symbol/query | tool-desc-inspect / -running |
| _ (未知) | name | tool-desc-fallback / -running |

## 步骤（与 tasks.md 对齐）

### 阶段 1：TUI 模板与文案（任务 1.1, 1.2）
1. `locales/en.ftl` 追加上表全部 `tool-desc-*`（完成态 + `-running`）。
2. `locales/zh.ftl` 同步追加中文模板。
3. Rust 单测：解析两份 ftl，断言 `tool-desc-*` key 集合一致。

### 阶段 2：TUI 句子生成（任务 2.1, 2.2, 2.3）
1. `src/tui/util.rs`：
   - `tool_desc_lang()`：`WGENTY_LANG`（`zh*`→Chinese，默认 English）。
   - `OnceLock` 缓存 en/zh 两个 `Locale`（经 `LocaleLoader::load`）。
   - `tool_description(name, args, running) -> String`：选模板 key（按上表）→ 提取参数（复用 `tool_label` 逻辑/字段）→ 60 字符截断 → 替换 `{arg}`/`{n}`/`{type}`/`{desc}` → 缺 key 回退英文 → 未知工具回退 `tool-desc-fallback`。
   - `apply_patch` 文件数：统计 patch 文本中 `*** Add File:`/`*** Update File:`/`*** Delete File:` 行数。
2. Rust 单测覆盖 spec 全部场景。
3. `src/tui/components/chat.rs` 折叠工具分支 header 行改用 `tool_description`；保留 spinner / mode tag / routing reason / diff。

### 阶段 3：Web 句子生成（任务 3.1, 3.2, 3.3）
1. 新建 `web/src/features/chat/toolDescribe.ts`：`describeTool` + `{en,zh}` 字典（key 与 ftl 1:1）+ `detectLang()` + 截断 + apply_patch 聚合 + task 类型/描述。
2. `web/src/features/chat/toolDescribe.test.ts`：镜像核心场景 + en/zh key 集合一致。
3. `ToolCallCard.tsx`：`ToolCallCard`/`RunningToolCard` 摘要行改用 `describeTool`，删除 `argSummary`。

### 阶段 4：验证（任务 4.1–4.4）
1. `cargo test` 全量。
2. `cd web && npm test` 全量。
3. `openspec validate tool-call-natural-language`。
4. 手动冒烟（TUI + Web）。

## 验收
- 每个 spec 场景有对应自动化测试或手动冒烟记录。
- 双端全量测试绿。
- 无关脏文件不进入本 change 提交。
