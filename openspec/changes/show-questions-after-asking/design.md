# 设计：web 端提问问答卡片与参数容错

comet_change: show-questions-after-asking

## Context

- 服务端 loop 中 `ask_user_question` 走 `dispatch_ask`（loop_.rs 827/1006 两处 dispatch 点），**不发射 `RuntimeEvent::ToolStart/ToolResult`**，因此 web sessionRunner 的 `tool_start/tool_result` 分支从不触发——聊天流无记录，回放也无记录。
- web 对提问的**唯一**消费路径是 trace SSE：`question_pending` → `usePermissionTrace` → `pendingQuestion` → QuestionModal（内嵌横幅）。`SessionEventKind::AskUser`（run_loop.rs:891）在 sessionRunner 的 switch 中无分支，被忽略。
- `QuestionPayload::from_args`（interaction_bridge.rs:40）对 `question` 缺失容错为 `""`、对 `multiSelect` 只认 camelCase、缺 `label` 的选项被 `filter_map` 静默丢弃——TUI 端（adapters.rs:596）反而有 snake_case 回退与默认文案「Choose an option:」。这是「弹窗有框无问题」的直接原因。
- 会话历史存储以 ChatMessage 序列落盘（loop 把 tool 结果 push 进 history），回放走 `GET /sessions/:id/messages`；聊天 UI 已有通用 ToolCallCard 渲染路径（`toolDescribe.ts` 有 `tool-desc-ask`/`-running` 模板）。

## Goals / Non-Goals

**Goals:**

- 聊天流出现 ask_user_question 的完整问答卡片（问题 + 选项 → 答案回填），与普通工具卡同一生命周期（start → result）。
- 参数容错统一：`from_args` 与 TUI 端行为对齐（snake_case、默认文案），弹窗与卡片数据同源。
- 回放可见：刷新/切换会话后问答卡片从持久化历史重建。

**Non-Goals:**

- TUI 展示增强（QuestionPopup 已够用）。
- resolve HTTP 协议、PermissionBridge、弹窗交互逻辑改动。
- 聊天卡片上直接作答（点击选项提交）——卡片只读展示，作答仍走弹窗。这是范围控制：弹窗已有完整交互（多选/Other/IME guard），复制到卡片属重复建设。

## Decisions

### D1: loop 层发射 ToolStart/ToolResult，而不是 web 从 AskUser 事件自行拼卡

在 `dispatch_ask` 前后发射标准 `RuntimeEvent::ToolStart { name: "ask_user_question", args }` 与 `ToolResult { content }`（两处 dispatch 点：主路径 loop_.rs:1006 与 all_task 并行路径 loop_.rs:827）。
- 备选：web 在 sessionRunner 里处理已有的 `AskUser` SessionEvent 自建卡片。否决——AskUser 只在提问瞬间出现、不含答案回填，且 `RootToolPort` 在 bridge 挂起**前** publish，时序上无法携带 result；更关键的是 AskUser 事件不落盘，回放丢卡。走 ToolStart/ToolResult 则天然复用现有卡片渲染、pendingTools 配对、落盘历史三件事。
- 代价：TUI 侧 `RuntimeEvent` 消费者需确认无重复弹窗（TUI 走 SessionEvent 通道，不直接吃 RuntimeEvent；问句 UI 由 AppEvent::QuestionAsked 驱动，不受影响）。

### D2: args 原样随 ToolStart 下发，卡片渲染 question/options

`RuntimeEvent::ToolStart` 的 `args` 本就携带 `{question, options, multiSelect}`。web 端 `pushToolStart` → 通用工具卡路径无需新事件类型；卡片内容用 `toolDescribe.ts` 的 `tool-desc-ask` 模板 + 新增问答卡展开区（问题 + 选项列表），由 `completeTool` 的 tool_result JSON（用户答案）回填。
- 备选：新增专用 SessionEventKind。否决——多一个事件类型意味着 sessionRunner/toolDescribe/回放加载三处都要特判，而工具卡管道已全部就绪。

### D3: `from_args` 容错对齐 TUI：snake_case 回退 + 默认文案

- `multi_select`: `args["multiSelect"].or(args["multi_select"])`
- `question` 缺失/非字符串 → 默认文案（中文「请选择一个选项：」/ 英文「Choose an option:」，按 payload 语言约定用英文常量，前端 i18n 由展示层负责——payload 是协议层，只保证非空可读）。
- 选项缺 `label`：保持丢弃（TUI 同行为），但 spec 已约定全损时仍有问题文本 + Other 输入兜底。
- 影响面：`InteractionBridge::request` 收到的 payload 变化仅影响 trace SSE 与弹窗；`AskUser` SessionEvent 与 tool_result 由 loop 层自然带出修正后的 args。

### D4: 回放：问答卡走既有工具卡回放，不新增存储

历史落盘已有 assistant(tool_calls) + tool(result) 消息对；web 加载历史时把 ask_user_question 的 tool_call 转成与实时一致的卡片。需确认 `pushLoadedMessage` 的消息转换函数覆盖该工具名（若 fallback 通用转换已覆盖则零改动）。

### D5: 弹窗与卡片同源数据

QuestionModal 继续吃 trace SSE 的 `pendingQuestion`（含 request_id，resolve 需要）；卡片吃 sessionRunner 的工具事件（无 request_id，纯展示）。两条通道数据同源（同一份 args/payload），仅职责不同：弹窗管交互，卡片管展示。不合并通道——合并需在 payload 与事件间加关联字段，收益低。

## Risks / Trade-offs

- [loop 层加事件后，TUI 可能重复显示提问占位卡] → 验证 TUI 的 RuntimeEvent→AppEvent 映射；若 TUI 工具卡也渲染 ask_user_question，保持现状（TUI 有 QuestionPopup，工具卡仅一行描述，可接受）或加过滤（tasks 里留检查项）。
- [tool_result 的 content 是答案 JSON，卡片展开区需解析渲染] → 复用弹窗已有的 JSON 结构（selected 数组），解析失败时降级为原文展示。
- [旧 daemon 新前端的兼容] → web 对缺失 question 的 args 已有渲染容错（空字符串仅影响文案），from_args 修复使新 daemon 必然非空；旧 daemon + 新 web 场景降级显示空问题卡（非崩溃）。
- [all_task 并行路径的 parse_err 分支缺失] → 顺手在 tasks 中补齐与主路径一致的 parse_err 检查，避免坏 JSON 时 from_args 全回退。

## Migration Plan

纯增量行为，无破坏性协议变更。部署顺序无要求（事件新增字段、payload 容错均为超集）。回滚 = revert commit，无数据迁移。
