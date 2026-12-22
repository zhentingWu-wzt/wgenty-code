# 验证报告：show-questions-after-asking

- **Change**: show-questions-after-asking
- **日期**: 2026-12-22
- **基线**: 49d2b3b1（base-ref）
- **验证人**: controller（主窗口接管 Task 9；subagent 环境跑全量测试卡死，无产出）

## 测试运行（controller 亲自运行，2026-12-22）

| 命令 | 结果 |
|------|------|
| `cargo test`（全量） | lib 2339 passed / 0 failed（46.6s）；integration 223 passed / 0 failed / 3 ignored（17.8s）；doc 0 |
| `cd web && npm test`（vitest run） | 56 文件 / 437 测试全部通过（15.9s） |

TDD 证据链（各任务报告）：Task 1 红→绿（3 新测试）；Task 3 红→绿（成对事件）；Task 4 红→绿（all_task 零事件→成对 + 坏 JSON 不挂起）；Task 6 红→绿（展开区 6 测试）；Task 7 首跑即绿（零改动契约固化）；Task 8 红（回放丢答案）→ 方案 A 修复 → 绿。

## Spec 场景核对

### question-chat-card（新 capability）

| 场景 | 结论 | 证据 |
|------|------|------|
| 提问发起：聊天流出现卡片（问题+全部选项），弹窗同源 | ✅ 代码+单测 | loop_.rs 两处 dispatch 发射 ToolStart（args 原样）→ sessionRunner pushToolStart → ToolCallCard ask 分支 + QuestionToolSection（问题全文+选项）；弹窗与卡片同源 args/payload |
| 用户提交答案：卡片回填所选答案，agent loop 继续 | ✅ 单测 | ToolResult content = 答案 JSON 原样（Task 3/4 契约）→ QuestionToolSection 解析 selected 回填；`interaction_bridge` resolve→loop 继续（既有行为，integration 覆盖） |
| 会话回放：问答卡片出现在对应位置，问题与答案均可见 | ✅ 单测（Task 8 修复后） | sessionLoad 红线测试：tool pair 重建、call.arguments 存活、response.content = 裸答案原文；parseToolResponse 三无判据保留原文 |
| snake_case multi_select | ✅ 单测 | from_args_accepts_snake_case_multi_select |
| question 缺失 → 默认文案 | ✅ 单测 | from_args_missing/non_string_question_falls_back_to_default（DEFAULT_QUESTION = "Choose an option:"） |
| 选项缺 label → 跳过；全损 → 问题文本+Other | ✅ 单测 | from_args_skips_options_missing_label / all_broken_options_keeps_question_nonempty |

### server-interaction-tools（delta）

| 场景 | 结论 | 证据 |
|------|------|------|
| ask_user_question 走 InteractionPort + 答案回喂 loop | ✅ 既有+新增 | dispatch_ask 不变；loop_tests ask 配对测试 + history push 断言 |
| loop 发 tool-start/result 事件（含 question/options；result 含答案） | ✅ 单测 | 主路径 + all_task 路径成对事件测试（ToolStart 前置、ToolResult 携带 content） |
| 无前端连接 | ✅ 既有 | headless takeover 路径测试（"not available" 断言） |
| trace SSE prompt push（含容错语义） | ✅ 单测 | question_pending 事件（既有）+ from_args 容错矩阵；snake_case/缺 question 场景经 payload 直达 |
| resolution push | ✅ 既有 | question_resolved（interaction_bridge.rs:155） |
| snake_case multi_select accepted | ✅ 单测 | 同上容错矩阵 |
| missing question falls back to default | ✅ 单测 | 同上容错矩阵 |

## 端到端手工清单（待人工验证）

以下项需真实 daemon + 浏览器环境，subagent/controller 无法执行：

1. 真实对话：agent 调 ask_user_question → 聊天卡片 + 弹窗同时出现且内容一致 → 弹窗提交 → 卡片回填答案 → 对话继续
2. 刷新页面/切换会话回看：问答卡片（问题+答案）仍在对应位置
3. snake_case / 缺 question 参数（可人为构造 prompt 触发）：弹窗与卡片显示默认文案，不再出现空问题

## 实施记录（SDD ledger 摘要）

- Task 1: from_args 容错 + DEFAULT_QUESTION（159aec7c）
- Task 2: 选项 label 契约测试（463999f3）
- Task 3: 主路径成对事件（71592bdf）
- Task 4: all_task 路径事件 + parse_err 拦截（92db3d0c）
- Task 5: TUI 无双重交互验证（零改动，327 tui 测试绿）
- Task 6: QuestionToolSection 展开区（959dfd9a）
- Task 7: sessionRunner 配对契约固化（302b1fb0）
- Task 8: 回放裸答案保留原文——方案 A，用户裁决（10a725ff）
- Task 9: 本报告（controller 接管）

Deferred minor（终审 triage）：MAX_CONSECUTIVE_PARSE_ERRORS 不覆盖 all_task 全分支（既有行为，超范围）。
