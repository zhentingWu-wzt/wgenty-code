## 1. 核心重载逻辑（mcp-manager）

- [x] 1.1 `src/mcp/mod.rs`：实现纯函数 `plan_reload(old: &[McpConfig], new: &[McpConfig]) -> ReloadPlan`（Connect/Reconnect/Remove/unchanged 分类，参数含 command/args/env/cwd/auto_start，不含 status），附单元测试覆盖四类动作与 unchanged
- [x] 1.2 `src/tools/mod.rs`：实现 `remove_external_tools_for(server_name) -> usize`（同时清 `tools` 与 `tool_sources`），附单元测试（含多 server 前缀冲突场景）
- [x] 1.3 `src/mcp/mod.rs`：实现 `McpManager::reload(settings) -> ReloadSummary` 执行器——持锁串行、按 plan 执行（Connect/Reconnect 走 `connect_server`，Remove 走 `stop_server`+工具清理），重连/新增后经 `build_tool_proxies` + `register_external` 重注册（reserved 名单从 registry 重建），codegraph 注入复用 `list_servers_for_settings` 同规则，失败隔离进 summary，附集成测试（用 fake McpToolCaller 无法覆盖 spawn，改用端口化注入或跳过子进程的 cfg(test) 探针）

## 2. daemon 接入

- [x] 2.1 `src/daemon/state.rs`：重载任务管理（`tokio::Mutex` 串行 + 配置指纹快照），watcher `on_change` 回调派发热重载
- [x] 2.2 `src/daemon/handlers/mcp.rs` + `routes.rs`：`POST /api/v1/mcp/reload` 端点，返回 `{ changed, actions }` 摘要；成功后广播 `ConfigChanged`
- [x] 2.3 daemon 侧测试：handlers/tests 增加 reload 端点契约测试（幂等 no-op、摘要结构）

## 3. TUI /mcp 命令

- [x] 3.1 输入路由新增 `/mcp`：无参→本地状态列表（读 daemon `list_mcp_servers`）；`/mcp reload`→调 reload 端点回显摘要；补全数据源注册 `/mcp`
- [x] 3.2 TUI 测试或可验证的手动验证脚本路径

## 4. Web /mcp 命令

- [x] 4.1 `web/src/api/client.ts` + `types.ts`：`reloadMcp()` 与响应类型
- [x] 4.2 `web/src/components/slashCommands.ts`：注册 `/mcp`（含描述）；`App.tsx` handleCommand 分发：状态列表本地渲染、reload 调用回显
- [x] 4.3 `web/src/components/slashCommands.test.ts` 与相关组件测试更新

## 5. 验证收尾

- [x] 5.1 `cargo fmt` + `cargo test -p wgenty-code mcp` 相关测试全绿
- [x] 5.2 web 端 `vitest` 相关测试全绿 + `tsc --noEmit`
- [x] 5.3 `openspec validate mcp-hot-reload --strict` 通过

<!-- 
Post-final-review note (not tasks): 24 deferred minors triaged as can-defer by final whole-branch review; 4 Important-class findings (I1 pending_retry / I2 WGENTY_HOME / I3 skipped flag / T7 skills phase guard) fixed in d77df781..b7b7a4db. Follow-up candidates: injectable watcher for C2 regression test, dup-name server validation at config layer, reload concurrency (join_all like startup path), sonner multiline toast rendering.
-->
