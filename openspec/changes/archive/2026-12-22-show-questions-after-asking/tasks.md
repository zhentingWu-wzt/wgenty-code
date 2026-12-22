## 1. 服务端参数容错（from_args）

- [x] 1.1 `QuestionPayload::from_args`（src/daemon/interaction_bridge.rs）：`multiSelect` 接受 `multi_select` snake_case 回退（对齐 TUI adapters.rs 行为）；`question` 缺失/非字符串时回退默认文案「Choose an option:」而非空串
- [x] 1.2 单元测试：snake_case multi_select、question 缺失回退、question 非字符串回退、选项缺 label 跳过、全损选项时 question 仍非空

## 2. 服务端 loop 事件发射

- [x] 2.1 主路径（src/agent/runtime/loop_.rs ~1006）：`dispatch_ask` 前发射 `RuntimeEvent::ToolStart { name: "ask_user_question", args }`，`dispatch_ask` 返回后发射 `RuntimeEvent::ToolResult { name, args, content }`（content 为答案 JSON）
- [x] 2.2 all_task 并行路径（loop_.rs ~827）：同样发射 ToolStart/ToolResult；补齐与主路径一致的 `parse_err` 不可恢复检查（坏 JSON 时发 ToolResult 错误并 continue，不进 from_args）
- [x] 2.3 单元测试：ask_user_question dispatch 产生成对的 ToolStart/ToolResult 事件；坏 JSON 路径产生错误 ToolResult 且不挂起
- [x] 2.4 验证 TUI 侧事件消费：确认 RuntimeEvent→AppEvent 映射下 ask_user_question 工具卡与 QuestionPopup 不产生双重交互阻塞（若工具卡仅展示一行描述则接受现状）

## 3. Web 聊天卡片渲染

- [x] 3.1 sessionRunner（web/src/agent/sessionRunner.ts）：`tool_start`/`tool_result` 通用路径已覆盖 ask_user_question（pushToolStart/completeTool）；确认 `AskUser` SessionEvent 分支无需新增处理（工具事件已携带全部数据）
- [x] 3.2 聊天工具卡（web/src/features/chat/）：ask_user_question 卡片展开区渲染问题全文 + 选项列表（label + description）；tool_result 到达后回填用户所选答案（解析 selected JSON，失败降级原文展示）
- [x] 3.3 toolDescribe.ts：确认 `tool-desc-ask`/`-running` 模板渲染问题截断文案（现有模板已存在，验证参数填充）
- [x] 3.4 前端测试：sessionRunner 处理 ask_user_question 的 tool_start/tool_result 配对；卡片渲染问题/选项/答案回填；解析失败降级

## 4. 回放与数据源一致性

- [x] 4.1 验证历史加载（pushLoadedMessage 转换路径）：ask_user_question 的 tool_call + tool result 消息对重建为与实时一致的问答卡片
- [x] 4.2 端到端验证：真实对话提问 → 弹窗 + 卡片同时出现且内容一致 → 提交 → 卡片回填答案 → 刷新页面 → 卡片仍在
- [x] 4.3 snake_case/缺 question 参数的手工验证：弹窗与卡片显示默认文案，不再出现空问题

## 5. 验证与收尾

- [x] 5.1 运行后端相关测试（cargo test interaction_bridge + loop 事件测试）与前端测试（sessionRunner + 卡片渲染）
- [x] 5.2 验证报告：按 openspec 变更验证清单核对 specs 场景逐条通过，写入 verification-report.md
