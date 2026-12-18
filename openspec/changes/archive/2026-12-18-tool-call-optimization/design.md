## Context

见 proposal.md - Why。约束：metrics 账本只记元数据不记参数/输出（隐私红线不可破）；旧名在历史 session 与 `tool_metrics.db` 中已存在，重命名需处理双名并存；schema 迁移需幂等（WAL 模式多进程可能同时打开）。

## Goals / Non-Goals

**Goals:**
- 两个 shell 工具名语义自解释，模型不再因名字混淆产生参数缺失 denial
- `apply_patch` 的 `context_not_found` 失败单轮可修正（错误消息自带文件当前片段）
- denial 消息自包含（缺什么参数、期望什么类型）
- metrics 支撑"哪个命令在失败/超时/刷屏"的分析，且不记完整命令

**Non-Goals:**
- 不改变沙箱策略与执行语义
- 不回迁历史 session/ledger 中的旧名
- 不重命名 `write_stdin`/`kill_session`/`background`（语义已清晰）
- 不为 metrics 查询层换存储引擎

## Decisions

### D1: 新命名
- `execute_command` → `run_shell_command`：阻塞至完成/超时，与 `run_test` 命名风格一致
- `exec_command` → `start_shell_session`：spawn 会话返回 session_id，动词 start 表明生命周期开始，配套 `write_stdin`/`kill_session` 语义自然衔接
- 旧名**彻底移除不做别名**：alias 会让模型继续看到旧名，混淆问题不消失。替代方案（保留 alias 一版本）被否——历史数据显示误用率 6.5%，兼容成本高于一次性切换

### D2: apply_patch 上下文回显
`context_not_found` 时，用补丁第一处 hunk 的定位文本在目标文件中做模糊查找，取最相近位置 ±10 行（上限 2KB）附入 `ToolError.message`。只读操作、无参数落盘，不违反 metrics 隐私约束。备选（自动重试整文件重写）被否：行为不可控，容易误改。

### D3: denial schema 提示
`validate_tool_call_shared` 校验失败路径上，错误消息追加 `missing: <param>` + 该参数 schema 片段（type/description，不含默认值示例以外的内容）。实现于 guardian/policy 层的统一出口，非每个工具各自改。

### D4: metrics 维度扩展
- `command_head` 列：`command.split_whitespace().next()` 的首 token，经 allowlist 过滤（仅字母数字+`-_./`，否则记 `<other>`），绝不记录参数
- 超时 top-N / 超大输出计数：纯查询层聚合（`query.rs`），不改账本写入路径
- schema 迁移：`PRAGMA user_version` 1→2，`ALTER TABLE ADD COLUMN command_head TEXT`（可空，旧数据为 NULL，查询时显示 `<unknown>`）
- `project_path` 补齐：在 `guarding_tool_port` 与 subagent 执行路径把 root/workdir 传入记录

### D5: 前端与 prompt 同步
- `src/prompts/base.md` 工具表中旧名替换为新名
- `web/src/features/chat/toolDescribe.ts` 增加新名 case；旧名保留展示逻辑（历史 session 回放）
- tool metrics view 按 `tool_name` 原样分组，新旧名自然并存

## Risks / Trade-offs

- **重命名破坏面大**（~20 Rust 文件 + prompt + web）：编译器全量兜底；旧 session 恢复时工具调用卡片显示原名文本，可接受
- **命令头隐私**：allowlist 过滤后仍可能泄露自定义脚本名——接受，脚本名不含参数，敏感度等同进程名
- **metrics DB 迁移多进程竞争**：WAL + busy_timeout 已具备；迁移在 `ALTER TABLE` 前检查列存在性保证幂等
- **apply_patch 回显增加 token 消耗**：上限 2KB，远小于一次 file_read 往返
