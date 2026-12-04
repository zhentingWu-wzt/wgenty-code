## 1. TUI

- [x] 1.1 分组派生纯函数（chat.rs 或新模块）：输入 `&[UIMessage]` → 输出渲染项枚举（Single | Run{tool_name, count, start_idx, last_args}）；覆盖 spec 4 个 Scenario 的单测
- [x] 1.2 `chat.rs render()` 接入派生：Run 项渲染 `• {description(last_args)} ×N (collapsed)`；展开状态 Set（App 字段）+ 单条/全局切换事件的组语义适配
- [x] 1.3 既有 chat 渲染测试全过 + 新交互测试

## 2. Web

- [x] 2.1 ChatView 分组派生（useMemo）+ 聚合条目组件（描述 + ×N + 点击展开/收起，组 key = 首条消息 id）
- [x] 2.2 vitest：×4 聚合/展开/running 打断三场景；既有 ChatView/ToolCallCard 测试全过

## 3. 收尾

- [x] 3.1 全量 `cargo test --lib` + `web npm test` 绿；spec Scenario 逐条核对
- [x] 3.2 README/快捷键文档检查（折叠交互说明是否需要补一行）
