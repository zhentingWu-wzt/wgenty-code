## 1. 失败诊断到主 agent

- [x] 1.1 在 `src/teams/failure_diagnostics.rs` / `subagent_health.rs` 提供面向主 agent 的失败诊断映射：`FailureMode`/`FailureRootCause` → `{category, reason, suggestion}`，覆盖轮次上限、超时、token 预算、stuck、model unavailable、tool error、parse error、cancelled、unknown；与健康面板 `recommend()` 共用同一分类源
- [x] 1.2 扩展失败结果结构（`ChildResult`/`ChildTerminal::Failed` 或新增可选字段，serde default 向后兼容），随失败结果携带上述诊断
- [x] 1.3 在 `TaskTool` 把 `SubagentError`/`FailureMode` 填充进失败终态与 `ChildResult`，确保 `<child-results>` 中每个失败子代理都带 category/reason/suggestion
- [x] 1.4 单测：轮次上限 / 超时 / 未知失败 → `<child-results>` 诊断字段齐全，含正确类别与建议

## 2. 进度与产物清单

- [x] 2.1 从失败子代理的 observer/`progress_store` 数据提取结构化「已完成步骤清单」（成功的工具调用序列）与「产物清单」（写/改过的文件路径），复用并扩展现有 `summarize_subagent_messages` 思路
- [x] 2.2 将进度/产物清单随失败诊断交付（有长度上限、不泄露敏感参数），供重试或主 agent 接管使用
- [x] 2.3 单测：含 file_write/file_edit/apply_patch 的失败子代理 → 产物清单列出对应文件；步骤清单有序且脱敏

## 3. 仅本次生效的重试参数

- [x] 3.1 `task` 工具 input schema 新增仅本次生效的可选参数（如 `max_rounds_override` / `timeout_secs_override` 或 `retry_overrides` 对象），在 `TaskTool::execute_with_context` 解析并覆盖本次 spawn 的 `max_rounds`/`timeout_secs`
- [x] 3.2 覆盖值传入 `run_subagent_loop_with_permissions` 与 transcript/`SubagentProgress` 记录，**不写 `settings.json`**
- [x] 3.3 单测：带 override 的 `task` 调用使用覆盖值；未带 override 沿用 settings；`settings.json` 不被修改

## 4. 主 agent 失败恢复指引与交互

- [x] 4.1 更新 `src/prompts/base.md`：收到 status=Failed 的 `<child-results>` 时，必须解释失败原因并调用 `ask_user_question` 提供按类别动态生成的选项（轮次上限→300/500/1000 重试、超时/预算→提高后重试、stuck/未知→接管或拆分、等），不得自行宣告失败；多失败合并为一次询问；用户选放弃时带 partial work 继续
- [x] 4.2 提供按失败类别生成 `ask_user_question` 选项的辅助（prompt 指引 + 必要时工具/代码侧支持），覆盖各主要类别
- [x] 4.3 确认交互式路径（daemon/web/TUI 的 `InteractionPort`）上 `ask_user_question` 可用；用户选「重试(带临时参数)」时主 agent 重新 `task` 派发并带进度清单，`max_rounds`/`timeout_secs` 用 override 参数
- [x] 4.4 单测/prompt 测试：失败结果触发询问语义；用户选 500 → 以 override=500 重派且带进度；用户选接管/放弃 → 带 partial work 继续

## 5. 无交互环境自动接管

- [x] 5.1 当 `ask_user_question` 不可用（headless/CI，`InteractionPort` 为 None 或返回不可用）时，主 agent 不阻塞，自动接管失败子代理任务并携带进度/产物清单继续
- [x] 5.2 单测：headless 路径下失败子代理不触发交互提问，主 agent 携带进度继续

## 6. 收尾

- [x] 6.1 `openspec validate subagent-failure-recovery --strict` 通过
- [x] 6.2 `cargo build` + `cargo test --lib` + `cargo clippy --all-targets -- -D warnings` + `cargo fmt -- --check` 通过
- [x] 6.3 更新 `CHANGELOG.md` 并勾选本 change 的 tasks
