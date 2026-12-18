---
comet_change: tool-call-optimization
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-18-tool-call-optimization
status: final
---

# Tool-call Optimization — 技术设计

日期：2026-12-17
Change：`openspec/changes/tool-call-optimization/`（proposal/design/tasks/delta specs 为 canonical 需求源）

## 背景

基于 `~/.wgenty-code/tool_metrics.db` 1227 条真实记录的分析（21 failed / 4 denied）：
- `exec_command` 全部 4 条 denial 为 `missing_parameter`——与 `execute_command` 名字仅差一个字母导致模型误选
- `apply_patch` 失败率 6.9%（全工具最高），其中 `context_not_found` 占 3/4，错误消息不含修正所需上下文
- metrics 账本缺命令头/超时/超大输出维度，33% 记录 `project_path` 为 NULL

## 方案一：Shell 工具重命名

**决策**：`execute_command` → `run_shell_command`，`exec_command` → `start_shell_session`；旧名彻底移除，不保留 alias。

**理由**：alias 会让模型继续看到旧名，混淆源头不消失；历史数据显示误用率 6.5%，一次性切换成本低于长期混淆成本。

**落地面**（编译器全量兜底）：
- 工具实现：`src/tools/execution/{execute_command,exec_command}.rs` → 文件名、`Tool::name()`、结构体注册点
- 引用方：`src/tools/mod.rs`（注册 + root-cause 白名单 `is_allowed_during_root_cause_wait`）、`src/tools/executor.rs`、`src/teams/guarding_tool_port.rs`、`src/runtime/guardian.rs`、`src/agent/runtime/timeout.rs`、`src/tui/{util,app/types,components/tool_runs}.rs`、`src/config/agent.rs`、`src/wasm/client.rs`、`src/daemon/{run_loop,handlers/*}.rs`、`src/teams/*`、`src/permissions/policy.rs`、`src/utils/lenient_json.rs`
- Prompt：`src/prompts/base.md` 工具表与两处引用
- Web：`web/src/features/chat/toolDescribe.ts` 增加新名 case，**保留旧名 case**（历史 session 回放显示）；`toolRuns`/`sessionStore` 相关测试同步
- 数据兼容：`tool_metrics.db` 历史行保留旧名，CLI/web 按 `tool_name` 原样分组，新旧并存

## 方案二：apply_patch 上下文回显

**决策**：`context_not_found` 错误消息附目标文件当前最相近位置 ±10 行（≤2KB，带行号）。

**实现**：`src/tools/filesystem/apply_patch.rs` 的 `resolve_match` 失败分支已持有 `content` 全文。新增 `fn nearest_context(content: &str, old_block: &[String], radius: usize) -> Option<String>`：
1. 取 old_block 首个非空行作为锚点
2. 逐行 trim 比较，得分 = 精确相等优先，否则 trim 后前缀包含
3. 最高分行号 ±10 行输出，超 2KB 截断并标注
4. 无任何候选行时返回 None（回退现有错误消息）

`file_not_found` 路径不附片段（无内容可附）。

**边界**：大文件只读操作，无写放大；回显只进 `ToolError.message`，不落 metrics 账本（隐私约束不破）。

## 方案三：denial schema 提示

**决策**：在 `ToolPermissionPolicy::validate_tool_call` 内部生成 `missing_parameter` 错误处（单一出口）追加提示，`guarding_tool_port` 与 `ToolExecutor` 两条 denial 路径自动同时受益。

**消息格式**：
```
missing_parameter: command — required parameter missing. Expected: "command" (string): Command to execute
```
参数描述取自 `tool.input_schema()` 的 properties 片段，仅 type + description。

**注意**：不得改动 denial 的 metrics 记录路径（`record_denial` 的 error_code 仍为 `missing_parameter`，保持分类稳定）。

## 方案四：metrics 维度扩展

**Schema 迁移 v1→v2**（`src/tool_metrics/ledger.rs::migrate`）：
- `PRAGMA table_info(tool_calls)` 检查 `command_head` 列存在性
- 不存在则 `ALTER TABLE tool_calls ADD COLUMN command_head TEXT`（可空），`PRAGMA user_version = 2`
- 幂等：重复执行不产生错误；WAL + busy_timeout 已具备多进程安全

**采集**（`ToolCallRecord` 加 `command_head: Option<String>`）：
- 仅命令类工具填充：`run_shell_command`/`start_shell_session`/`background`/`run_test`
- sanitize：`command.split_whitespace().next()`，字符 allowlist `[A-Za-z0-9\-_./]`，不合规记 `<other>`；绝不记录参数
- 填充分两层：`src/tools/mod.rs::execute_with_context`（主路径）与 `src/daemon/run_loop.rs` / `src/teams/guarding_tool_port.rs`（daemon/teams 路径）的 record 构造点

**查询**（`src/tool_metrics/query.rs`）：
- `ToolCallGroup` 增加 `command_heads: Vec<(String, u64)>` top-N（默认 5）
- `ToolMetricsSummary` 增加 `timeouts: TimeoutStats {count, top: Vec<(tool_name, duration_ms)>}` 与 `oversized_outputs: OversizedStats {count, by_tool: Vec<(String, u64)>}`（阈值 1MB）
- 旧记录 `command_head` 为 NULL → 显示 `<unknown>`
- 同步：`src/cli/tool_metrics.rs` 渲染、`src/daemon/handlers/tool_metrics.rs`、`web/src/api/types.ts` + `ToolMetricsView.tsx`

**project_path 补齐**：`guarding_tool_port.rs` 与 subagent 执行路径的 `record_global`/`record_denial` 调用点传入 workdir（现有 `with_project_path` builder 已支持，缺口在调用点未传）。

## 测试策略

- 重命名：`cargo build && cargo test` 全量；web `npm test`（toolDescribe/sessionStore 相关）
- apply_patch 回显：单测 = 不匹配返回片段（含行号）/ file_not_found 不附片段 / 大文件 2KB 截断
- denial：单测断言消息含缺失参数名与类型
- metrics：迁移幂等（对已迁移 DB 再 migrate 不报错）、sanitize 边界（空命令/非法字符/带路径）、summary 聚合（timeout top-N、oversized 分组）、旧 NULL 行显示 `<unknown>`
- project_path：subagent 路径记录含 workdir

## 风险

- 重命名破坏面大 → 编译器兜底 + 全量测试；旧 session 回放显示原文可接受
- 命令头可能泄露自定义脚本名 → 接受（敏感度等同进程名，且无参数）
- 迁移与 daemon 并发打开 → WAL + busy_timeout + 幂等检查覆盖
