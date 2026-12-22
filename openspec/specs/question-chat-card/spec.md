# question-chat-card Specification

## Purpose
Web 聊天流中的 ask_user_question 问答卡片：发起时展示问题与选项，提交后回填所选答案，会话回放时可见完整问答记录。

## Requirements

### Requirement: 提问在聊天流中生成可见卡片

当 agent 调用 `ask_user_question` 时，web 聊天内容流 SHALL 渲染一张问答卡片，包含问题全文与选项列表（标签 + 描述），用户无需打开弹窗即可在聊天中读到完整问题。

#### Scenario: 提问发起

- **WHEN** agent 调用 `ask_user_question`，服务端 loop 阻塞等待答案
- **THEN** 聊天流在该轮消息位置出现问答卡片，显示问题文本与全部选项
- **AND** 问答弹窗（若同时显示）与卡片展示同一份问题数据

#### Scenario: 用户提交答案

- **WHEN** 用户在弹窗或卡片中提交答案（所选选项或 Other 自由文本）
- **THEN** 聊天流中的问答卡片回填用户所选的答案
- **AND** agent loop 收到答案继续执行

#### Scenario: 会话回放

- **WHEN** 用户刷新页面或切换回历史会话后重新加载历史
- **THEN** 已发生的问答以卡片形式出现在聊天流中对应位置，问题与答案均可见

### Requirement: 参数异常时仍展示可用问题

当模型输出的提问参数格式异常（`multi_select` snake_case、`question` 字段缺失或非字符串、选项缺 `label`）时，系统 SHALL 回退到可用的默认值而非静默产出空问题，保证弹窗与卡片始终有可读的问题描述。

#### Scenario: snake_case multi_select

- **WHEN** 工具参数中出现 `multi_select: true`（snake_case）而非 `multiSelect`
- **THEN** 系统识别为多选提问，弹窗与卡片均以多选模式渲染

#### Scenario: question 缺失

- **WHEN** 工具参数中 `question` 字段缺失或为非字符串
- **THEN** 系统使用默认问题文案（如「请选择一个选项」）渲染弹窗与卡片，不出现空问题

#### Scenario: 选项缺 label

- **WHEN** 参数中某个选项对象缺 `label` 字段
- **THEN** 该选项被跳过，其余选项正常渲染；若全部选项均缺 `label`，弹窗与卡片仍显示问题文本和 Other 自由输入
