# tool-run-grouping Specification

## Purpose

主聊天流中连续同类工具调用在 TUI 与 Web 聚合为一条带计数的摘要行，减少探索期刷屏，按需展开全部成员。

## ADDED Requirements

### Requirement: Consecutive read-only tool runs collapse into a counted summary

主聊天流中，位置连续、工具属于只读清单（READ_ONLY_TOOLS：grep/glob/search/file_read/ls/list/web_search/web_fetch/subagent_trace/codegraph_*/memory_*/think 等跨名集合）、均为已完成（非 running）状态的 tool 消息，当连续数量 ≥ 3 时，SHALL 聚合渲染为单行摘要：组内末次调用描述 + `×N` 计数 + collapsed 指示。数量 < 3、出现 running 消息、或出现非只读工具时 SHALL 打断当前段，打断后重新计数。聚合 SHALL 为渲染层派生行为，不改变消息存储与会话持久化。

#### Scenario: Twelve consecutive read-only calls collapse
- **WHEN** 主聊天流出现连续 12 条只读清单内（可跨名，如 grep 与 file_read 混合）且已完成的工具消息
- **THEN** 渲染为一条 `• {末次描述} ×12` 聚合行，不逐条展示

#### Scenario: Two calls stay individual
- **WHEN** 连续只读工具消息只有 2 条
- **THEN** 维持逐条渲染（低于阈值 3）

#### Scenario: Running tool breaks the run
- **WHEN** 连续 5 条只读工具调用后第 6 条工具进入 running 状态
- **THEN** 前 5 条聚合为 `×5` 摘要行，running 的第 6 条独立渲染

#### Scenario: Non-read-only tool breaks the run
- **WHEN** `grep`、`grep`、`execute_command`、`grep` 交替出现（execute_command 不在只读清单）
- **THEN** 每段连续只读段独立计数，均低于阈值时逐条渲染

### Requirement: Aggregated run expands in two progressive layers

聚合摘要行 SHALL 响应展开交互（复用既有折叠切换事件）：第一层展开 SHALL 显示组内成员行列表，每行保留该成员的工具名与参数描述并维持各自折叠态；成员行 SHALL 可再单独展开查看完整输出（第二层；键盘路径仅保证组级切换，成员级第二层以指针交互为主——已确认取舍）。全局折叠展开 SHALL 使组解散为逐条（成员退出分组）。

#### Scenario: Expand a run shows member lines
- **WHEN** 用户对 `×12` 聚合行触发展开（单条切换或全局展开）
- **THEN** 组内 12 条成员行逐条显示（保留工具名与参数描述，各自折叠），可再次收起回聚合行

#### Scenario: Member line expands to full output
- **WHEN** 用户在展开的成员行上再触发展开
- **THEN** 该成员显示完整工具输出（既有单条展开行为，第二层）

### Requirement: Web chat applies the same grouping semantics

Web 端 `ChatView` SHALL 应用相同分组规则（连续、只读清单跨名、非 running、≥ 3），渲染为带计数的聚合条目；点击展开组内 `ToolCallCard` 列表，再点击收起。

#### Scenario: Web grouped entry renders and expands
- **WHEN** Web 聊天流出现连续 4 条只读清单内（可跨名）已完成工具调用
- **THEN** 渲染为 `×4` 聚合条目；点击展开 4 张 ToolCallCard，再点收起
