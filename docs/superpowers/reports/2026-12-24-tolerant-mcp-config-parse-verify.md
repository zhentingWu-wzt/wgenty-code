# 验证报告: tolerant-mcp-config-parse

- 验证模式: light（tweak 预设）
- 审查模式: off（tweak 预设默认；无独立最终集成审查，已按配置记录跳过原因）
- 候选: src/config/mcp_config.rs、src/config/services.rs、新增单元测试
- 证据时点: 全部证据产生于最终代码状态之后（后续无代码改动）

## Summary

| 维度 | 状态 |
| --- | --- |
| Completeness | 3/3 任务完成；2/2 需求实现 |
| Correctness | 4/4 场景覆盖（3 单测 + 1 手动回归） |
| Coherence | 与 design.md 一致；符合 models.rs 既有容错先例 |

## Completeness

- tasks.md 3 项全部勾选完成
- delta spec 两个 Requirement 均有实现映射：
  - 容错加载 MCP server 条目 → `deserialize_lenient_mcp_servers`（src/config/mcp_config.rs）+ `IntegrationsConfig.mcp_servers` 的 `deserialize_with` 接线（src/config/services.rs）
  - 可选字段缺省解析 → 7 个字段 `#[serde(default)]` + `McpServerStatus` 新增 `Default`（缺省 Unknown）

## Correctness（场景 → 证据）

| Scenario | 证据 | 结果 |
| --- | --- | --- |
| 含坏条目时应用可启动 | 手动回归：WGENTY_HOME 隔离环境注入 http 型坏条目，daemon 启动存活（修复前直接报 `missing field command` 退出） | passed |
| 坏条目跳过并记录警告 | 同回归：`GET /api/v1/mcp/servers` 仅返回 codegraph；logs/wgenty-code.log 记录 `WARN ... skipping invalid MCP server entry in settings.json server=atlassian error=missing field \`command\`` | passed |
| 好条目不受影响 | 单测 `lenient_parse_skips_entry_without_command`：坏条目跳过、好条目连同 args 完整保留；回归中 codegraph 条目正常出现在列表 | passed |
| 手写最小条目解析 | 单测 `minimal_entry_parses_with_defaults`：仅 name+command 条目，args/env/cwd/status/capabilities/auto_start/filesystem_path 全部取默认值 | passed |

附带覆盖：非对象条目（字符串）跳过不致命（`lenient_parse_skips_non_object_entry`）；`settings_json_template_matches_settings_default` 模板同步回归通过。

## 检查结果

1. `cargo test --lib config::` — passed：129 passed / 0 failed（含 4 个新增容错测试）
2. 手动回归（含坏条目配置启动 daemon，端口 8391，隔离 WGENTY_HOME）— passed：启动存活、条目跳过、警告落日志；测试环境已清理
3. `openspec validate tolerant-mcp-config-parse` — passed：Change is valid

## 可接受偏差

- 被跳过的坏条目不写回 settings.json（下次保存时消失）——design.md 已记录该取舍，警告日志明示条目与原因
- 警告通过 `tracing::warn!` 输出到应用日志文件（wgenty-code.log），不阻塞启动——与项目现有配置告警一致

## 结论

无 CRITICAL / WARNING / SUGGESTION 问题。所有检查通过，具备归档条件。
