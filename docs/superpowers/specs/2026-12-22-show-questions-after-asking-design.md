---
comet_change: show-questions-after-asking
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-22-show-questions-after-asking
status: final
---

# Design Doc: web 端提问问答卡片与参数容错

## 已确认方案

### 总体架构

```
loop_.rs dispatch_ask（两处：~827 all_task / ~1006 主路径）
  │ emit RuntimeEvent::ToolStart {name:"ask_user_question", args}
  ▼
dispatch_ask → RootToolPort::ask_user_question
  │ QuestionPayload::from_args（容错增强）
  │ publish AskUser SessionEvent（现状保留）
  ▼
InteractionBridge::request
  │ trace_hub: question_pending ──→ web usePermissionTrace → QuestionModal（弹窗，管交互）
  │ （阻塞等待 resolve）
  ▼
答案返回 → emit RuntimeEvent::ToolResult {name, args, content}
  ▼
web sessionRunner tool_start/tool_result 通用分支（零改动）
  ▼
聊天工具卡：tool-desc-ask 描述行 + ask_user_question 专属展开区
  （问题全文 + 选项列表 → 答案回填）
```

### 用户确认的三个决策

1. **卡片+弹窗并存**：卡片在聊天流展示（问题+选项+答案），弹窗（QuestionModal 内嵌横幅）继续负责选择与提交。双通道同源（同一份 args/payload），职责分离：卡片管展示，弹窗管交互。
2. **loop 层发射工具事件**：在 `dispatch_ask` 前后发射标准 `RuntimeEvent::ToolStart/ToolResult`，与其他工具同一管道。sessionRunner 通用分支零改动即渲染卡片；pendingTools 配对、历史落盘、回放加载三件事免费获得。否决了 web 从 AskUser SessionEvent 自建卡片（不落盘、无答案回填）。
3. **复用工具卡 + 专属展开区**：`toolDescribe.ts` 的 `tool-desc-ask` 模板已存在（描述行「提问：{question 截断}」），新增 ask_user_question 卡片的展开区渲染（问题全文、选项 label+description 列表、答案回填）。否决新建独立消息类型（需动 store schema/sessionRunner/回放三处）。

## 服务端改动

### from_args 容错（interaction_bridge.rs）

- `multi_select`：`args["multiSelect"]` or `args["multi_select"]`（snake_case 回退，对齐 TUI adapters.rs:620）
- `question` 缺失/非字符串 → `"Choose an option:"`（协议层保证非空可读；前端展示文案由 i18n 层负责）
- 选项缺 `label`：保持 filter_map 丢弃（与 TUI 一致）；全损时仍有问题文本 + Other 输入兜底

### loop 事件发射（loop_.rs）

- 主路径（~1006）：`dispatch_ask` 前 emit `ToolStart`，返回后 emit `ToolResult`（content = 答案 JSON）
- all_task 并行路径（~827）：同样处理；补齐 parse_err 不可恢复检查（坏 JSON → 错误 ToolResult + continue，不进 from_args）
- TUI 影响验证：TUI 走 SessionEvent 通道消费 RuntimeEvent 转换后的事件；QuestionPopup 由 AppEvent::QuestionAsked 驱动，工具卡若出现仅一行描述，需验证无双重交互阻塞

## Web 前端改动

- sessionRunner：零改动（验证而非实现）——`tool_start`/`tool_result` 通用分支已覆盖 ask_user_question
- 聊天工具卡：ask_user_question 专属展开区
  - 发起态：问题全文 + 选项列表（label + description）
  - 完成态：回填用户答案（解析 tool_result content 的 selected JSON；解析失败降级原文展示）
  - 未回答（waiter dropped 返回默认空答案）：显示「未回答」
- QuestionModal：不动（trace SSE 通道，request_id resolve 需要）

## 回放

- 历史落盘已含 assistant(tool_calls) + tool(result) 消息对
- 验证 `pushLoadedMessage` 转换路径覆盖 ask_user_question（若通用转换已覆盖则零改动）

## 测试策略

- **后端单测**：from_args 容错矩阵（snake_case / 缺 question / 非字符串 question / 缺 label 选项 / 全损选项）；loop dispatch 成对 ToolStart/ToolResult；坏 JSON parse_err 分支
- **前端测试**：sessionRunner.test.ts 追加 ask_user_question tool_start/tool_result 配对；卡片渲染（问题/选项/答案回填/解析降级/未回答态）
- **端到端手工清单**：真实对话提问 → 弹窗+卡片同时出现且一致 → 提交 → 卡片回填 → 刷新 → 卡片仍在；snake_case 参数 → 默认文案

## 边界条件

- 用户不作答（bridge 无超时挂死）：现状保留（无限等待），文档化
- run 取消（waiter dropped）：现有 Err 分支返回 `{"selected":[],"text":""}`，卡片显示未回答
- 多 session：usePermissionTrace routeTarget 已按 session_id 路由
- 旧 daemon + 新 web：空 question 降级显示（非崩溃）

## Spec Patch

无（delta spec 场景已覆盖发起/提交/回放/容错四类，无需回写）。
