# show-questions-after-asking 验证报告（完整验证）

- Date: 2026-12-22
- Base ref: 49d2b3b1 → HEAD（10 commits：7 代码 + 1 docs 收尾 + 1 Minor 1 修复 + 2 计划勾选）
- 验证模式：full（15 任务 / 2 delta spec / 31 文件）

## 测试结果（新鲜执行）

- `cargo test`（lib + integration）：2339 passed / 0 failed / 1 ignored
- `cd web && npx vitest run`：56 文件 437 tests 全过
- 本轮回归覆盖 Minor 1 修复（`132cac69`，QuestionToolSection JSX 化），无退化

## 检查项（comet-verify full 七项）

| # | 检查项 | 结论 | 证据 |
|---|--------|------|------|
| 1 | tasks.md 全部 `[x]` | ✅ | 15/15 |
| 2 | 符合 design.md 高层决策 | ✅ | D1（卡片+弹窗并存）→ `QuestionToolSection` + `QuestionModal` 双通道同源 args；D2（loop 层发射事件）→ `loop_.rs:997+` 主路径/:827+ all_task 成对 emit；D3（复用工具卡+专属展开区）→ `QuestionToolSection` 渲染 + `toolDescribe` 复用。终审（整分支 8 commits）维持「链路闭合/契约一致」 |
| 3 | 符合 Design Doc | ✅ | from_args 容错（DEFAULT_QUESTION + snake_case 回退）、loop 事件发射（成对、args 原样、content 答案 JSON）、web 零改动消费（Task 7 固化）、回放裸 JSON 保留（方案 A，Task 8 用户裁决）——全部与设计小节一一对应 |
| 4 | delta spec 场景全覆盖 | ✅ | 详见下表（9 场景逐条测试映射） |
| 5 | proposal 目标达成 | ✅ | 问题在聊天流可见（卡片）、回放可见、弹窗卡片同源、容错对齐 TUI |
| 6 | delta spec 与 design doc 无矛盾 | ⚠️ WARNING | handoff_hash 不一致（产物在 design 阶段后有演进：方案 A 裁决写入 + Minor 处理）。经对照，演进内容已在 Design Doc 覆盖（方案 A 即 design 的「回放」小节；Minor 1 修复即 D3 的挂接方式细化），无实质矛盾，属 hash 漂移 |
| 7 | Design Doc 可定位 | ✅ | `docs/superpowers/specs/2026-12-22-show-questions-after-asking-design.md`（frontmatter 合规） |

## Spec 场景覆盖映射（9 场景 → 测试）

### question-chat-card
- 提问发起（卡片+弹窗同源）→ `QuestionToolSection.test.tsx` 发起态渲染 + `sessionRunner` 契约测试
- 用户提交答案（卡片回填）→ `QuestionToolSection.test.tsx` selected 回填 + `ask-answer-*` 测试标记
- 会话回放（卡片仍在）→ `sessionLoad.test.ts` ask_user_question 卡片重建（方案 A）
- snake_case multi_select → `interaction_bridge.rs::from_args_accepts_snake_case_multi_select`
- question 缺失默认文案 → `from_args_missing_question_falls_back_to_default`
- 选项缺 label 跳过/全损兜底 → `from_args_skips_options_missing_label` / `all_broken_options_keeps_question_nonempty`

### server-interaction-tools
- loop 成对发射 tool-start/tool-result → `loop_tests::ask_user_question_main_path_emits_paired_tool_events`（成对+顺序断言）
- 无前端（headless）不挂起 → 同测试的 history 降级断言（`not available`）
- trace SSE 容错 → interaction_bridge 三个 from_args 容错测试

## 已知边界（接受，记录）

- 用户不作答无限等待：设计文档已文档化保留现状
- 旧 daemon + 新 web：空 question 降级显示（非崩溃）
- 4 Minor（1 已修 3 延迟）+ 1 deferred：详见 `.superpowers/sdd/.../minor-findings.md`，均判定不阻塞合并

## 安全/边界审查

- 无硬编码密钥、无 unsafe 新增、无沙箱越权
- 事件 args 原样透传（设计决策），透传范围仅限 ask_user_question（非任意工具）
- Minor 1 修复引入 `hasQuestionSection` 谓词，无新增 XSS/注入面（React 默认转义）

## 最终评估

**0 CRITICAL / 0 IMPORTANT / 1 WARNING**（handoff_hash 漂移，已查证为 Minor 处理的预期产物演进，无实质矛盾）。
测试全绿、design 决策全落实、spec 场景全覆盖、proposal 目标全达成。**验证通过（pass），进入分支处理。**
